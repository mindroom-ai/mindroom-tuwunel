//! Sparse reverse-pagination index for plaintext thread-link marker events.

#[cfg(test)]
mod tests;

use std::{pin::pin, sync::atomic::Ordering};

use futures::{Stream, StreamExt, TryFutureExt, TryStreamExt, future::ready};
use memchr::memmem::Finder;
use ruma::{CanonicalJsonObject, RoomId, UserId, api::Direction, events::TimelineEventType};
use serde::Deserialize;
use tokio::task::yield_now;
use tuwunel_core::{
	Err, Result, error, implement,
	utils::{result::NotFound, stream::TryReadyExt},
};
use tuwunel_database::{Map, Txn, keyval::KeyVal};
use tuwunel_matrix::{PduCount, RawPduId};

use super::{PdusIterItem, Service};
use crate::{
	integrity::{leading_json, leading_record, short_ids::rooms::raw_pdu_room, undecodable},
	migrations::MINDROOM_REBUILD_THREAD_LINKS,
};

/// The outer event type indexed for thread-link discovery.
pub const THREAD_LINK_TYPE: &str = "io.mindroom.thread.link";
pub(crate) const THREAD_LINK_PDUIDS: &str = "mindroom_threadlink_pduids";

const BATCH_SIZE: usize = 512;
const CHECK_INTERVAL: usize = 1024;

#[derive(Deserialize)]
struct EventType {
	#[serde(rename = "type")]
	kind: String,
}

#[implement(Service)]
pub(super) fn stage_thread_link(&self, txn: &mut Txn, id: &RawPduId, json: &CanonicalJsonObject) {
	if let Some(links) = &self.db.mindroom_threadlink_pduids
		&& json
			.get("type")
			.and_then(ruma::CanonicalJsonValue::as_str)
			== Some(THREAD_LINK_TYPE)
	{
		txn.insert_raw(links, id.as_bytes(), []);
	}
}

#[implement(Service)]
pub(super) fn stage_delete_thread_link(
	&self,
	txn: &mut Txn,
	key: &[u8],
	kind: &TimelineEventType,
) {
	if let Some(links) = &self.db.mindroom_threadlink_pduids
		&& kind.to_cow_str() == THREAD_LINK_TYPE
	{
		txn.del_raw(links, key);
	}
}

#[implement(Service)]
pub(crate) async fn delete_room_thread_links(&self, room_id: &RoomId) -> Result {
	let Some(links) = &self.db.mindroom_threadlink_pduids else { return Ok(()) };
	let Some(room) = self
		.services
		.short
		.get_shortroomid(room_id)
		.await
		.present()?
	else {
		return Ok(());
	};

	links
		.raw_keys_prefix(&room.to_be_bytes())
		.ready_try_for_each(|key| links.remove_fallible(key))
		.await
}

#[implement(Service)]
pub(crate) fn mark_thread_link_index_ready(&self) {
	self.thread_link_index_ready
		.store(true, Ordering::Release);
}

/// Whether the index exists and has been fully populated.
#[implement(Service)]
pub fn thread_link_index_ready(&self) -> bool {
	self.db.mindroom_threadlink_pduids.is_some()
		&& self
			.thread_link_index_ready
			.load(Ordering::Acquire)
}

/// Streams indexed link events strictly before `from`, or returns `None`
/// when the caller must use the ordinary timeline scan instead.
#[implement(Service)]
pub fn thread_links_rev<'a>(
	&'a self,
	user_id: &'a UserId,
	room_id: &'a RoomId,
	from: PduCount,
) -> Option<impl Stream<Item = Result<PdusIterItem>> + Send + 'a> {
	// Pin readiness until the cursor is done. A rebuild cannot clear the index
	// between the readiness check and the first poll (which can seek off-thread).
	let guard = self.thread_link_rebuild.try_read().ok()?;
	if !self.thread_link_index_ready() {
		return None;
	}
	let links = self.db.mindroom_threadlink_pduids.as_ref()?;
	Some(
		self.count_to_id(room_id, from, Direction::Backward)
			.map_ok(move |current| {
				let prefix = current.shortroomid();
				links
					.rev_raw_keys_from(&current)
					.ready_try_take_while(move |key| Ok(key.starts_with(&prefix)))
					.try_filter_map(async move |key| {
						let Some(raw) = self.db.pduid_pdu.get(key).await.present()? else {
							return Ok(None); // Concurrent purge after the index seek.
						};
						if RawPduId::try_from_bytes(key).is_none() {
							error!(?key, "Skipping malformed thread-link index key.");
							return Ok(None);
						}
						match Self::each_slice((key, &raw), Some(user_id)) {
							| Err(error) if undecodable(&error) => {
								error!(?key, %error, "Skipping undecodable thread-link PDU.");
								Ok(None)
							},
							| result => result.map(Some),
						}
					})
			})
			.try_flatten_stream()
			.scan(guard, |_, item| ready(Some(item))),
	)
}

