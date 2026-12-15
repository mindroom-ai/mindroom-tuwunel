use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use ruma::{CanonicalJsonObject, CanonicalJsonValue, OwnedEventId, RoomId};
use serde::Serialize;
use serde_json::{Value, json};
use tuwunel_matrix::pdu::{MAX_PDU_BYTES, MAX_SERVED_PDU_BYTES};
use zeroize::Zeroizing;

use super::{ENCRYPTED, Inventory, RELATION, REPLACE};
use crate::{
	crypto::{MEGOLM, MigrationSession},
	preflight::event_id,
};

const RELATIONS: &str = "m.relations";
const BUNDLES: &str = "/unsigned/m.relations";
const THREAD: &str = "m.thread";
const TITLES: [&str; 2] = ["io.mindroom.title", "io.mindroom.latest_reply"];
pub(super) const VISIBLE_STRINGS: [&str; 2] =
	["io.mindroom.stream_status", "com.mindroom.config_confirmation_reaction"];
pub(super) const VISIBLE_FLAGS: [&str; 3] = [
	"io.mindroom.silent_scheduled",
	"io.mindroom.suppress_push",
	"com.mindroom.visible_router_voice_echo",
];

fn wrap_content(content: &Value, session: &MigrationSession, ciphertext: String) -> Value {
	let mut outer = json!({"algorithm": MEGOLM, "ciphertext": ciphertext, "session_id": session.session_id,
		"sender_key": session.sender_key, "device_id": session.device_id});
	if let Some(relation) = content.get(RELATION) {
		outer[RELATION] = relation.clone();
	}
	for field in VISIBLE_STRINGS {
		if content[field].is_string() {
			outer[field] = content[field].clone();
		}
	}
	for field in VISIBLE_FLAGS {
		if content[field] == true {
			outer[field] = Value::Bool(true);
		}
	}
	outer
}

pub(super) fn client_event(value: &Value) -> Value {
	json!({"event_id": value["event_id"], "type": value["type"], "sender": value["sender"],
		"origin_server_ts": value["origin_server_ts"], "content": value["content"]})
}

fn update_copy(
	bundle: &mut serde_json::Map<String, Value>,
	field: &str,
	encrypted: &BTreeMap<OwnedEventId, Value>,
) -> bool {
	let Some(copy) = bundle.get(field) else {
		return false;
	};
	let replacement = event_id(&copy["event_id"])
		.ok()
		.and_then(|id| encrypted.get(id));
	if let Some(replacement) = replacement {
		if copy == replacement {
			return false;
		}
		bundle.insert(field.into(), replacement.clone());
	} else if copy["type"] != ENCRYPTED {
		bundle.remove(field);
	} else {
		return false;
	}
	true
}

pub(super) fn has_bundles(value: &Value) -> bool {
	value
		.pointer(BUNDLES)
		.is_some_and(Value::is_object)
}

pub(super) fn bundled_event_ids(value: &Value) -> impl Iterator<Item = &ruma::EventId> {
	let bundles = &value["unsigned"][RELATIONS];
	[&bundles[THREAD]["latest_event"], &bundles[REPLACE]]
		.into_iter()
		.filter_map(|copy| event_id(&copy["event_id"]).ok())
}

pub(super) fn rewrite_bundles(
	value: &mut Value,
	encrypted: &BTreeMap<OwnedEventId, Value>,
	inventory: &mut Inventory,
) -> bool {
	let Some(bundles) = value
		.pointer_mut(BUNDLES)
		.and_then(Value::as_object_mut)
	else {
		return false;
	};
	let mut thread_changed = false;
	if let Some(thread) = bundles
		.get_mut(THREAD)
		.and_then(Value::as_object_mut)
	{
		inventory.plaintext_thread_copies += usize::from(
			thread
				.get("latest_event")
				.is_some_and(|copy| copy["type"] != ENCRYPTED),
		);
		thread_changed = update_copy(thread, "latest_event", encrypted);
		for field in TITLES {
			thread_changed |= thread.remove(field).is_some();
		}
		inventory.thread_roots_rewritten += usize::from(thread_changed);
	}
	thread_changed | update_copy(bundles, REPLACE, encrypted)
}

pub(crate) fn verify_bundles(value: &Value) -> Result<()> {
	let thread = &value["unsigned"]["m.relations"][THREAD];
	ensure!(
		TITLES
			.iter()
			.all(|field| thread.get(*field).is_none()),
		"retained plaintext thread metadata"
	);
	for copy in [thread.get("latest_event"), value["unsigned"]["m.relations"].get(REPLACE)]
		.into_iter()
		.flatten()
	{
		ensure!(copy["type"] == ENCRYPTED, "retained plaintext relation bundle");
	}
	Ok(())
}

fn canonical_pdu(value: Value) -> Result<CanonicalJsonObject> {
	let id = event_id(&value["event_id"])?.to_owned();
	serde_json::from_value(value).map_err(|_| anyhow::anyhow!("noncanonical PDU {id}"))
}

fn unsigned_fields(pdu: &mut CanonicalJsonObject) -> Option<&mut CanonicalJsonObject> {
	match pdu.get_mut("unsigned")? {
		| CanonicalJsonValue::Object(fields) => Some(fields),
		| _ => None,
	}
}

