//! Ordered live title notices for each thread, independent of its reply window.

use std::{pin::pin, str::from_utf8};

use futures::{Stream, StreamExt, TryStreamExt, stream::empty};
use ruma::{EventId, RoomId, events::TimelineEventType};
use serde_json::Value;
use tuwunel_core::{
	Err, Result, error, implement,
	smallvec::{SmallVec, smallvec},
	utils::{
		result::{LogErr, NotFound},
		stream::{TryBroadbandExt, TryReadyExt},
	},
};
use tuwunel_database::Txn;
use tuwunel_matrix::{Event, Pdu, PduCount, RawPduId, pdu::PduEvent};

use super::{Service, activity_key, counts_replies, root_id, thread_relation_root};
use crate::{
	integrity::{leading_json, leading_record, undecodable},
	migrations::MINDROOM_REBUILD_THREAD_TITLES,
};

const MARKER: &str = "io.mindroom.thread_summary";
const COUNT_LEN: usize = size_of::<u64>();
const PREFIX_LEN: usize = 2 * COUNT_LEN;
const KEY_LEN: usize = PREFIX_LEN + COUNT_LEN;

// Keep valid keys inline, while also allowing cleanup of damaged keys.
pub(super) type TitleKey = SmallVec<[u8; KEY_LEN]>;

fn title_prefix(root_id: RawPduId) -> [u8; PREFIX_LEN] {
	let mut prefix = [0; PREFIX_LEN];
	prefix[..COUNT_LEN].copy_from_slice(&root_id.shortroomid());
	prefix[COUNT_LEN..].copy_from_slice(&root_id.pdu_count().to_be_bytes());
	prefix
}

fn title_key(root_id: RawPduId, count: PduCount) -> [u8; KEY_LEN] {
	let mut key = [0; KEY_LEN];
	key[..PREFIX_LEN].copy_from_slice(&title_prefix(root_id));
	key[PREFIX_LEN..].copy_from_slice(&count.to_be_bytes());
	key
}

fn may_carry_title(raw: &str) -> bool { raw.contains(MARKER) || raw.contains("\\u") }

/// A plaintext notice with a marker that is truthy as read by clients.
pub(crate) fn is_thread_title(event: &impl Event) -> bool {
	!event.is_redacted()
		&& event.state_key().is_none()
		&& *event.kind() != TimelineEventType::RoomEncrypted
		&& may_carry_title(event.content().get())
		&& event.get_content::<Value>().is_ok_and(|content| {
			let marker = &content[MARKER];
			// Canonical JSON has no floats, so 0 is the only zero.
			content["msgtype"] == "m.notice"
				&& !(marker.is_null() || *marker == false || *marker == 0 || *marker == "")
		})
}

#[implement(Service)]
pub(super) fn stage_title(
	&self,
	txn: &mut Txn,
	root_id: RawPduId,
	count: PduCount,
	event: &impl Event,
) {
	if let Some(titles) = &self.db.threadrootid_titlecounts
		&& is_thread_title(event)
	{
		txn.insert_raw(titles, title_key(root_id, count), []);
	}
}

/// Find keys to remove in the same batch as the redacted reply.
#[implement(Service)]
pub(super) async fn redacted_title_keys(
	&self,
	root_id: RawPduId,
	reply_count: PduCount,
	emptied: bool,
) -> SmallVec<[TitleKey; 1]> {
	let Some(titles) = &self.db.threadrootid_titlecounts else {
		return SmallVec::new();
	};
	let key = title_key(root_id, reply_count);
	let mut keys = smallvec![TitleKey::from_buf(key)];
	if emptied {
		let mut scan = pin!(titles.raw_keys_prefix(&key[..PREFIX_LEN]));
		while let Ok(Some(row)) = scan.try_next().await.log_err() {
			if row != key {
				keys.push(TitleKey::from_slice(row));
			}
		}
	} else if !retain_redacted_title_key(titles.exists(&key).await) {
		keys.clear();
	}
	keys
}

