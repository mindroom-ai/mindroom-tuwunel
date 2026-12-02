use std::{
	borrow::Cow,
	collections::{HashMap, hash_map::Entry},
};

use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, ID_MAX_BYTES, OwnedRoomId, OwnedUserId, RoomId,
	RoomVersionId, UserId,
	api::federation::membership::RawStrippedState,
	events::{AnyStrippedStateEvent, StateEventType, StateKey},
	room_version_rules::RoomIdFormatVersion,
	serde::{JsonObject, Raw},
};
use serde::{Deserialize, Serialize};
use tuwunel_core::{Result, implement};
use tuwunel_matrix::{Event, PduEvent, event::gen_event_id, pdu::MAX_SERVED_PDU_BYTES};

use super::Service;

/// The `(type, state_key)` pair naming one cell of a room's state.
type StateCell = (StateEventType, StateKey);

/// The chosen entry per cell, and the entries chosen so far in array order.
type Accumulator = (HashMap<StateCell, usize>, Vec<RawStrippedState>);

/// The cell an entry names, borrowed where its JSON needs no unescaping.
#[derive(Deserialize)]
struct Cell<'a> {
	#[serde(rename = "type", borrow)]
	kind: Cow<'a, str>,

	#[serde(borrow)]
	state_key: Cow<'a, str>,
}

/// The only fields of a stripped state event sent to clients.
#[derive(Deserialize, Serialize)]
struct ClientStrippedEvent {
	content: JsonObject,
	sender: OwnedUserId,
	state_key: String,
	// Keep the wire spelling; StateEventType normalizes aliases.
	#[serde(rename = "type")]
	kind: String,
}

impl ClientStrippedEvent {
	fn into_raw(mut self) -> Option<Raw<AnyStrippedStateEvent>> {
		// OwnedUserId accepts historical senders allowed in events. Enforce the
		// PDU field size limit even when Ruma allows longer identifiers.
		if self.sender.as_str().len() > ID_MAX_BYTES || self.kind.is_empty() {
			return None;
		}

		if self.kind == "m.room.member" {
			for field in ["displayname", "avatar_url"] {
				if self
					.content
					.get(field)
					.is_some_and(|value| !value.is_string() && !value.is_null())
				{
					self.content.remove(field);
				}
			}
		}

		Raw::new(&self).ok().map(Raw::cast_unchecked)
	}
}

/// MSC4311 verdict for the create event carried in federated stripped state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrippedCreateVerdict {
	/// A full create PDU bound to the room with valid signatures.
	Valid,

	/// No `m.room.create` event was present.
	Missing,

	/// A create event was present only in the legacy stripped form.
	NotPdu,

	/// A create PDU was present but does not bind to the room.
	WrongRoom,

	/// A create PDU was present but failed signature or hash checks.
	BadSignature,
}

/// Whether a non-`Valid` verdict warrants rejecting an invite or dropping the
/// event from knock state, given the room version and operator policy.
#[must_use]
pub fn enforce_stripped_create(
	verdict: StrippedCreateVerdict,
	v12_room_ids: bool,
	enforce: bool,
) -> bool {
	use StrippedCreateVerdict::*;

	match verdict {
		| Valid => false,
		// A v12+ room's stripped state must carry a create event, and a full PDU
		// must bind to this room, even during the migration window (MSC4311).
		| Missing | WrongRoom => v12_room_ids || enforce,
		| NotPdu | BadSignature => enforce,
	}
}

/// Whether the room version derives room ids from the create event hash
/// (MSC4291, room version 12 and above), which changes how a create event
/// binds to its room.
#[must_use]
pub fn v12_room_ids(room_version: &RoomVersionId) -> bool {
	room_version
		.rules()
		.is_some_and(|rules| matches!(rules.room_id_format, RoomIdFormatVersion::V2))
}

