//! Verified target metadata for client sync. Never included in stored receipts.

use std::collections::{HashMap, hash_map::Entry};

use ruma::{
	EventId, MilliSecondsSinceUnixEpoch, OwnedEventId, RoomId, UserId,
	events::{
		AnySyncEphemeralRoomEvent, GlobalAccountDataEventType,
		ignored_user_list::IgnoredUserListEvent, relation::RelationType,
	},
	serde::Raw,
};
use serde_json::{Value, json, value::to_raw_value};
use tokio::sync::OnceCell;
use tuwunel_core::{Result, arrayvec::ArrayVec};
use tuwunel_matrix::{
	Event,
	pdu::{PduEvent, RawPduId},
};

use super::PrivateReadEvents;
use crate::{
	Services,
	rooms::{
		threads::{ExtractThreadRelation, MAX_THREAD_HOPS, may_root_thread},
		timeline,
	},
	users::is_ignored,
};

pub const RECEIPT_TARGET_EXT: &str = "io.mindroom.receipt_target.v1";

pub(super) type PrivateReadEvent = (Raw<AnySyncEphemeralRoomEvent>, Option<PduEvent>);

/// Ordinary private receipts and the threaded targets already read to build them.
#[derive(Default)]
pub struct SyncPrivateReadEvents {
	pub(super) events: PrivateReadEvents,
	loaded: HashMap<OwnedEventId, PduEvent>,
}

impl Extend<PrivateReadEvent> for SyncPrivateReadEvents {
	fn extend<I: IntoIterator<Item = PrivateReadEvent>>(&mut self, rows: I) {
		for (event, target) in rows {
			self.events.push(event);
			if let Some(pdu) = target {
				self.loaded.insert(pdu.event_id().to_owned(), pdu);
			}
		}
	}
}

impl SyncPrivateReadEvents {
	pub fn for_sync<'a>(
		self,
		services: &'a Services,
		room_id: &'a RoomId,
		sender_user: &'a UserId,
	) -> (PrivateReadEvents, ReceiptTargets<'a>) {
		(self.events, ReceiptTargets {
			services,
			room_id,
			sender_user,
			loaded: self.loaded,
			visible: HashMap::new(),
			ignored: OnceCell::new(),
		})
	}
}

/// Per-room, per-request cache of verified PDUs (including absent/hidden ones).
pub struct ReceiptTargets<'a> {
	services: &'a Services,
	room_id: &'a RoomId,
	sender_user: &'a UserId,
	loaded: HashMap<OwnedEventId, PduEvent>,
	visible: HashMap<OwnedEventId, Option<PduEvent>>,
	ignored: OnceCell<Result<Option<IgnoredUserListEvent>>>,
}

