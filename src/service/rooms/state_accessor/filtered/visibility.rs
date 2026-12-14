//! Checked snapshot selection for filtered GET /state, not timeline pagination.

use futures::{TryStreamExt, pin_mut};
use ruma::{
	RoomId, UserId,
	events::{
		StateEventType,
		room::{
			history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
			member::{MembershipState, RoomMemberEventContent},
		},
	},
};
use tuwunel_core::{Err, Result, err, implement, result::NotFound, utils::u64_from_bytes};
use tuwunel_matrix::{Event, Pdu, PduCount, PduId, RawPduId};

use super::Snapshot;
use crate::rooms::{
	state_accessor::{Service, user_can::MEMBERSHIP_STEPS},
	state_compressor::compress_state_event,
	timeline::Mapped,
};

/// Same grants as the unfiltered selector, but without its cached snapshot readers.
#[implement(Service)]
pub(super) async fn strict_visible_state(
	&self,
	room: &RoomId,
	user: &UserId,
) -> Result<Option<Snapshot>> {
	let membership = &self.services.state_cache;
	let joined = membership.try_is_joined(user, room).await?;
	let left_count = if !joined
		&& membership.try_once_joined(user, room).await?
		&& !membership.is_forgotten(user, room).await?
	{
		self.services.db["roomuserid_leftcount"]
			.qry(&(room, user))
			.await
			.present()?
			.map(|row| u64_from_bytes(&row).map(PduCount::from_unsigned))
			.transpose()
			.map_err(|_| err!(Database("Malformed departure count for {user} in {room}")))?
	} else {
		None
	};

	let current = self
		.room_shortstatehash_checked(room)
		.await
		.present()?;
	let hash = match current {
		| Some(Mapped::Event(hash)) => hash,
		| None if !joined && left_count.is_none() => return Ok(None),
		| _ => return Err!(Database("Missing or damaged current state pointer for {room}")),
	};
	let current = self.strict_snapshot(hash).await?;
	if joined {
		return Ok(Some(current));
	}
	if let Some(left_count) = left_count {
		return self
			.strict_departure_state(room, user, left_count, current)
			.await
			.map(Some);
	}

	let visibility = self
		.pdu_from_state_checked(&current.state, room, &StateEventType::RoomHistoryVisibility, "")
		.await?
		.and_then(|(_, pdu)| {
			pdu.get_content::<RoomHistoryVisibilityEventContent>()
				.ok()
		})
		.map_or(HistoryVisibility::Shared, |content| content.history_visibility);
	let allowed = match visibility {
		| HistoryVisibility::WorldReadable => true,
		| HistoryVisibility::Invited => membership.try_is_invited(user, room).await?,
		| _ => false,
	};
	Ok(allowed.then_some(current))
}

/// Walks the member slot back to the transition out of join and applies that
/// transition to its checked before-state, in memory only.
#[implement(Service)]
async fn strict_departure_state(
	&self,
	room: &RoomId,
	user: &UserId,
	bound: PduCount,
	current: Snapshot,
) -> Result<Snapshot> {
	let member = |pdu: Option<_>| {
		pdu.ok_or_else(|| err!(Request(Forbidden("No departure after the last join."))))
	};
	let kind = StateEventType::RoomMember;
	let key = user.as_str();
	let (mut entry, mut pdu) = member(
		self.pdu_from_state_checked(&current.state, room, &kind, key)
			.await?,
	)?;
	for _ in 0..MEMBERSHIP_STEPS {
		let event_id = pdu.event_id();
		let hash = self
			.pdu_shortstatehash_checked(event_id)
			.await
			.map_err(|e| {
				err!(Database("Missing or damaged departure history for {event_id}: {e}"))
			})?;
		let mut before = self.strict_snapshot(hash).await?;
		let (previous_entry, previous) = member(
			self.pdu_from_state_checked(&before.state, room, &kind, key)
				.await?,
		)?;
		if previous.membership_for(user) == Some(MembershipState::Join) {
			let content = pdu.get_content::<RoomMemberEventContent>().ok();
			if !content.is_some_and(|content| {
				matches!(content.membership, MembershipState::Leave | MembershipState::Ban)
			}) {
				return Err!(Request(Forbidden("No departure after the last join.")));
			}
			let pos = self
				.services
				.timeline
				.pdu_position(event_id)
				.await?
				.pdu_id(event_id)?
				.ok_or_else(|| err!(Database("Missing timeline position for {event_id}")))?;
			let count = pos.pdu_count();
			if count > bound || self.services.db.is_read_only() {
				return self
					.strict_state_after_count(room, pos.shortroomid(), count.min(bound), current)
					.await;
			}
			before.state.remove(&previous_entry);
			before.state.insert(entry);
			before.hash = None;
			return Ok(before);
		}
		(entry, pdu) = (previous_entry, previous);
	}
	Err!(Request(Forbidden("Too many membership changes since the last join.")))
}