/// Collapse a federated stripped-state array to one entry per state cell.
///
/// The array is state, so two entries sharing a cell are already malformed, and
/// which one a consumer obeys is otherwise decided by its own pick strategy
/// against an ordering the spec never gives.
///
/// A cell's first full PDU wins, and only a cell holding no PDU keeps its first
/// legacy entry. An entry naming no readable cell, missing either half, drops:
/// it addresses no state, and reading a missing `state_key` as the empty one
/// would let a non-state event occupy a real cell and displace it.
#[must_use]
pub fn dedup_stripped_state(state: Vec<RawStrippedState>) -> Vec<RawStrippedState> {
	let (_, kept) = state
		.into_iter()
		.filter_map(|entry| state_cell(&entry).map(|cell| (cell, entry)))
		.fold(Accumulator::default(), |(mut chosen, mut kept), (cell, entry)| {
			match chosen.entry(cell) {
				| Entry::Vacant(vacant) => {
					vacant.insert(kept.len());
					kept.push(entry);
				},
				| Entry::Occupied(occupied) => {
					let held = &mut kept[*occupied.get()];

					if is_legacy(held) && !is_legacy(&entry) {
						*held = entry;
					}
				},
			}

			(chosen, kept)
		});

	kept
}

/// Drop the entries occupying a user's membership cell.
///
/// The invite route appends its own copy of that event, whose sender the origin
/// check bound to the sending server, so a copy the sending server chose is
/// never the one to serve.
pub fn without_member(
	state: Vec<RawStrippedState>,
	user_id: &UserId,
) -> impl Iterator<Item = RawStrippedState> {
	state
		.into_iter()
		.filter(move |entry| !occupies_cell(entry, &StateEventType::RoomMember, user_id.as_str()))
}

fn state_cell(state: &RawStrippedState) -> Option<StateCell> {
	cell(state).map(|cell| (cell.kind.as_ref().into(), cell.state_key.as_ref().into()))
}

pub(super) fn occupies_cell(
	state: &RawStrippedState,
	kind: &StateEventType,
	state_key: &str,
) -> bool {
	cell(state).is_some_and(|cell| {
		cell.state_key == state_key && StateEventType::from(cell.kind.as_ref()) == *kind
	})
}

/// The cell an entry names, borrowed out of the entry's own JSON.
///
/// Borrowing keeps a sender-supplied array off the heap for the comparisons
/// that only need to read a cell. [`state_cell`] pays for an owned copy, which
/// only the dedup map needs.
fn cell(state: &RawStrippedState) -> Option<Cell<'_>> {
	serde_json::from_str(entry_json(state)).ok()
}

#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
fn entry_json(state: &RawStrippedState) -> &str {
	match state {
		| RawStrippedState::Stripped(raw) => raw.json().get(),
		| RawStrippedState::Pdu(raw) => raw.get(),
	}
}

#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
fn is_legacy(state: &RawStrippedState) -> bool { matches!(state, RawStrippedState::Stripped(_)) }

/// Validate a federation stripped-state entry and reduce it to the client shape.
#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
#[must_use]
pub fn into_client_stripped(
	room_id: &RoomId,
	state: RawStrippedState,
) -> Option<Raw<AnyStrippedStateEvent>> {
	match state {
		| RawStrippedState::Stripped(raw) => legacy_to_client_stripped(&raw),
		| RawStrippedState::Pdu(raw) => {
			let mut event: JsonObject = serde_json::from_str(raw.get()).ok()?;

			// PduEvent requires event_id and room_id; a v12 create PDU federates
			// with neither, and neither is needed in the stripped shape.
			event.insert("event_id".into(), "$placeholder".into());
			event
				.entry("room_id")
				.or_insert_with(|| room_id.as_str().into());

			let pdu: PduEvent = serde_json::from_value(event.into()).ok()?;

			pdu_to_client_stripped(&pdu)
		},
	}
}

pub(super) fn legacy_to_client_stripped(
	raw: &Raw<AnyStrippedStateEvent>,
) -> Option<Raw<AnyStrippedStateEvent>> {
	let json = raw.json().get();
	// Serde structs also accept positional arrays; a stripped event is an object.
	if !json.trim_start().starts_with('{') {
		return None;
	}

	serde_json::from_str::<ClientStrippedEvent>(json)
		.ok()?
		.into_raw()
}

pub(super) fn pdu_to_client_stripped(pdu: &PduEvent) -> Option<Raw<AnyStrippedStateEvent>> {
	// Normalize the client projection, not the signed PDU.
	ClientStrippedEvent {
		state_key: pdu.state_key()?.to_owned(),
		kind: pdu.kind.to_string(),
		sender: pdu.sender.clone(),
		content: pdu.get_content().ok()?,
	}
	.into_raw()
}

