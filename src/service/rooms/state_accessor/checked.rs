//! Reads room state without trusting stored rows or the live snapshot cache.
//!
//! Integrity checks and state access decisions use these readers so damaged
//! diffs return `Mapped::Damaged` rather than panicking or recursing indefinitely.

use std::str::from_utf8;

use futures::TryFutureExt;
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, err, implement, result::NotFound, utils::u64_from_bytes};
use tuwunel_matrix::{Event, Pdu};

use super::Service;
use crate::{
	integrity::short_ids::state::apply,
	rooms::{
		short::{ShortEventId, ShortStateHash},
		state_compressor::{
			CompressedState, CompressedStateEvent, compress_state_event,
			parse_compressed_state_event,
		},
		timeline::Mapped,
	},
};

/// Finds the event one tuple holds in a room's current state, as
/// `room_state_get_id` does, from storage alone.
///
/// Every outcome is the one that function gives, except that damage it would
/// panic or fail on, or whose leading bytes a release build would accept, is
/// `Mapped::Damaged`, and a failed read keeps its own error where that function
/// wraps it. The state is rebuilt before the tuple's short id is read, so a
/// damaged state is reported even for a tuple without one.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_get_id_checked(
	&self,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	match self.room_state_checked(room_id).await? {
		| Mapped::Damaged => Ok(Mapped::Damaged),
		| Mapped::Event(state) =>
			self.state_get_id_checked(&state, event_type, state_key)
				.await,
	}
}

/// Rebuilds a room's current state as `room_state_get_id` does, from storage
/// alone.
///
/// A room with no current state fails as there. The state pointer and each diff
/// on its chain are decoded untrusted, so one that does not decode, a missing
/// diff, overlapping added and removed entries, or a loop is `Mapped::Damaged`,
/// where the live reader panics, fails, never returns, or in a release build
/// reads the leading bytes of a value longer than it expects. A failed read
/// keeps its own error, which the live reader wraps for a diff. The cache of
/// rebuilt chains is not read, so a warm one cannot hide damage.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(crate) async fn room_state_checked(
	&self,
	room_id: &RoomId,
) -> Result<Mapped<CompressedState>> {
	let Mapped::Event(shortstatehash) = self.room_shortstatehash_checked(room_id).await? else {
		return Ok(Mapped::Damaged);
	};

	self.full_state_checked(shortstatehash).await
}

/// Reads the current state hash without accepting a malformed room pointer.
#[implement(Service)]
pub(super) async fn room_shortstatehash_checked(
	&self,
	room_id: &RoomId,
) -> Result<Mapped<ShortStateHash>> {
	let value = self.services.db["roomid_shortstatehash"]
		.get(room_id)
		.await?;
	Ok(u64_from_bytes(&value).map_or(Mapped::Damaged, Mapped::Event))
}

/// Rebuilds one state from its diff chain as `load_shortstatehash_info` does.
///
/// Each diff adds its entries to its parent's state and then takes its removed
/// ones away, while a root's added entries are the whole state.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self))]
pub(super) async fn full_state_checked(
	&self,
	shortstatehash: ShortStateHash,
) -> Result<Mapped<CompressedState>> {
	let Some(chain) = self
		.services
		.state_compressor
		.checked_diff_chain(shortstatehash, |_| false)
		.await?
	else {
		return Ok(Mapped::Damaged);
	};

	let state = chain
		.into_iter()
		.rev()
		.fold(CompressedState::new(), |state, (_, diff)| apply(state, diff));

	Ok(Mapped::Event(state))
}

/// Reads an event's before-state pointer. An absent forward ID or pointer is
/// not found, but a broken reverse mapping is damage.
#[implement(Service)]
pub(super) async fn pdu_shortstatehash_checked(
	&self,
	event_id: &EventId,
) -> Result<ShortStateHash> {
	let id = self.shorteventid_checked(event_id).await?;
	self.before_statehash_checked(event_id, id).await
}

#[implement(Service)]
pub(super) async fn before_statehash_checked(
	&self,
	event: &EventId,
	id: ShortEventId,
) -> Result<ShortStateHash> {
	let reverse = self.services.db["shorteventid_eventid"]
		.get(&id.to_be_bytes())
		.await
		.map_err(|e| err!(Database("Failed to read reverse short event ID for {event}: {e}")))?;
	if event_id(&reverse).as_deref() != Some(event) {
		return Err!(Database("Short event ID {id} does not map back to {event}"));
	}
	let row = self.services.db["shorteventid_shortstatehash"]
		.get(&id.to_be_bytes())
		.await?;
	u64_from_bytes(&row).map_err(|_| err!(Database("Invalid before-state pointer for {event}")))
}

#[implement(Service)]
pub(super) async fn shorteventid_checked(&self, event_id: &EventId) -> Result<ShortEventId> {
	let row = self.services.db["eventid_shorteventid"]
		.get(event_id)
		.await?;
	u64_from_bytes(&row).map_err(|_| err!(Database("Invalid short event ID for {event_id}")))
}

/// Verifies that the resolved event ID maps back to its snapshot short ID.
#[implement(Service)]
pub(super) async fn check_shorteventid(
	&self,
	event_id: &EventId,
	expected: ShortEventId,
) -> Result {
	let shorteventid = self
		.shorteventid_checked(event_id)
		.await
		.map_err(|e| err!(Database("Failed to read short event ID for {event_id}: {e}")))?;
	if shorteventid != expected {
		return Err!(Database("Event ID {event_id} does not match its state slot short ID"));
	}
	Ok(())
}