impl ReceiptTargets<'_> {
	/// Enrich a raw sync receipt, including one already merged by v5. The raw
	/// output preserves the extension that Ruma's receipt type would discard.
	pub async fn enrich<T>(&mut self, event: &mut Raw<T>) {
		let Ok(mut json) = serde_json::from_str::<Value>(event.json().get()) else {
			return;
		};
		let Some(Value::Object(content)) = json.get_mut("content") else {
			return;
		};

		let mut changed = false;
		for (event_id, receipts) in content {
			for kind in ["m.read", "m.read.private"] {
				let Some(Value::Object(data)) = receipts
					.get_mut(kind)
					.and_then(|users| users.get_mut(self.sender_user.as_str()))
				else {
					continue;
				};
				let Some(Value::String(root)) = data.get("thread_id") else {
					continue;
				};
				let (Ok(target), Ok(root)) = (
					<&EventId>::try_from(event_id.as_str()),
					<&EventId>::try_from(root.as_str()),
				) else {
					continue;
				};

				if let Some(ts) = self.verify(target, root).await {
					let hint = json!({"origin_server_ts": ts, "thread_id": root});
					data.insert(RECEIPT_TARGET_EXT.to_owned(), hint);
					changed = true;
				}
			}
		}

		if changed && let Ok(raw) = to_raw_value(&json) {
			*event = Raw::from_json(raw);
		}
	}

	async fn verify(
		&mut self,
		target: &EventId,
		root: &EventId,
	) -> Option<MilliSecondsSinceUnixEpoch> {
		if target == root {
			return None;
		}

		let pdu = self.visible_pdu(target).await?;
		if pdu.is_redacted() {
			return None;
		}
		let ts = pdu.origin_server_ts();

		let mut seen = ArrayVec::<_, MAX_THREAD_HOPS>::new();
		let mut relation = pdu
			.get_content::<ExtractThreadRelation>()
			.ok()?
			.relates_to;
		seen.push(target.to_owned());

		for remaining in (0..MAX_THREAD_HOPS).rev() {
			if seen.contains(&relation.event_id) {
				return None;
			}
			if relation.rel_type == RelationType::Thread {
				// A redacted root can still own live replies. It must be visible
				// and may not itself be a relation child (including a thread reply).
				return (relation.event_id == root
					&& may_root_thread(self.visible_pdu(root).await?))
				.then_some(ts);
			}
			if remaining == 0 {
				return None;
			}

			// Like the thread resolver, follow any typed m.relates_to parent,
			// not only edits. Unlike it, prove every hop before using its relation.
			let parent = self.visible_pdu(&relation.event_id).await?;
			if parent.is_redacted() {
				return None;
			}
			seen.push(relation.event_id);
			relation = parent
				.get_content::<ExtractThreadRelation>()
				.ok()?
				.relates_to;
		}

		None
	}

	async fn visible_pdu(&mut self, event_id: &EventId) -> Option<&PduEvent> {
		let cached = match self.visible.entry(event_id.to_owned()) {
			| Entry::Occupied(entry) => entry.into_mut(),
			| Entry::Vacant(entry) => {
				let pdu = match self.loaded.remove(event_id) {
					| Some(pdu) => Some(pdu),
					| None => checked_pdu(&self.services.timeline, event_id).await,
				};
				let pdu =
					pdu.filter(|pdu| pdu.event_id() == event_id && pdu.room_id() == self.room_id);
				let visible = match pdu {
					| Some(pdu)
						if visible_to(self.services, self.sender_user, &self.ignored, &pdu)
							.await =>
						Some(pdu),
					| _ => None,
				};
				entry.insert(visible)
			},
		};
		cached.as_ref()
	}
}

async fn checked_pdu(timeline: &timeline::Service, event_id: &EventId) -> Option<PduEvent> {
	let pdu_id = checked_pdu_id(timeline, event_id).await?;
	timeline.get_from_id_checked(&pdu_id).await.ok()
}

// Optional metadata must not inherit the live reader's panic on a damaged mapping.
async fn checked_pdu_id(timeline: &timeline::Service, event_id: &EventId) -> Option<RawPduId> {
	timeline
		.pdu_position(event_id)
		.await
		.ok()?
		.pdu_id(event_id)
		.ok()
		.flatten()
}

async fn visible_to(
	services: &Services,
	user: &UserId,
	ignored: &OnceCell<Result<Option<IgnoredUserListEvent>>>,
	pdu: &PduEvent,
) -> bool {
	if services
		.config
		.is_forbidden_remote_server_name(pdu.sender().server_name())
	{
		return false;
	}
	let Ok(ignored) = ignored
		.get_or_init(|| {
			services
				.account_data
				.get_global_optional(user, GlobalAccountDataEventType::IgnoredUserList)
		})
		.await
	else {
		return false;
	};

	!is_ignored(ignored.as_ref().map(|event| &event.content), pdu.sender())
		&& matches!(
			services
				.state_accessor
				.try_user_can_see_event(user, pdu)
				.await,
			Ok(true)
		)
		&& !services
			.state_accessor
			.erased_for(user, pdu)
			.await
}