/// Validate the `m.room.create` event in a federated invite's or knock's
/// stripped state against the stated room (MSC4311). Decision-free: callers map
/// the verdict to their own reject-or-warn policy.
#[implement(Service)]
#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
#[tracing::instrument(level = "debug", skip_all, fields(%room_id))]
pub async fn validate_stripped_create(
	&self,
	state: &[RawStrippedState],
	room_id: &RoomId,
	room_version_id: &RoomVersionId,
) -> Result<StrippedCreateVerdict> {
	let create = state.iter().find_map(|event| match event {
		| RawStrippedState::Pdu(raw) if raw.get().len() <= MAX_SERVED_PDU_BYTES =>
			serde_json::from_str::<CanonicalJsonObject>(raw.get())
				.ok()
				.filter(is_create),
		| RawStrippedState::Pdu(_) | RawStrippedState::Stripped(_) => None,
	});

	let Some(mut create) = create else {
		let stripped = state.iter().any(|event| match event {
			| RawStrippedState::Stripped(raw) =>
				serde_json::from_str::<CanonicalJsonObject>(raw.json().get())
					.is_ok_and(|json| is_create(&json)),
			| RawStrippedState::Pdu(_) => false,
		});

		return Ok(match stripped {
			| true => StrippedCreateVerdict::NotPdu,
			| false => StrippedCreateVerdict::Missing,
		});
	};

	create.remove("unsigned");

	// Room-id binding: v12+ rooms hash the create event (MSC4291); earlier
	// versions compare the create event's room_id field.
	let bound = if v12_room_ids(room_version_id) {
		gen_event_id(&create, room_version_id)
			.ok()
			.and_then(|event_id| OwnedRoomId::from_parts('!', event_id.localpart(), None).ok())
			.is_some_and(|expected| expected == room_id)
	} else {
		create
			.get("room_id")
			.and_then(CanonicalJsonValue::as_str)
			.is_some_and(|id| id == room_id.as_str())
	};

	if !bound {
		return Ok(StrippedCreateVerdict::WrongRoom);
	}

	if self
		.services
		.server_keys
		.verify_event(&create, Some(room_version_id))
		.await
		.is_err()
	{
		return Ok(StrippedCreateVerdict::BadSignature);
	}

	Ok(StrippedCreateVerdict::Valid)
}

fn is_create(json: &CanonicalJsonObject) -> bool {
	let field = |key| json.get(key).and_then(CanonicalJsonValue::as_str);

	field("type") == Some("m.room.create") && field("state_key") == Some("")
}

#[cfg(test)]
#[expect(
	deprecated,
	reason = "Matrix 1.16 still permits receiving the legacy stripped variant for backwards \
	          compatibility."
)]
mod tests {
	use ruma::{
		ID_MAX_BYTES, api::federation::membership::RawStrippedState, event_id,
		events::StateEventType, room_id, serde::Raw, user_id,
	};
	use serde_json::{Value as JsonValue, json, value::RawValue as RawJsonValue};

	use super::{
		StrippedCreateVerdict::{Missing, NotPdu, WrongRoom},
		dedup_stripped_state, enforce_stripped_create, entry_json, into_client_stripped,
		is_legacy, occupies_cell, state_cell, without_member,
	};
	use crate::test_utils::{pdu_json, with_state_key};

	#[test]
	fn a_missing_create_rejects_in_v12_rooms_without_enforcement() {
		assert!(enforce_stripped_create(Missing, true, false));
		assert!(enforce_stripped_create(WrongRoom, true, false));
		assert!(!enforce_stripped_create(NotPdu, true, false));
		assert!(!enforce_stripped_create(Missing, false, false));
		assert!(enforce_stripped_create(Missing, false, true));
	}

