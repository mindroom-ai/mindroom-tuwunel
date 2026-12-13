use std::{collections::HashSet, str::from_utf8, sync::Arc};

use futures::{TryStreamExt, stream};
use ruma::{EventId, RoomId, events::StateEventType};
use tuwunel_core::{Err, Result, err, implement, utils::stream::BroadbandExt};
use tuwunel_database::{Get, Handle, Map, SEP};
use tuwunel_matrix::{Event, Pdu};

use crate::rooms::{
	ephemeral::type_matches,
	short::ShortStateHash,
	state_compressor::{CompressedState, parse_compressed_state_event},
	timeline::Mapped,
};

/// Compiled MSC4497 event-type patterns.
pub struct StateTypeFilter {
	match_all: bool,
	exact: HashSet<String>,
	wildcards: Vec<String>,
}

impl StateTypeFilter {
	/// Compiles exact types and wildcard patterns, ignoring duplicates.
	#[must_use]
	pub fn from_patterns(patterns: Vec<String>) -> Self {
		let mut exact = HashSet::new();
		let mut wildcards = HashSet::new();
		for mut pattern in patterns {
			if !pattern.contains('*') {
				exact.insert(pattern);
				continue;
			}
			let mut star = false;
			pattern.retain(|c| !std::mem::replace(&mut star, c == '*') || c != '*');
			if pattern == "*" {
				return Self {
					match_all: true,
					exact: HashSet::new(),
					wildcards: Vec::new(),
				};
			}
			wildcards.insert(pattern);
		}
		Self {
			match_all: false,
			exact,
			wildcards: wildcards.into_iter().collect(),
		}
	}

	/// Whether the filter selects no types.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		!self.match_all && self.exact.is_empty() && self.wildcards.is_empty()
	}

	/// Whether the filter selects this event type.
	#[must_use]
	pub fn matches(&self, event_type: &str) -> bool {
		self.match_all
			|| self.exact.contains(event_type)
			|| self
				.wildcards
				.iter()
				.any(|pattern| type_matches(pattern, event_type))
	}
}

/// Checks for a readable encryption event in current state, without trusting stored rows.
///
/// Like `is_encrypted_room`, this is best effort. It gates response formatting,
/// including for departure snapshots, and does not replace selected PDU checks.
#[implement(super::Service)]
async fn is_encrypted_room_checked(
	&self,
	room_id: &RoomId,
	shortstatehash: ShortStateHash,
	state: &CompressedState,
) -> bool {
	let Ok(Mapped::Event(current_hash)) = self.room_shortstatehash_checked(room_id).await else {
		return false;
	};

	let current;
	let state = if current_hash == shortstatehash {
		state
	} else {
		let Ok(Mapped::Event(rebuilt)) = self.full_state_checked(current_hash).await else {
			return false;
		};
		current = rebuilt;
		&current
	};
	self.pdu_from_state_checked(state, &StateEventType::RoomEncryption, "")
		.await
		.is_ok()
}