/// Loads a state slot for a strict read. Only the absence of the slot returns `None`;
/// a missing or damaged event referenced by that slot is a database error.
#[implement(Service)]
pub(super) async fn pdu_from_state_checked(
	&self,
	state: &CompressedState,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Option<(CompressedStateEvent, Pdu)>> {
	let slot = self
		.state_entry_checked(state, event_type, state_key)
		.await
		.present()?;
	let Some(slot) = slot else { return Ok(None) };
	let Mapped::Event(entry) = slot else {
		return Err!(Database("Damaged state slot {event_type}/{state_key}"));
	};
	let pdu = self
		.pdu_from_state_entry_checked(entry, room_id, event_type, state_key)
		.await?;
	Ok(Some((entry, pdu)))
}

#[implement(Service)]
pub(super) async fn pdu_from_state_entry_checked(
	&self,
	entry: CompressedStateEvent,
	room_id: &RoomId,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Pdu> {
	let Mapped::Event(event_id) = self.state_event_id_checked(entry).await? else {
		return Err!(Database(
			"Missing or invalid event ID for state slot {event_type}/{state_key}"
		));
	};
	self.check_shorteventid(&event_id, parse_compressed_state_event(entry).1)
		.await?;
	let pdu = self.strict_pdu(&event_id).await?;
	check_state_slot(&pdu, room_id, event_type.to_cow_str().as_ref(), state_key)?;
	Ok(pdu)
}

/// Reads the full PDU. A positioned event must have its accepted row.
#[implement(Service)]
pub(super) async fn strict_pdu(&self, event_id: &EventId) -> Result<Pdu> {
	let db = &self.services.db;
	let position = async || {
		self.services
			.timeline
			.pdu_position(event_id)
			.await
			.map_err(|e| err!(Database("Failed to read timeline position of {event_id}: {e}")))?
			.pdu_id(event_id)
	};
	let row = if let Some(id) = position().await? {
		db["pduid_pdu"].get(&id).await
	} else {
		let outlier = db["eventid_outlierpdu"].get(event_id).await;
		// Promotion may have moved the outlier to the timeline after the position read.
		match outlier {
			| Err(e) if e.is_missing() => match position().await? {
				| Some(id) => db["pduid_pdu"].get(&id).await,
				| None => Err(e),
			},
			| row => row,
		}
	}
	.map_err(|e| err!(Database("Failed to read state PDU {event_id}: {e}")))?;
	let pdu: Pdu = serde_json::from_slice(&row)
		.map_err(|e| err!(Database("Invalid state PDU {event_id}: {e}")))?;
	if pdu.event_id() != event_id {
		return Err!(Database("Stored PDU does not match event ID {event_id}"));
	}
	Ok(pdu)
}

/// Finds the event one tuple holds in a rebuilt state, as `state_get_id` does,
/// from storage alone.
///
/// A tuple without a short id, or one the state does not hold, fails as there. A
/// short id that does not decode, a duplicate slot, or a short event id with
/// no valid event id behind it is `Mapped::Damaged`. A failed read keeps its
/// own error, which the live reader wraps for the event id.
#[implement(Service)]
#[tracing::instrument(level = "debug", skip(self, state))]
pub(crate) async fn state_get_id_checked(
	&self,
	state: &CompressedState,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<OwnedEventId>> {
	match self
		.state_entry_checked(state, event_type, state_key)
		.await?
	{
		| Mapped::Damaged => Ok(Mapped::Damaged),
		| Mapped::Event(entry) => self.state_event_id_checked(entry).await,
	}
}

#[implement(Service)]
async fn state_entry_checked(
	&self,
	state: &CompressedState,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<CompressedStateEvent>> {
	let Mapped::Event(shortstatekey) = self
		.shortstatekey_checked(event_type, state_key)
		.await?
	else {
		return Ok(Mapped::Damaged);
	};

	let start = compress_state_event(shortstatekey, 0);
	let end = compress_state_event(shortstatekey, u64::MAX);
	let mut entries = state.range(start..=end);
	let Some(&entry) = entries.next() else {
		return Err!(Request(NotFound("Not found in room state")));
	};
	if entries.next().is_some() {
		return Ok(Mapped::Damaged);
	}

	Ok(Mapped::Event(entry))
}

#[implement(Service)]
pub(super) async fn shortstatekey_checked(
	&self,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<u64>> {
	let row = self.services.db["statekey_shortstatekey"]
		.qry(&(event_type, state_key))
		.await?;
	Ok(u64_from_bytes(&row).map_or(Mapped::Damaged, Mapped::Event))
}

#[implement(Service)]
async fn state_event_id_checked(
	&self,
	entry: CompressedStateEvent,
) -> Result<Mapped<OwnedEventId>> {
	let (_, shorteventid) = parse_compressed_state_event(entry);
	let event_id = self.services.db["shorteventid_eventid"]
		.get(&shorteventid.to_be_bytes())
		.map_ok(|value| event_id(&value))
		.await
		.present()?
		.flatten();

	Ok(event_id.map_or(Mapped::Damaged, Mapped::Event))
}

pub(super) fn event_id(value: &[u8]) -> Option<OwnedEventId> {
	from_utf8(value)
		.ok()
		.and_then(|id| EventId::parse(id).ok())
}

/// Confirms that a decoded PDU belongs to the state slot being read.
pub(super) fn check_state_slot(pdu: &Pdu, room_id: &RoomId, kind: &str, key: &str) -> Result {
	if pdu.room_id() != room_id || pdu.kind().to_cow_str() != kind || pdu.state_key() != Some(key)
	{
		return Err!(Database("State PDU {} does not match its snapshot slot", pdu.event_id()));
	}
	Ok(())
}
