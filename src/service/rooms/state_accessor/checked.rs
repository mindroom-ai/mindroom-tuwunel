//! Check-only reads of room state.
//!
//! The live readers rebuild a room's state through typed decoders, an unchecked
//! slice and a cache of rebuilt chains, so a damaged row there panics, fails, or
//! hides behind a warm cache. Integrity checks and strict reads resolve state
//! through here instead, from storage alone, where a damaged row is `Mapped::Damaged`.

use std::{collections::BTreeSet, ops::RangeInclusive, str::from_utf8};

use futures::TryFutureExt;
use ruma::{EventId, OwnedEventId, RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, implement, result::NotFound, utils::u64_from_bytes};

use super::Service;
use crate::{
	integrity::short_ids::state::{Diff, apply, layer},
	rooms::{
		short::{ShortStateHash, ShortStateKey},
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
	match self.room_shortstatehash_checked(room_id).await? {
		| Mapped::Damaged => Ok(Mapped::Damaged),
		| Mapped::Event(hash) => self.full_state_checked(hash).await,
	}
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

/// Reads the chain newest first, stopping before a previously validated layer.
/// Missing, malformed, overlapping, or cyclic layers return `None`.
#[implement(Service)]
pub(super) async fn checked_diff_chain(
	&self,
	shortstatehash: ShortStateHash,
	validated: impl Fn(ShortStateHash) -> bool,
) -> Result<Option<Vec<(ShortStateHash, Diff)>>> {
	let mut chain = Vec::new();
	let mut visited = BTreeSet::new();
	let mut next = Some(shortstatehash);
	while let Some(hash) = next.filter(|&hash| !validated(hash)) {
		if !visited.insert(hash) {
			return Ok(None);
		}
		let Some(diff) = layer(&self.services.db, hash).await? else {
			return Ok(None);
		};
		if !diff.added.is_disjoint(&diff.removed) {
			return Ok(None);
		}
		next = diff.parent;
		chain.push((hash, diff));
	}
	Ok(Some(chain))
}

/// Finds the event one tuple holds in a rebuilt state, as `state_get_id` does,
/// from storage alone.
///
/// A tuple without a short id, or one the state does not hold, fails as there. A
/// zero or malformed short id, a duplicate slot, or a short event id with no
/// valid event id behind it is `Mapped::Damaged`. A failed read keeps its own
/// error, which the live reader wraps for the event id.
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
pub(super) async fn state_entry_checked(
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

	let mut entries = state.range(slot_range(shortstatekey));
	match (entries.next(), entries.next()) {
		| (None, _) => Err!(Request(NotFound("Not found in room state"))),
		| (Some(&entry), None) => Ok(Mapped::Event(entry)),
		| (Some(_), Some(_)) => Ok(Mapped::Damaged),
	}
}

#[implement(Service)]
pub(super) async fn shortstatekey_checked(
	&self,
	event_type: &StateEventType,
	state_key: &str,
) -> Result<Mapped<ShortStateKey>> {
	let value = self.services.db["statekey_shortstatekey"]
		.qry(&(event_type, state_key))
		.await?;
	match u64_from_bytes(&value) {
		| Ok(0) | Err(_) => Ok(Mapped::Damaged),
		| Ok(slot) => Ok(Mapped::Event(slot)),
	}
}

#[implement(Service)]
pub(super) async fn state_event_id_checked(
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

pub(super) fn slot_range(slot: ShortStateKey) -> RangeInclusive<CompressedStateEvent> {
	compress_state_event(slot, 0)..=compress_state_event(slot, u64::MAX)
}