	#[test]
	fn a_cells_first_pdu_wins_over_an_earlier_legacy_entry() {
		let deduped = dedup_stripped_state(vec![
			legacy(&create("@forged:example.org")),
			pdu(&create("@genuine:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@genuine:example.org"]);
	}

	#[test]
	fn a_cell_holding_no_pdu_keeps_its_first_legacy_entry() {
		let deduped = dedup_stripped_state(vec![
			legacy(&create("@first:example.org")),
			legacy(&create("@second:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@first:example.org"]);
	}

	#[test]
	fn distinct_cells_all_survive_in_order() {
		let deduped = dedup_stripped_state(vec![
			pdu(&create("@creator:example.org")),
			pdu(&member("@alice:example.org", "@alice:example.org")),
			pdu(&member("@bob:example.org", "@alice:example.org")),
		]);

		assert_eq!(deduped.len(), 3);
		assert_eq!(state_cell(&deduped[0]).expect("a cell").0, StateEventType::RoomCreate);
	}

	#[test]
	fn an_entry_without_a_readable_cell_drops() {
		let deduped = dedup_stripped_state(vec![
			pdu(&json!({"sender": "@alice:example.org", "content": {}})),
			pdu(&create("@creator:example.org")),
		]);

		assert_eq!(senders(&deduped), ["@creator:example.org"]);
	}

	#[test]
	fn the_invitees_membership_cell_never_survives() {
		let state = vec![
			pdu(&member("@invitee:example.org", "@forged:example.org")),
			pdu(&member("@other:example.org", "@alice:example.org")),
			pdu(&create("@creator:example.org")),
		];

		let kept: Vec<_> = without_member(state, user_id!("@invitee:example.org")).collect();

		assert_eq!(senders(&kept), ["@alice:example.org", "@creator:example.org"]);
	}

	#[test]
	fn an_all_legacy_array_survives_with_every_cell_intact() {
		let name = json!({
			"type": "m.room.name",
			"state_key": "",
			"sender": "@creator:example.org",
			"content": {"name": "a room"},
		});

		let deduped = dedup_stripped_state(vec![
			legacy(&create("@creator:example.org")),
			legacy(&member("@alice:example.org", "@alice:example.org")),
			legacy(&name),
		]);

		assert_eq!(deduped.len(), 3);
		assert!(deduped.iter().all(is_legacy));
		assert_eq!(senders(&deduped), [
			"@creator:example.org",
			"@alice:example.org",
			"@creator:example.org"
		]);
	}

	#[test]
	fn a_cell_spelled_with_escapes_still_reads() {
		// "m.room.member" with an escaped 'm', which a borrowing deserializer
		// cannot read out of the source buffer.
		let escaped = raw_pdu(
			r#"{"type":"m.room.\u006dember","state_key":"@invitee:example.org",
			   "sender":"@forged:example.org","content":{"membership":"invite"}}"#,
		);

		let invitee = user_id!("@invitee:example.org");

		assert!(occupies_cell(&escaped, &StateEventType::RoomMember, invitee.as_str()));

		assert!(
			without_member(vec![escaped], invitee)
				.next()
				.is_none()
		);
	}

	#[test]
	fn legacy_entries_require_valid_client_fields() {
		let valid = create("@alice:example.org");
		for (field, invalid) in [
			("sender", json!(42)),
			("sender", json!(true)),
			("sender", json!(["@alice:example.org"])),
			("sender", json!({"user": "@alice:example.org"})),
			("sender", json!("not-a-user-id")),
			("content", json!("not an object")),
			("content", json!([])),
			("content", json!(42)),
			("content", JsonValue::Null),
			("type", json!(42)),
			("type", json!("")),
			("state_key", JsonValue::Null),
		] {
			let mut entry = valid.clone();
			entry[field] = invalid;
			assert_eq!(client_json(legacy(&entry)), None, "{entry}");
		}

		for field in ["type", "state_key", "sender", "content"] {
			let mut entry = valid.clone();
			entry
				.as_object_mut()
				.expect("an object")
				.remove(field);
			assert_eq!(client_json(legacy(&entry)), None, "missing {field}");
		}

		let positional = json!([{}, "@alice:example.org", "", "m.room.create"]);
		assert_eq!(client_json(legacy(&positional)), None, "not an event object");
	}

	#[test]
	fn legacy_entries_keep_only_the_four_client_fields() {
		let expected = json!({
			"content": {"arbitrary": [1]}, "sender": "@Alice:example.org",
			"state_key": "", "type": "org.example.custom",
		});
		let mut entry = expected.clone();
		entry["unsigned"] = json!({"age": 1});
		entry["extra"] = json!(true);

		assert_eq!(client_json(legacy(&entry)), Some(expected));
	}

	#[test]
	fn legacy_entries_preserve_aliased_type_strings() {
		let entry = json!({
			"content": {"disable": true}, "sender": "@alice:example.org",
			"state_key": "", "type": "m.room.preview_urls",
		});

		assert_eq!(client_json(legacy(&entry)), Some(entry));
	}

	#[test]
	fn stripped_creates_use_event_sender_rules() {
		let overlong = format!("@{}:example.org", "é".repeat(ID_MAX_BYTES / 2));
		let mut full = with_state_key(
			pdu_json(
				event_id!("$create"),
				room_id!("!room:example.org"),
				user_id!("@alice:example.org"),
				"m.room.create",
				&json!({}),
			),
			"",
		);

		for (sender, accepted) in [
			("@josé:example.org", true),
			("@space user:example.org", true),
			("", false),
			(overlong.as_str(), false),
		] {
			let stripped = create(sender);
			full["sender"] = json!(sender);
			for entry in [legacy(&stripped), pdu(&full)] {
				assert_eq!(
					client_json(entry).as_ref(),
					accepted.then_some(&stripped),
					"{sender:?}"
				);
			}
		}
	}

	#[test]
	fn stripped_members_keep_only_string_or_null_profile_fields() {
		let valid = json!({
			"membership": "join", "displayname": "Alice", "avatar_url": "mxc://example.org/a",
			"is_direct": true, "org.example.custom": [1],
		});

		for field in ["displayname", "avatar_url"] {
			let mut expected = valid.clone();
			expected
				.as_object_mut()
				.expect("an object")
				.remove(field);

			for invalid in [json!(42), json!(true), json!([1]), json!({"name": "Alice"})] {
				let mut content = valid.clone();
				content[field] = invalid;
				assert_member_content(&content, &expected);
			}
		}

		assert_member_content(&valid, &valid);
		let mut nulls = valid;
		nulls["displayname"] = JsonValue::Null;
		nulls["avatar_url"] = JsonValue::Null;
		assert_member_content(&nulls, &nulls);
	}

	fn assert_member_content(content: &JsonValue, expected: &JsonValue) {
		let sender = user_id!("@alice:example.org");
		let mut stripped = member(sender.as_str(), sender.as_str());
		stripped["content"] = content.clone();
		let full = with_state_key(
			pdu_json(
				event_id!("$member"),
				room_id!("!room:example.org"),
				sender,
				"m.room.member",
				content,
			),
			sender.as_str(),
		);
		let entries = [legacy(&stripped), pdu(&full)];
		stripped["content"] = expected.clone();

		for entry in entries {
			assert_eq!(client_json(entry).as_ref(), Some(&stripped), "{content}");
		}
	}

	fn client_json(entry: RawStrippedState) -> Option<JsonValue> {
		into_client_stripped(room_id!("!room:example.org"), entry)
			.map(|raw| raw.deserialize_as().expect("a JSON event"))
	}

	fn legacy(event: &JsonValue) -> RawStrippedState {
		RawStrippedState::Stripped(
			Raw::new(event)
				.expect("valid json")
				.cast_unchecked(),
		)
	}

	fn raw_pdu(json: &str) -> RawStrippedState {
		RawStrippedState::Pdu(RawJsonValue::from_string(json.to_owned()).expect("valid json"))
	}

	fn pdu(event: &JsonValue) -> RawStrippedState {
		RawStrippedState::Pdu(
			Raw::<JsonValue>::new(event)
				.expect("valid json")
				.into_json(),
		)
	}

	fn create(sender: &str) -> JsonValue {
		json!({"type": "m.room.create", "state_key": "", "sender": sender, "content": {}})
	}

	fn member(user_id: &str, sender: &str) -> JsonValue {
		json!({
			"type": "m.room.member",
			"state_key": user_id,
			"sender": sender,
			"content": {"membership": "invite"},
		})
	}

	fn senders(state: &[RawStrippedState]) -> Vec<String> {
		state
			.iter()
			.map(|entry| {
				let value: JsonValue =
					serde_json::from_str(entry_json(entry)).expect("valid json");

				value["sender"]
					.as_str()
					.expect("a sender")
					.to_owned()
			})
			.collect()
	}
}