pub(super) fn encode(value: Value) -> Result<Vec<u8>> {
	let id = event_id(&value["event_id"])?.to_owned();
	let mut pdu = canonical_pdu(value)?;
	// Tuwunel's admission size check runs before threads add unsigned
	// aggregates. stage_replace_pdu stores the resulting JSON without that
	// limit. Keep the actual latest event (not a stub) as Tuwunel expects.
	let relations = unsigned_fields(&mut pdu).and_then(|fields| fields.remove(RELATIONS));
	let bytes = serde_json::to_vec(&pdu)?;
	ensure!(bytes.len() <= MAX_PDU_BYTES, "PDU {id} exceeds 65,535 bytes after encryption");
	if let Some(relations) = relations {
		unsigned_fields(&mut pdu)
			.expect("unsigned object")
			.insert(RELATIONS.into(), relations);
		let bundled = serde_json::to_vec(&pdu)?;
		ensure!(
			bundled.len() <= MAX_SERVED_PDU_BYTES,
			"bundled PDU {id} exceeds {MAX_SERVED_PDU_BYTES} bytes"
		);
		return Ok(bundled);
	}
	Ok(bytes)
}

pub(super) fn plaintext_bytes(
	room: &RoomId,
	kind: &str,
	content: &Value,
) -> Result<Zeroizing<Vec<u8>>> {
	#[derive(Serialize)]
	struct Payload<'a> {
		room_id: &'a RoomId,
		#[serde(rename = "type")]
		kind: &'a str,
		content: &'a Value,
	}
	Ok(Zeroizing::new(serde_json::to_vec(&Payload { room_id: room, kind, content })?))
}

pub(super) fn encrypted_pdu(
	mut pdu: Value,
	content: &Value,
	session: &MigrationSession,
	ciphertext: String,
) -> Value {
	pdu["type"] = json!(ENCRYPTED);
	pdu["content"] = wrap_content(content, session, ciphertext);
	pdu
}

fn megolm_base64_len(plaintext_len: usize, index: u32) -> usize {
	fn varint_len(n: usize) -> usize { (n.checked_ilog2().unwrap_or(0) as usize + 1).div_ceil(7) }

	// Megolm v1: PKCS#7-padded AES-CBC, version, two tagged varints, MAC, signature.
	let padded = (plaintext_len / 16 + 1) * 16;
	let bytes = 1 + 1 + varint_len(index as usize) + 1 + varint_len(padded) + padded + 8 + 64;
	(bytes * 4).div_ceil(3)
}

pub(super) fn encrypted_pdu_fits(
	pdu: &Value,
	content: &Value,
	session: &MigrationSession,
	plaintext_len: usize,
) -> Result<bool> {
	// Base64 needs no JSON escaping. Size the envelope with an empty ciphertext
	// and add the exact encoded length without advancing the ratchet.
	let envelope = encrypted_pdu(pdu.clone(), content, session, String::new());
	let mut envelope = canonical_pdu(envelope)?;
	if let Some(unsigned) = unsigned_fields(&mut envelope) {
		unsigned.remove(RELATIONS);
	}
	let len = serde_json::to_vec(&envelope)?.len()
		+ megolm_base64_len(plaintext_len, session.outbound.message_index());
	Ok(len <= MAX_PDU_BYTES)
}

#[cfg(test)]
mod tests {
	use ruma::{device_id, room_id, user_id};

	use super::*;
	use crate::crypto::MigrationIdentity;

	fn session() -> MigrationSession {
		MigrationSession::new(
			room_id!("!room:example.com"),
			user_id!("@alice:example.com"),
			&MigrationIdentity::new(device_id!("MIGRATE_12345678").into()),
		)
	}

	#[test]
	fn envelope_only_copies_allowed_fields() {
		let session = session();
		let content = json!({
			"m.relates_to": {"event_id": "$event"},
			"m.new_content": {"body": "private"},
			"io.mindroom.stream_status": "complete",
			"com.mindroom.config_confirmation_reaction": "$reaction",
			"io.mindroom.silent_scheduled": true,
			"io.mindroom.suppress_push": true,
			"com.mindroom.visible_router_voice_echo": true,
			"io.mindroom.silent_schedule": true,
			"io.mindroom.visible_router_echo": true,
			"io.mindroom.config_confirmation_reaction_id": "$reaction",
		});
		let outer = wrap_content(&content, &session, "ciphertext".into());
		assert_eq!(outer[RELATION], content[RELATION]);
		assert_eq!(outer["device_id"], "MIGRATE_12345678");
		for (field, invalid_values) in [
			("io.mindroom.stream_status", [json!(true), json!(42)]),
			("com.mindroom.config_confirmation_reaction", [json!(true), json!(42)]),
			("io.mindroom.silent_scheduled", [json!(false), json!("true")]),
			("io.mindroom.suppress_push", [json!(false), json!("true")]),
			("com.mindroom.visible_router_voice_echo", [json!(false), json!("true")]),
		] {
			assert_eq!(outer[field], content[field], "{field}");
			for invalid in invalid_values {
				let invalid_content = json!({field: invalid});
				let outer = wrap_content(&invalid_content, &session, "ciphertext".into());
				assert!(outer.get(field).is_none(), "{field} leaked an invalid value");
			}
		}
		for field in [
			"m.new_content",
			"io.mindroom.silent_schedule",
			"io.mindroom.visible_router_echo",
			"io.mindroom.config_confirmation_reaction_id",
		] {
			assert!(outer.get(field).is_none(), "{field} is not allowlisted");
		}
		assert!(
			encode(json!({"event_id":"$event","content":{"ciphertext":"x".repeat(65_535)}}))
				.is_err()
		);
	}

	#[test]
	fn megolm_size_includes_padding_and_varints() {
		let mut session = session();
		for index in 0..130 {
			let len = [0, 15, 16, 111, 112, 16_367, 16_368][index % 7];
			let encrypted = session.outbound.encrypt(vec![b'x'; len]);
			assert_eq!(encrypted.message_index() as usize, index);
			assert_eq!(
				megolm_base64_len(len, encrypted.message_index()),
				encrypted.to_base64().len()
			);
		}
	}
}