fn retain_redacted_title_key(result: Result) -> bool {
	// On a failed read, deleting the key is safer than leaving it behind.
	!matches!(result.present().log_err(), Ok(None))
}

#[cfg(test)]
#[test]
fn redacted_title_key_retained_on_io_not_found() {
	use std::io::{Error as IoError, ErrorKind};

	assert!(retain_redacted_title_key(Ok(())));
	assert!(!retain_redacted_title_key(Err!(Request(NotFound("missing row")))));
	let unreadable = IoError::new(ErrorKind::NotFound, "missing file");
	assert!(retain_redacted_title_key(Err(unreadable.into())));
}

/// Removes a purged event's title entry and any title entries rooted at it.
#[implement(Service)]
pub(crate) async fn stage_purge_title_keys(
	&self,
	txn: &mut Txn,
	raw_id: RawPduId,
	pdu: &PduEvent,
) -> Result {
	let Some(titles) = &self.db.threadrootid_titlecounts else { return Ok(()) };
	if let Some(root) = thread_relation_root(pdu)
		&& let Some(root_id) = self
			.services
			.timeline
			.pdu_position(&root)
			.await?
			.pdu_id(&root)?
		&& root_id.shortroomid() == raw_id.shortroomid()
	{
		let key = title_key(root_id, raw_id.pdu_count());
		// Also clean up stale keys for replies whose content no longer marks them as titles.
		if is_thread_title(pdu) || titles.exists(&key).await.present()?.is_some() {
			txn.del_raw(titles, key);
		}
	}

	let prefix = title_prefix(raw_id);
	titles
		.raw_keys_prefix(&prefix)
		.ready_try_for_each(|key| {
			txn.del_raw(titles, key);
			Ok(())
		})
		.await
}

/// Walk at most `limit` title keys, newest first, without sender-private fields.
#[implement(Service)]
pub(crate) fn thread_titles(
	&self,
	root_id: RawPduId,
	limit: usize,
) -> impl Stream<Item = Result<(PduCount, Pdu)>> + Send + '_ {
	let Some(titles) = &self.db.threadrootid_titlecounts else {
		return empty().left_stream();
	};
	let prefix = title_prefix(root_id);
	let mut seek = [u8::MAX; KEY_LEN];
	seek[..PREFIX_LEN].copy_from_slice(&prefix);

	titles
		.rev_raw_keys_from(seek.as_slice())
		.ready_try_take_while(move |key| Ok(key.starts_with(&prefix)))
		.take(limit)
		.ready_try_filter_map(|key| Ok(key.get(PREFIX_LEN..).and_then(normal_count)))
		.and_then(move |count| self.load_title(root_id, count))
		.ready_try_filter_map(Ok)
		.right_stream()
}

#[implement(Service)]
async fn load_title(
	&self,
	root_id: RawPduId,
	count: PduCount,
) -> Result<Option<(PduCount, Pdu)>> {
	let id = activity_key(root_id, count);
	let pdu = self
		.services
		.timeline
		.get_from_id_checked::<Pdu>(&id)
		.await
		.present()?;
	Ok(pdu
		.filter(|pdu| !pdu.is_redacted())
		.map(|pdu| (count, pdu.without_private_unless_sender(None))))
}

/// Rebuild from live thread relations; storage failures leave it retryable.
#[implement(Service)]
pub async fn rebuild_thread_titles(&self) -> Result {
	self.rebuild_thread_titles_from(|| self.db.threadid_userids.raw_keys())
		.await
}

