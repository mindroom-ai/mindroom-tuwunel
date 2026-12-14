//! Checked references needed to select and hydrate filtered room state.

use ruma::{EventId, RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, err, result::NotFound, utils::u64_from_bytes};
use tuwunel_matrix::{Event, Pdu};

use crate::rooms::{
	short::{ShortEventId, ShortStateHash},
	state_accessor::{Service, checked::event_id},
	state_compressor::{CompressedState, CompressedStateEvent, parse_compressed_state_event},
	timeline::Mapped,
};

impl Service {
	/// Reads an event's before-state pointer. An absent forward ID or pointer is
	/// not found, but a broken reverse mapping is damage.
	pub(super) async fn pdu_shortstatehash_checked(
		&self,
		event: &EventId,
	) -> Result<ShortStateHash> {
		let id = self.shorteventid_checked(event).await?;
		self.before_statehash_checked(event, id).await
	}

	pub(super) async fn before_statehash_checked(
		&self,
		event: &EventId,
		id: ShortEventId,
	) -> Result<ShortStateHash> {
		let reverse = self.services.db["shorteventid_eventid"]
			.get(&id.to_be_bytes())
			.await
			.map_err(|e| {
				err!(Database("Failed to read reverse short event ID for {event}: {e}"))
			})?;
		if event_id(&reverse).as_deref() != Some(event) {
			return Err!(Database("Short event ID {id} does not map back to {event}"));
		}
		let row = self.services.db["shorteventid_shortstatehash"]
			.get(&id.to_be_bytes())
			.await?;
		u64_from_bytes(&row)
			.map_err(|_| err!(Database("Invalid before-state pointer for {event}")))
	}

	pub(super) async fn shorteventid_checked(&self, event_id: &EventId) -> Result<ShortEventId> {
		let row = self.services.db["eventid_shorteventid"]
			.get(event_id)
			.await?;
		match u64_from_bytes(&row) {
			| Ok(0) | Err(_) => Err!(Database("Invalid short event ID for {event_id}")),
			| Ok(short) => Ok(short),
		}
	}

	/// Verifies that the resolved event ID maps back to its snapshot short ID.
	async fn check_shorteventid(&self, event_id: &EventId, expected: ShortEventId) -> Result {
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
	pub(super) async fn pdu_from_state_checked(
		&self,
		state: &CompressedState,
		room_id: &RoomId,
		event_type: &StateEventType,
		state_key: &str,
	) -> Result<Option<(CompressedStateEvent, Pdu)>> {
		match self
			.state_entry_checked(state, event_type, state_key)
			.await
			.present()?
		{
			| Some(Mapped::Event(entry)) => self
				.pdu_from_state_entry_checked(entry, room_id, event_type, state_key)
				.await
				.map(|pdu| Some((entry, pdu))),
			| Some(Mapped::Damaged) =>
				Err!(Database("Damaged state slot {event_type}/{state_key}")),
			| None => Ok(None),
		}
	}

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
		let (_, short) = parse_compressed_state_event(entry);
		let kind = event_type.to_cow_str();
		self.hydrate_state_pdu(&event_id, short, room_id, kind.as_ref(), state_key)
			.await
	}

	pub(super) async fn hydrate_state_pdu(
		&self,
		event_id: &EventId,
		short: ShortEventId,
		room: &RoomId,
		kind: &str,
		key: &str,
	) -> Result<Pdu> {
		self.check_shorteventid(event_id, short).await?;
		let pdu = self.strict_pdu(event_id).await?;
		check_state_slot(pdu, room, kind, key)
	}

	/// Reads the full PDU. A positioned event must have its accepted row.
	async fn strict_pdu(&self, event_id: &EventId) -> Result<Pdu> {
		let db = &self.services.db;
		let position = async || {
			self.services
				.timeline
				.pdu_position(event_id)
				.await
				.map_err(|e| {
					err!(Database("Failed to read timeline position of {event_id}: {e}"))
				})?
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
}

/// Confirms that a decoded PDU belongs to the state slot being read.
fn check_state_slot(pdu: Pdu, room_id: &RoomId, kind: &str, key: &str) -> Result<Pdu> {
	if pdu.room_id() != room_id || pdu.kind().to_cow_str() != kind || pdu.state_key() != Some(key)
	{
		return Err!(Database("State PDU {} does not match its snapshot slot", pdu.event_id()));
	}
	Ok(pdu)
}
