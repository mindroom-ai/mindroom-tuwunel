mod references;
mod visibility;

use std::{
	collections::{HashMap, HashSet, hash_map::Entry},
	ops::RangeInclusive,
	str::from_utf8,
	sync::Arc,
};

use futures::{TryStreamExt, stream};
use ruma::{
	CanonicalJsonObject, RoomId, UserId,
	events::{
		StateEventType,
		room::member::{MembershipState, RoomMemberEventContent},
	},
};
use tuwunel_core::{Err, Result, err, implement, result::NotFound, utils::stream::BroadbandExt};
use tuwunel_database::{Get, Handle, Map, SEP};
use tuwunel_matrix::{Event, Pdu};

use super::{
	Service,
	checked::{event_id, slot_range},
};
use crate::{
	integrity::short_ids::state::apply,
	rooms::{
		ephemeral::type_matches,
		short::ShortStateHash,
		state_compressor::{CompressedState, CompressedStateEvent, parse_compressed_state_event},
		timeline::Mapped,
	},
};

/// Compiled event-type patterns for strict filtered room state.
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

struct Snapshot {
	// A departure snapshot may be derived in memory and have no stored hash.
	hash: Option<ShortStateHash>,
	state: CompressedState,
}

impl Snapshot {
	fn replace_slot(&mut self, old: Option<CompressedStateEvent>, new: CompressedStateEvent) {
		if let Some(old) = old {
			self.state.remove(&old);
		}
		self.state.insert(new);
		self.hash = None;
	}
}

#[implement(Service)]
async fn strict_snapshot(&self, hash: ShortStateHash) -> Result<Snapshot> {
	let Mapped::Event(state) = self
		.full_state_checked(hash)
		.await
		.map_err(|e| err!(Database("Failed to read state snapshot {hash}: {e}")))?
	else {
		return Err!(Database("Damaged state snapshot {hash}"));
	};
	Ok(Snapshot { hash: Some(hash), state })
}

/// Checks for a readable encryption event in current state, without trusting stored rows.
///
/// Like `is_encrypted_room`, this is best effort. It gates response formatting,
/// including for departure snapshots, and does not replace selected PDU checks.
#[implement(Service)]
async fn is_encrypted_room_checked(&self, room: &RoomId, snapshot: &Snapshot) -> bool {
	let Ok(Mapped::Event(current_hash)) = self.room_shortstatehash_checked(room).await else {
		return false;
	};

	let current;
	let state = if Some(current_hash) == snapshot.hash {
		&snapshot.state
	} else {
		let Ok(Mapped::Event(rebuilt)) = self.full_state_checked(current_hash).await else {
			return false;
		};
		current = rebuilt;
		&current
	};
	matches!(
		self.pdu_from_state_checked(state, room, &StateEventType::RoomEncryption, "")
			.await,
		Ok(Some(_))
	)
}

/// Authorizes the user and returns every selected state PDU, ready to format.
#[implement(Service)]
pub async fn state_filtered_pdus_strict(
	&self,
	room: &RoomId,
	user: &UserId,
	filter: &StateTypeFilter,
) -> Result<Vec<Pdu>> {
	let snapshot = self
		.strict_visible_state(room, user)
		.await?
		.ok_or_else(|| {
			err!(Request(Forbidden("You don't have permission to view the room state.")))
		})?;
	if filter.is_empty() {
		return Ok(Vec::new());
	}

	let db = &self.services.db;
	let entries: Vec<_> = snapshot
		.state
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
		let mut matched = HashMap::new();
		let mut selected = Vec::new();
		for ((key, event), row) in entries.iter().copied().zip(&rows) {
			let (kind, state_key) = decode_slot(row)
				.ok_or_else(|| err!(Database("Invalid reverse state key {key}")))?;
			if !seen.insert((kind, state_key)) {
				return Err!(Database("Duplicate state slot in snapshot for {room}"));
			}
			if *matched
				.entry(kind)
				.or_insert_with(|| filter.matches(kind))
			{
				selected.push((kind.to_owned(), state_key.to_owned(), event));
			}
		}
		selected
	};
	if selected.is_empty() {
		return Ok(Vec::new());
	}

	let rows = batch(
		&db["shorteventid_eventid"],
		selected
			.iter()
			.map(|(_, _, event)| event.to_be_bytes()),
	)
	.await?;
	let mut pdus: Vec<_> = stream::iter(selected.iter().zip(rows))
		.broad_then(async |((kind, key, short), row)| -> Result<Pdu> {
			let id = event_id(&row)
				.ok_or_else(|| err!(Database("Invalid reverse event ID {short}")))?;
			let pdu = self
				.hydrate_state_pdu(&id, *short, room, kind, key)
				.await?;
			for raw in std::iter::once(pdu.content()).chain(pdu.unsigned()) {
				serde_json::from_str::<CanonicalJsonObject>(raw.get())
					.map_err(|e| err!(Database("Non-canonical state PDU {id}: {e}")))?;
			}
			Ok(pdu.served_unfolded_to(Some(user)))
		})
		.try_collect()
		.await?;
	if self
		.is_encrypted_room_checked(room, &snapshot)
		.await
	{
		self.annotate_strict_membership(room, user, &snapshot, &mut pdus)
			.await?;
	}
	Ok(pdus)
}