/// Mirrors the clamped departure count and read-only fallback without letting
/// timeline point reads decode unchecked keys or event-to-state pointers.
#[implement(Service)]
async fn strict_state_after_count(
	&self,
	room: &RoomId,
	shortroomid: [u8; 8],
	count: PduCount,
	current: Snapshot,
) -> Result<Snapshot> {
	let db = &self.services.db;
	let row = db["roomid_shortroomid"]
		.get(room)
		.await
		.map_err(|e| err!(Database("Failed to read short room ID for {room}: {e}")))?;
	if row.as_ref() != shortroomid.as_slice() {
		return Err!(Database("Short room ID for {room} does not match departure position"));
	}
	let at = RawPduId::from(PduId {
		shortroomid: u64::from_be_bytes(shortroomid),
		count,
	});
	let timeline = &db["pduid_pdu"];
	if !db.is_read_only()
		&& let Some(row) = timeline.get(&at).await.present()?
	{
		let pdu = self.strict_timeline_pdu(&row, at, room).await?;
		let event = pdu.event_id();
		let id = self
			.shorteventid_checked(event)
			.await
			.map_err(|e| err!(Database("Failed to read short event ID for {event}: {e}")))?;
		if let Some(hash) = self
			.before_statehash_checked(event, id)
			.await
			.present()?
		{
			let mut snapshot = self.strict_snapshot(hash).await?;
			if let Some(key) = pdu.state_key() {
				let kind = pdu.kind().to_cow_str().as_ref().into();
				let Mapped::Event(slot) = self
					.shortstatekey_checked(&kind, key)
					.await
					.map_err(|e| err!(Database("Failed to read state slot {kind}/{key}: {e}")))?
				else {
					return Err!(Database("Damaged state slot {kind}/{key}"));
				};
				let first = compress_state_event(slot, 0);
				let last = compress_state_event(slot, u64::MAX);
				let mut entries = snapshot.state.range(first..=last);
				if let Some(&entry) = entries.next() {
					if entries.next().is_some() {
						return Err!(Database(
							"Duplicate state slot {kind}/{key} before {event}"
						));
					}
					snapshot.state.remove(&entry);
				}
				snapshot
					.state
					.insert(compress_state_event(slot, id));
				snapshot.hash = None;
			}
			return Ok(snapshot);
		}
	}

	let next = timeline
		.raw_keys_from(&at)
		.try_skip_while(|key| futures::future::ready(Ok(*key == at.as_bytes())));
	pin_mut!(next);
	let Some(key) = next
		.try_next()
		.await?
		.filter(|key| key.starts_with(&shortroomid))
	else {
		return Ok(current);
	};
	let next = RawPduId::try_from_bytes(key)
		.ok_or_else(|| err!(Database("Invalid timeline key for {room}")))?;
	let row = timeline
		.get(&next)
		.await
		.map_err(|e| err!(Database("Failed to read next timeline PDU for {room}: {e}")))?;
	let pdu = self.strict_timeline_pdu(&row, next, room).await?;
	let hash = self
		.pdu_shortstatehash_checked(pdu.event_id())
		.await
		.map_err(|e| err!(Database("Failed to read before-state for {}: {e}", pdu.event_id())))?;
	self.strict_snapshot(hash).await
}

#[implement(Service)]
async fn strict_timeline_pdu(
	&self,
	row: &[u8],
	expected: RawPduId,
	room: &RoomId,
) -> Result<Pdu> {
	let pdu: Pdu = serde_json::from_slice(row)
		.map_err(|e| err!(Database("Invalid timeline PDU for {room}: {e}")))?;
	let event = pdu.event_id();
	if pdu.room_id() != room {
		return Err!(Database("Timeline PDU {event} is not in {room}"));
	}
	let position = self
		.services
		.timeline
		.pdu_position(event)
		.await
		.and_then(|position| position.pdu_id(event))
		.map_err(|e| err!(Database("Failed to read timeline position for {event}: {e}")))?;
	if position != Some(expected) {
		return Err!(Database("Timeline position for {event} does not match its row in {room}"));
	}
	Ok(pdu)
}