/// Reads every selected PDU from one checked state snapshot, or fails the entire read.
/// For a nonempty result, also reports current encryption for response formatting.
#[implement(super::Service)]
pub async fn state_filtered_pdus_strict(
	&self,
	room_id: &RoomId,
	shortstatehash: ShortStateHash,
	filter: &StateTypeFilter,
) -> Result<(Vec<Pdu>, bool)> {
	let Mapped::Event(state) = self
		.full_state_checked(shortstatehash)
		.await
		.map_err(|e| err!(Database("Failed to read state snapshot {shortstatehash}: {e}")))?
	else {
		return Err!(Database("Damaged state snapshot {shortstatehash}"));
	};
	if filter.is_empty() {
		return Ok((Vec::new(), false));
	}

	let db = &self.services.db;
	let entries: Vec<_> = state
		.iter()
		.copied()
		.map(parse_compressed_state_event)
		.collect();
	let selected = {
		let rows = batch(
			&db["shortstatekey_statekey"],
			entries.iter().map(|(key, _)| key.to_be_bytes()),
		)
		.await?;
		let mut seen = HashSet::with_capacity(entries.len());
		let mut selected = Vec::new();
		for ((key, event), row) in entries.iter().copied().zip(&rows) {
			let (kind, state_key) = decode_slot(row)
				.ok_or_else(|| err!(Database("Invalid reverse state key {key}")))?;
			if !seen.insert((kind, state_key)) {
				return Err!(Database("Duplicate state slot in snapshot {shortstatehash}"));
			}
			if filter.matches(kind) {
				selected.push((kind.to_owned(), state_key.to_owned(), event));
			}
		}
		selected
	};
	if selected.is_empty() {
		return Ok((Vec::new(), false));
	}

	let rows = batch(
		&db["shorteventid_eventid"],
		selected
			.iter()
			.map(|(_, _, event)| event.to_be_bytes()),
	)
	.await?;
	let pdus = stream::iter(selected.iter().zip(rows))
		.broad_then(async |((kind, state_key, event), row)| {
			let event_id = from_utf8(&row)
				.ok()
				.and_then(|id| EventId::parse(id).ok())
				.ok_or_else(|| err!(Database("Invalid reverse event ID {event}")))?;
			let position = self
				.services
				.timeline
				.pdu_position(&event_id)
				.await
				.map_err(|e| {
					err!(Database("Failed to read timeline position of {event_id}: {e}"))
				})?;
			let row = match position.pdu_id(&event_id)? {
				| Some(id) => db["pduid_pdu"].get(&id).await,
				| None => db["eventid_outlierpdu"].get(&event_id).await,
			}
			.map_err(|e| err!(Database("Failed to read state PDU {event_id}: {e}")))?;
			let pdu: Pdu = serde_json::from_slice(&row)
				.map_err(|e| err!(Database("Invalid state PDU {event_id}: {e}")))?;
			if pdu.event_id() != event_id
				|| pdu.room_id() != room_id
				|| pdu.kind().to_cow_str() != kind.as_str()
				|| pdu.state_key() != Some(state_key.as_str())
			{
				return Err!(Database("State PDU {event_id} does not match its snapshot slot"));
			}
			Ok(pdu)
		})
		.try_collect()
		.await?;
	let encrypted = self
		.is_encrypted_room_checked(room_id, shortstatehash, &state)
		.await;
	Ok((pdus, encrypted))
}

async fn batch<'a>(
	map: &'a Arc<Map>,
	keys: impl ExactSizeIterator<Item = [u8; 8]> + Send + 'a,
) -> Result<Vec<Handle<'a>>> {
	let count = keys.len();
	let rows: Vec<_> = stream::iter(keys)
		.get(map)
		.try_collect()
		.await
		.map_err(|e| err!(Database("Failed to batch-read {}: {e}", map.name())))?;
	if rows.len() != count {
		return Err!(Database("Incomplete batch read from {}", map.name()));
	}
	Ok(rows)
}

fn decode_slot(row: &[u8]) -> Option<(&str, &str)> {
	let mut fields = row.split(|&b| b == SEP);
	let kind = from_utf8(fields.next()?).ok()?;
	let key = from_utf8(fields.next()?).ok()?;
	fields.next().is_none().then_some((kind, key))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn decodes_exactly_two_utf8_fields() {
		assert_eq!(decode_slot(b"m.room.create\xff"), Some(("m.room.create", "")));
		assert_eq!(decode_slot(b"x\xffkey\0"), Some(("x", "key\0")));
		for damaged in
			[b"missing".as_slice(), b"x\xffkey\xfftrailing", b"\xfe\xffkey", b"x\xff\xfe"]
		{
			assert_eq!(decode_slot(damaged), None);
		}
	}

	#[test]
	fn compiles_exact_and_normalized_wildcard_patterns() {
		let filter = StateTypeFilter::from_patterns(
			["m.room.member", "m.room.member", "α**中*ω", "α*中**ω"]
				.map(str::to_owned)
				.into(),
		);
		assert_eq!(filter.exact.len(), 1);
		assert_eq!(filter.wildcards, ["α*中*ω"]);
		for matched in ["m.room.member", "α中ω", "α🦊中éω"] {
			assert!(filter.matches(matched), "{matched}");
		}
		for unmatched in ["m.room.members", "Xα中ω", "α中ωX", "αω中"] {
			assert!(!filter.matches(unmatched), "{unmatched}");
		}
		let all = StateTypeFilter::from_patterns(vec!["***".into()]);
		assert!(!all.is_empty());
		assert!(all.matches("any.type"));
		let empty = StateTypeFilter::from_patterns(Vec::new());
		assert!(empty.is_empty());
		assert!(!empty.matches("any.type"));
	}
}