/// Reuses the selected snapshot and memoizes just the requester's member slot
/// per before-state, without reconstructing each full historical snapshot.
#[implement(Service)]
async fn annotate_strict_membership(
	&self,
	room: &RoomId,
	user: &UserId,
	snapshot: &Snapshot,
	pdus: &mut [Pdu],
) -> Result {
	let member = StateEventType::RoomMember;
	let key = user.as_str();
	let range = match self
		.shortstatekey_checked(&member, key)
		.await
		.present()?
	{
		| Some(Mapped::Event(slot)) => Some(slot_range(slot)),
		| Some(Mapped::Damaged) => return Err!(Database("Damaged member slot for {user}")),
		| None => None,
	};
	let mut slots = HashMap::new();
	if let Some(hash) = snapshot.hash {
		slots.insert(hash, project_member_slot(&snapshot.state, range.as_ref()));
	}
	let mut memberships = HashMap::<_, MembershipState>::new();
	for pdu in pdus {
		let membership = if let Some(membership) = pdu.membership_for(user) {
			membership
		} else if let Some(hash) = self
			.pdu_shortstatehash_checked(pdu.event_id())
			.await
			.present()?
		{
			let state = self
				.strict_member_slot(hash, range.as_ref(), &mut slots)
				.await?;
			if state.len() > 1 {
				return Err!(Database("Duplicate member slot for {user} in state {hash}"));
			}
			if let Some(&event) = state.first() {
				match memberships.entry(event) {
					| Entry::Occupied(entry) => entry.get().clone(),
					| Entry::Vacant(entry) => {
						let membership = self
							.pdu_from_state_entry_checked(event, room, &member, key)
							.await?
							.get_content::<RoomMemberEventContent>()
							.map_or(MembershipState::Leave, |content| content.membership);
						entry.insert(membership.clone());
						membership
					},
				}
			} else {
				MembershipState::Leave
			}
		} else {
			MembershipState::Leave
		};
		pdu.add_membership(&membership)
			.map_err(|e| err!(Database("Cannot annotate state PDU {}: {e}", pdu.event_id())))?;
	}
	Ok(())
}

#[implement(Service)]
async fn strict_member_slot<'a>(
	&self,
	hash: ShortStateHash,
	range: Option<&RangeInclusive<CompressedStateEvent>>,
	slots: &'a mut HashMap<ShortStateHash, CompressedState>,
) -> Result<&'a CompressedState> {
	if !slots.contains_key(&hash) {
		let Some(chain) = self
			.checked_diff_chain(hash, |parent| slots.contains_key(&parent))
			.await
			.map_err(|e| err!(Database("Failed to read state snapshot {hash}: {e}")))?
		else {
			return Err!(Database("Damaged state snapshot {hash}"));
		};
		let mut slot = chain
			.last()
			.and_then(|(_, diff)| diff.parent)
			.map_or_else(CompressedState::new, |parent| slots[&parent].clone());
		// Restricting a set to one slot commutes with union and difference.
		// Keep all entries until the requested state: a later layer can remove duplicates.
		for (hash, mut diff) in chain.into_iter().rev() {
			diff.added = project_member_slot(&diff.added, range);
			diff.removed = project_member_slot(&diff.removed, range);
			slot = apply(slot, diff);
			slots.insert(hash, slot.clone());
		}
	}
	Ok(&slots[&hash])
}

fn project_member_slot(
	state: &CompressedState,
	range: Option<&RangeInclusive<CompressedStateEvent>>,
) -> CompressedState {
	range.map_or_else(CompressedState::new, |range| state.range(range.clone()).copied().collect())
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