/// Rebuilds the sparse index from accepted PDUs. Interrupted rebuilds leave
/// the migration pending and readers on the ordinary timeline scan.
#[implement(Service)]
pub async fn rebuild_thread_link_index(&self) -> Result {
	self.rebuild_thread_links_from(|| self.db.pduid_pdu.raw_stream())
		.await
}

#[implement(Service)]
async fn rebuild_thread_links_from<'a, S>(&self, scan: impl FnOnce() -> S + Send) -> Result
where
	S: Stream<Item = Result<KeyVal<'a>>> + Send,
{
	let Some(links) = &self.db.mindroom_threadlink_pduids else {
		return Err!(Database("{THREAD_LINK_PDUIDS} column family is unavailable"));
	};
	if self.db.db.is_read_only() {
		return Err!(Database("Cannot rebuild the thread-link index on a read-only database"));
	}
	let server = &self.services.server;
	let _guard = self.thread_link_rebuild.write().await;
	server.check_running()?;
	self.thread_link_index_ready
		.store(false, Ordering::Release);
	let global = &self.db.db["global"];
	global.remove_fallible(MINDROOM_REBUILD_THREAD_LINKS)?;
	links
		.for_clear()
		.ready_try_for_each(|_| server.check_running())
		.await?;

	// Open the timeline snapshot after clearing so it includes appends made
	// during the clear. Later appends write the index in the same batch as the PDU.
	let literal = Finder::new(THREAD_LINK_TYPE.as_bytes());
	let escape = Finder::new(br"\u");
	let mut rows = pin!(scan().enumerate());
	let mut batch = Vec::with_capacity(BATCH_SIZE);
	while let Some((i, row)) = rows.next().await {
		let (key, raw) = row?;
		if i.is_multiple_of(CHECK_INTERVAL) {
			server.check_running()?;
			yield_now().await;
		}
		let record = leading_record(raw).0;
		if literal.find(record).is_none() && escape.find(record).is_none() {
			continue;
		}
		match leading_json::<EventType>(raw) {
			| Ok(event) if event.kind == THREAD_LINK_TYPE => {
				if let Some(id) = raw_pdu_room(key).and_then(|_| RawPduId::try_from_bytes(key)) {
					batch.push(id);
				} else {
					error!(?key, "Skipping malformed thread-link PDU key.");
				}
			},
			| Err(error) if undecodable(&error) => {
				error!(?key, %error, "Skipping undecodable thread-link PDU.");
			},
			| Err(error) => return Err(error),
			| Ok(_) => {},
		}
		if batch.len() == BATCH_SIZE {
			self.write_thread_links(links, &batch).await?;
			batch.clear();
		}
	}
	self.write_thread_links(links, &batch).await?;
	server.check_running()?;

	let mut txn = self.db.db.txn();
	txn.insert_raw(global, MINDROOM_REBUILD_THREAD_LINKS, []);
	txn.try_execute()?;
	self.mark_thread_link_index_ready();
	Ok(())
}

#[implement(Service)]
async fn write_thread_links(&self, links: &Map, keys: &[RawPduId]) -> Result {
	Txn::insert(links, keys.iter().map(|key| (key, []))).try_execute()?;

	// A deletion after the timeline snapshot but before the batch can leave a
	// stale key. A later deletion is already ordered against this batch by RocksDB.
	let mut txn = self.db.db.txn();
	for key in keys {
		if self
			.db
			.pduid_pdu
			.get(key)
			.await
			.present()?
			.is_none()
		{
			txn.del_raw(links, key);
		}
	}
	txn.try_execute()?;
	Ok(())
}