#[implement(Service)]
pub(super) async fn rebuild_thread_titles_from<'a, S>(
	&self,
	make_roots: impl FnOnce() -> S,
) -> Result
where
	S: Stream<Item = Result<&'a [u8]>> + Send,
{
	let Some(titles) = &self.db.threadrootid_titlecounts else {
		return Err!(Database("threadrootid_titlecounts column family is unavailable"));
	};
	let server = &self.services.server;
	server.check_running()?;
	let global = &self.services.db["global"];
	// Unstamp before clearing so startup retries an interrupted admin rebuild.
	global.remove_fallible(MINDROOM_REBUILD_THREAD_TITLES)?;
	titles
		.for_clear()
		.ready_try_for_each(|_| server.check_running())
		.await?;

	// Opening the cursor snapshots the roots. It must see writes made during the clear.
	make_roots()
		.inspect_err(|error| error!(%error, "Thread roots could not be scanned."))
		.ready_try_filter_map(|key| Ok(root_id(key).log_err().ok()))
		.broad_and_then(async |root_id| {
			self.index_thread_titles(root_id)
				.await
				.inspect_err(|error| error!(?root_id, %error, "Thread titles not indexed."))
		})
		.ready_try_for_each(|()| Ok(()))
		.await?;

	server.check_running()?;
	global.insert(MINDROOM_REBUILD_THREAD_TITLES, []);
	Ok(())
}

// Only decoding errors in the fetched row are skippable; an I/O error must fail the rebuild.
#[implement(Service)]
async fn title_summary_root(
	&self,
	root_id: &RawPduId,
) -> Result<Option<ruma::CanonicalJsonObject>> {
	match self
		.services
		.timeline
		.get_from_id_checked::<ruma::CanonicalJsonObject>(root_id)
		.await
		.present()
	{
		| Err(error) if undecodable(&error) => {
			error!(?root_id, %error, "Skipping undecodable thread root.");
			Ok(None)
		},
		| result => result,
	}
}

#[implement(Service)]
async fn index_thread_titles(&self, root_id: RawPduId) -> Result {
	let services = &self.services;
	services.server.check_running()?;
	let Some(root) = self.title_summary_root(&root_id).await? else {
		return Ok(());
	};
	if !counts_replies(&root) {
		return Ok(());
	}
	let Ok(room_id) = <&RoomId>::try_from(root.get("room_id")).log_err() else {
		return Ok(());
	};
	// Stored PDUs in room versions 3 and later may omit the event ID.
	let Ok(root_event_id) = root
		.get("event_id")
		.map(<&EventId>::try_from)
		.transpose()
		.log_err()
	else {
		return Ok(());
	};
	let _lock = services.state.mutex.lock(room_id).await;
	// A live repair can race with a redaction or a purge before taking the lock.
	if !self
		.title_summary_root(&root_id)
		.await?
		.as_ref()
		.is_some_and(counts_replies)
	{
		return Ok(());
	}

	// Native relations are [target count, normal child count], with no room
	// prefix. Use the root's room when reconstructing the child's PDU ID.
	let target = root_id.pdu_count().to_be_bytes();
	let pdus = &services.db["pduid_pdu"];
	let txn = services.db["tofrom_relation"]
		.raw_keys_prefix(&target)
		.ready_try_filter_map(|key| {
			let count = key.get(COUNT_LEN..).and_then(normal_count);
			if count.is_none() {
				error!(?key, "Skipping malformed thread relation key.");
			}
			Ok(count)
		})
		.try_fold(services.db.txn(), async |mut txn, count| {
			services.server.check_running()?;
			let child_id = activity_key(root_id, count);
			if let Some(raw) = pdus.get(&child_id).await.present()?
				&& from_utf8(leading_record(&raw).0)
					.log_err()
					.is_ok_and(may_carry_title)
				&& let Ok(child) = leading_json::<Pdu>(&raw).log_err()
				&& child.room_id() == room_id
				&& thread_relation_root(&child)
					.is_some_and(|target| root_event_id.is_none_or(|root| target == root))
			{
				self.stage_title(&mut txn, root_id, count, &child);
			}
			Ok(txn)
		})
		.await?;

	if !txn.is_empty() {
		txn.execute();
	}
	Ok(())
}

fn normal_count(bytes: &[u8]) -> Option<PduCount> {
	let count = PduCount::from_unsigned(u64::from_be_bytes(bytes.try_into().ok()?));
	matches!(count, PduCount::Normal(_)).then_some(count)
}
