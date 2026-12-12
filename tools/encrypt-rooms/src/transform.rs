use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use ruma::{CanonicalJsonObject, OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId};
use serde::Serialize;
use serde_json::{Value, json};
use tuwunel_core::utils::result::NotFound;
use tuwunel_service::Services;
use zeroize::Zeroizing;

use crate::{
	crypto::{MEGOLM, MigrationIdentity, MigrationSession},
	media::{LONG_TEXT, MediaMigrationState, is_sidecar, rewrite_content_media},
	preflight::{History, TIMELINE, event_id},
};

pub(crate) const ENCRYPTED: &str = "m.room.encrypted";
const RELATION: &str = "m.relates_to";
const BUNDLES: &str = "/unsigned/m.relations";
const THREAD: &str = "m.thread";
const REPLACE: &str = "m.replace";
const MESSAGE: &str = "m.room.message";
const NEW_CONTENT: &str = "m.new_content";
const TITLES: [&str; 2] = ["io.mindroom.title", "io.mindroom.latest_reply"];
const MAX_PDU_BYTES: usize = 65_535;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Inventory {
	pub encrypted_events: usize,
	pub skipped_events: usize,
	pub already_encrypted: usize,
	pub redacted: usize,
	pub edits: usize,
	pub orphan_edits: usize,
	pub oversized_edits_compacted: usize,
	pub oversized_sidecars_created: usize,
	pub stickers_converted: usize,
	pub thread_roots_rewritten: usize,
	pub plaintext_thread_copies: usize,
	pub long_text_sidecars: usize,
	pub outliers_scrubbed: usize,
}

pub struct CohortSession {
	pub session: MigrationSession,
	pub recipients: Vec<OwnedUserId>,
}

pub struct RoomMigrationResult {
	pub room_id: OwnedRoomId,
	pub events: Inventory,
	pub sessions: Vec<CohortSession>,
	pub media: MediaMigrationState,
	pub(crate) removed_contents: Vec<Value>,
	pub(crate) identities: BTreeMap<OwnedUserId, MigrationIdentity>,
	pub(crate) writes: Vec<Rewrite>,
}

pub(crate) struct Rewrite {
	pub column: &'static str,
	pub key: Vec<u8>,
	pub bytes: Vec<u8>,
}

pub(crate) fn redacted(value: &Value) -> bool {
	value["content"]
		.as_object()
		.is_some_and(serde_json::Map::is_empty)
		|| value["unsigned"]
			.get("redacted_because")
			.is_some()
}

pub(crate) fn plaintext(value: &Value) -> bool {
	value["state_key"].is_null()
		&& !redacted(value)
		&& !matches!(value["type"].as_str(), Some(ENCRYPTED | "m.reaction" | "m.room.redaction"))
}

fn wrap_content(content: &Value, session: &MigrationSession, ciphertext: String) -> Value {
	let mut outer = json!({"algorithm": MEGOLM, "ciphertext": ciphertext, "session_id": session.session_id,
		"sender_key": session.sender_key, "device_id": session.device_id});
	if let Some(relation) = content.get(RELATION) {
		outer[RELATION] = relation.clone();
	}
	for field in ["io.mindroom.stream_status", "com.mindroom.config_confirmation_reaction"] {
		if content[field].is_string() {
			outer[field] = content[field].clone();
		}
	}
	for field in [
		"io.mindroom.silent_scheduled",
		"io.mindroom.suppress_push",
		"com.mindroom.visible_router_voice_echo",
	] {
		if content[field] == true {
			outer[field] = Value::Bool(true);
		}
	}
	outer
}

fn client_event(value: &Value) -> Value {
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

fn rewrite_bundles(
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

fn mindroom_key(key: &str) -> bool {
	key.starts_with("io.mindroom.") || key.starts_with("com.mindroom.")
}

fn payload_type(kind: &str) -> Option<&str> {
	match kind {
		| "m.sticker" => Some(MESSAGE),
		| MESSAGE | "org.matrix.msc4075.rtc.notification" => Some(kind),
		| kind if mindroom_key(kind) => Some(kind),
		| _ => None,
	}
}

fn canonical_bytes(value: Value) -> Result<Vec<u8>> {
	let id = event_id(&value["event_id"])?.to_owned();
	let canonical: CanonicalJsonObject =
		serde_json::from_value(value).map_err(|_| anyhow::anyhow!("noncanonical PDU {id}"))?;
	Ok(serde_json::to_vec(&canonical)?)
}

fn encode(value: Value) -> Result<Vec<u8>> {
	let id = event_id(&value["event_id"])?.to_owned();
	let bytes = canonical_bytes(value)?;
	ensure!(bytes.len() <= MAX_PDU_BYTES, "PDU {id} exceeds 65,535 bytes after encryption");
	Ok(bytes)
}

fn plaintext_bytes(room: &RoomId, kind: &str, content: &Value) -> Result<Zeroizing<Vec<u8>>> {
	#[derive(Serialize)]
	struct Payload<'a> {
		room_id: &'a RoomId,
		#[serde(rename = "type")]
		kind: &'a str,
		content: &'a Value,
	}
	Ok(Zeroizing::new(serde_json::to_vec(&Payload { room_id: room, kind, content })?))
}

fn encrypted_pdu(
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

fn encrypted_pdu_fits(
	pdu: &Value,
	content: &Value,
	session: &MigrationSession,
	plaintext_len: usize,
) -> Result<bool> {
	// Base64 needs no JSON escaping. Size the envelope with an empty ciphertext
	// and add the exact encoded length without advancing the ratchet.
	let envelope = encrypted_pdu(pdu.clone(), content, session, String::new());
	let len = canonical_bytes(envelope)?.len()
		+ megolm_base64_len(plaintext_len, session.outbound.message_index());
	Ok(len <= MAX_PDU_BYTES)
}

fn preview_text(body: &str, budget: usize, suffix: &str) -> String {
	if body.len() <= budget {
		body.to_owned()
	} else {
		format!("{}{suffix}", &body[..body.floor_char_boundary(budget)])
	}
}

fn edit_fallback(body: &str) -> String { format!("* {}", preview_text(body, 200, "…")) }

fn compact_edit(content: &mut Value) {
	let body = content[NEW_CONTENT]["body"]
		.as_str()
		.unwrap_or_else(|| {
			let fallback = content["body"].as_str().unwrap_or_default();
			fallback.strip_prefix("* ").unwrap_or(fallback)
		});
	let fallback = edit_fallback(body);
	let fields = content
		.as_object_mut()
		.expect("validated edit content");
	fields.remove("format");
	fields.remove("formatted_body");
	fields.insert("body".into(), Value::String(fallback));
}

fn message_part(content: &mut Value, nested: bool) -> &mut Value {
	if nested { &mut content[NEW_CONTENT] } else { content }
}

fn preview_metadata(key: &str) -> bool {
	matches!(key, RELATION | "m.mentions")
		|| (mindroom_key(key)
			&& !matches!(
				key,
				LONG_TEXT
					| "io.mindroom.tool_trace"
					| "io.mindroom.reasoning"
					| "io.mindroom.inline_media"
					| "io.mindroom.call_transcript"
					| "io.mindroom.todo_poke"
					| "io.mindroom.stream_visible_body"
			))
}

fn sidecar_preview(
	content: &Value,
	edit: bool,
	file: Value,
	original_size: usize,
	fits: impl Fn(&Value) -> Result<bool>,
) -> Result<Value> {
	fn msgtype(value: &Value) -> &str { value["msgtype"].as_str().unwrap_or("m.text") }

	let original = if edit { &content[NEW_CONTENT] } else { content };
	let mut preview = json!({
		"msgtype": msgtype(original),
		"file": file,
		(LONG_TEXT): {"version": 2, "encoding": "matrix_event_content_json",
			"original_event_size": original_size, "is_complete_content": true},
	});
	if edit {
		preview = json!({"msgtype": msgtype(content), (RELATION): content[RELATION], (NEW_CONTENT): preview});
	}
	let mut budget = 4000;
	loop {
		let body = preview_text(
			original["body"].as_str().unwrap_or_default(),
			budget,
			"\n\n[Message continues in attached file]",
		);
		if edit {
			preview["body"] = json!(edit_fallback(&body));
		}
		let part = message_part(&mut preview, edit);
		part[LONG_TEXT]["preview_size"] = json!(body.chars().count());
		part["body"] = Value::String(body);
		if fits(&preview)? {
			break;
		}
		ensure!(budget > 0, "PDU exceeds 65,535 bytes even with a minimal sidecar preview");
		budget /= 2;
	}

	// The sidecar retains the full message. Copy small metadata into the
	// preview only when it fits, including the duplicate in the outer envelope.
	for (source, nested) in [(content, false), (original, true)]
		.into_iter()
		.take(1 + usize::from(edit))
	{
		let fields = source
			.as_object()
			.expect("validated message content");
		for (key, value) in fields {
			if !preview_metadata(key)
				|| (edit && !nested && key == RELATION)
				|| key.len() + serde_json::to_vec(value)?.len() > 1024
			{
				continue;
			}
			message_part(&mut preview, nested)[key] = value.clone();
			if !fits(&preview)? {
				message_part(&mut preview, nested)
					.as_object_mut()
					.expect("preview object")
					.remove(key);
			}
		}
	}
	Ok(preview)
}

pub(crate) async fn transform_room(
	services: &Services,
	room: &RoomId,
	history: &History,
	joined: &[OwnedUserId],
	dry_run: bool,
	device_ids: &mut BTreeSet<OwnedDeviceId>,
) -> Result<RoomMigrationResult> {
	let mut result = RoomMigrationResult {
		room_id: room.to_owned(),
		events: Inventory::default(),
		sessions: Vec::new(),
		identities: BTreeMap::new(),
		media: MediaMigrationState::default(),
		writes: Vec::new(),
		removed_contents: Vec::new(),
	};
	let mut cohorts = BTreeMap::new();
	let mut timeline = BTreeMap::<&ruma::EventId, &crate::preflight::Row>::new();
	let mut dependencies = BTreeSet::new();
	let mut auth = BTreeSet::new();
	for row in &history.rows {
		let pdu = &row.pdu;
		if row.column == TIMELINE {
			ensure!(
				timeline
					.insert(pdu.event_id.as_ref(), row)
					.is_none(),
				"duplicate timeline event {}",
				pdu.event_id
			);
		}
		auth.extend(pdu.auth_events.iter());
		dependencies.extend(pdu.prev_events.iter().map(|id| &**id));
		dependencies.extend(pdu.redacts.as_deref());
		dependencies.extend(event_id(&row.value["content"]["redacts"]).ok());
		dependencies.extend(event_id(&row.value["content"][RELATION]["event_id"]).ok());
	}
	let mut encrypted = BTreeMap::new();
	for (id, row) in &timeline {
		if row.value["type"] == ENCRYPTED {
			encrypted.insert((*id).to_owned(), client_event(&row.value));
		}
	}
	let mut changed = BTreeMap::new();
	// Walk in timeline order so each ratchet begins with the oldest event in its cohort.
	for row in history
		.rows
		.iter()
		.filter(|row| row.column == TIMELINE)
	{
		let pdu = &row.pdu;
		if !plaintext(&row.value) {
			result.events.skipped_events += 1;
			result.events.redacted += usize::from(redacted(&row.value));
			result.events.already_encrypted += usize::from(row.value["type"] == ENCRYPTED);
			continue;
		}
		ensure!(
			!auth.contains(&pdu.event_id),
			"timeline event {} is an authorization dependency",
			pdu.event_id
		);
		let mut value = row.value.clone();
		let original_kind = row.value["type"]
			.as_str()
			.context("missing PDU type")?;
		let kind = payload_type(original_kind).with_context(|| {
			format!("unsupported plaintext timeline type at {}", pdu.event_id)
		})?;
		if original_kind == "m.sticker" {
			result.events.stickers_converted += 1;
			value["content"]["msgtype"] = json!("m.image");
		}
		let edit = value["content"][RELATION]["rel_type"] == REPLACE;
		if edit {
			let target = event_id(&value["content"][RELATION]["event_id"])?;
			let target_row = timeline.get(target);
			if let Some(target) = target_row {
				ensure!(
					target.pdu.event_id != pdu.event_id
						&& target.pdu.sender == pdu.sender
						&& target.pdu.state_key.is_none()
						&& (target.value["type"] == ENCRYPTED || target.pdu.kind == pdu.kind),
					"edit target doesn't match its sender or type at {}",
					pdu.event_id
				);
			}
			let edited = &value["content"][NEW_CONTENT];
			ensure!(
				edited.is_object()
					&& (original_kind != MESSAGE
						|| (edited["body"].is_string() && edited["msgtype"].is_string())),
				"invalid m.new_content on edit {}",
				pdu.event_id
			);
			if target_row.is_some() {
				result.events.edits += 1;
			} else {
				result.events.orphan_edits += 1;
			}
		}
		// Tuwunel falls back to *current* state if an event has no snapshot.
		// That is unsuitable for a shareable key to historical content.
		services
			.state
			.pdu_shortstatehash(&pdu.event_id)
			.await
			.with_context(|| format!("missing history snapshot for {}", pdu.event_id))?;
		let mut recipients = Vec::new();
		for member in joined {
			if services
				.state_accessor
				.try_user_can_see_event(member, pdu)
				.await?
			{
				recipients.push(member.clone());
			}
		}
		ensure!(!recipients.is_empty(), "no joined member may decrypt {}", pdu.event_id);
		if !result.identities.contains_key(&pdu.sender) {
			let device_id: OwnedDeviceId =
				format!("MIGRATE_{:08x}", rand::random::<u32>()).into();
			ensure!(
				device_ids.insert(device_id.clone())
					&& !services
						.users
						.try_device_exists(&pdu.sender, &device_id)
						.await?
					&& !services.db["keyid_key"]
						.try_contains(&(&pdu.sender, &device_id))
						.await?,
				"migration device ID collision"
			);
			result
				.identities
				.insert(pdu.sender.clone(), MigrationIdentity::new(device_id));
		}
		let index = *cohorts
			.entry((pdu.sender.clone(), recipients.clone()))
			.or_insert_with(|| {
				let index = result.sessions.len();
				let identity = &result.identities[&pdu.sender];
				let session = MigrationSession::new(room, &pdu.sender, identity);
				result
					.sessions
					.push(CohortSession { session, recipients });
				index
			});
		let mut content = value["content"].take();
		result.events.long_text_sidecars +=
			usize::from(is_sidecar(&content)) + usize::from(is_sidecar(&content[NEW_CONTENT]));
		rewrite_content_media(services, &mut content, &pdu.sender, dry_run, &mut result.media)
			.await?;
		let session = &mut result.sessions[index].session;
		let mut plaintext = plaintext_bytes(room, kind, &content)?;
		if !encrypted_pdu_fits(&value, &content, session, plaintext.len())? {
			ensure!(
				kind == MESSAGE && content.is_object(),
				"PDU {} exceeds 65,535 bytes after encryption",
				pdu.event_id
			);
			let fits = |content: &Value| {
				encrypted_pdu_fits(
					&value,
					content,
					session,
					plaintext_bytes(room, kind, content)?.len(),
				)
			};
			if edit {
				compact_edit(&mut content);
			}
			if edit && fits(&content)? {
				result.events.oversized_edits_compacted += 1;
			} else {
				let original = if edit { &content[NEW_CONTENT] } else { &content };
				let bytes = Zeroizing::new(serde_json::to_vec(original)?);
				let attachment = result
					.media
					.encrypt_generated_bytes(services, &bytes, &pdu.sender, dry_run)
					.await?;
				content = sidecar_preview(
					&content,
					edit,
					serde_json::to_value(attachment)?,
					bytes.len(),
					fits,
				)
				.with_context(|| format!("sizing sidecar preview at {}", pdu.event_id))?;
				result.events.oversized_sidecars_created += 1;
			}
			plaintext = plaintext_bytes(room, kind, &content)?;
		}
		let ciphertext = session.outbound.encrypt(&*plaintext).to_base64();
		let value = encrypted_pdu(value, &content, session, ciphertext);
		encrypted.insert(pdu.event_id.clone(), client_event(&value));
		changed.insert(pdu.event_id.clone(), value);
		result.events.encrypted_events += 1;
	}
	for row in &history.rows {
		let id = &row.pdu.event_id;
		let mut value = row.value.clone();
		let mut dirty = false;
		if row.column == TIMELINE {
			if let Some(new) = changed.remove(id) {
				value = new;
				dirty = true;
			}
		} else if plaintext(&value) {
			ensure!(!auth.contains(id), "non-state outlier {id} is an authorization dependency");
			let replacement = if let Some(original) = timeline.get::<ruma::EventId>(id) {
				ensure!(
					original.pdu.sender == row.pdu.sender && original.pdu.state_key.is_none(),
					"ambiguous outlier/timeline pair {id}"
				);
				encrypted.get(id)
			} else {
				ensure!(
					!dependencies.contains::<ruma::EventId>(id)
						&& services.db["eventid_pduid"]
							.get(id)
							.await
							.present()?
							.is_none(),
					"ambiguous dependency on non-timeline outlier {id}"
				);
				None
			};
			if let Some(replacement) = replacement {
				value["type"] = json!(ENCRYPTED);
				value["content"] = replacement["content"].clone();
			} else {
				result
					.removed_contents
					.push(std::mem::replace(&mut value["content"], json!({})));
			}
			dirty = true;
			result.events.outliers_scrubbed += 1;
		}
		dirty |= rewrite_bundles(&mut value, &encrypted, &mut result.events);
		if dirty {
			result.writes.push(Rewrite {
				column: row.column,
				key: row.key.clone(),
				bytes: encode(value)?,
			});
		}
	}
	Ok(result)
}

#[cfg(test)]
mod tests {
	use ruma::{device_id, room_id, user_id};

	use super::*;

	fn session() -> MigrationSession {
		MigrationSession::new(
			room_id!("!room:example.com"),
			user_id!("@alice:example.com"),
			&MigrationIdentity::new(device_id!("MIGRATE_12345678").into()),
		)
	}

	#[test]
	fn classification() {
		for kind in [ENCRYPTED, "m.reaction", "m.room.redaction"] {
			assert!(!plaintext(&json!({"type":kind,"content":{"key":"value"}})));
		}
		for kind in [
			MESSAGE,
			"m.sticker",
			"io.mindroom.example",
			"com.mindroom.thread.tag",
			"org.matrix.msc4075.rtc.notification",
		] {
			assert_eq!(
				payload_type(kind),
				Some(if kind == "m.sticker" { MESSAGE } else { kind })
			);
			assert!(plaintext(&json!({"type":kind,"content":{"key":"value"}})));
			assert!(!plaintext(&json!({"type":kind,"content":{}})));
			assert!(!plaintext(&json!({"type":kind,"state_key":"","content":{"key":"value"}})));
		}
		assert_eq!(payload_type("m.room.topic"), None);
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

	#[test]
	fn compacts_only_the_outer_edit_fallback() -> Result<()> {
		let mut session = session();
		let pdu = json!({"event_id":"$edit"});
		let edited = json!({"msgtype":"m.text", "body":"界".repeat(4333),
			"format":"org.matrix.custom.html", "formatted_body":"x".repeat(13_000)});
		let relation = json!({"rel_type":REPLACE, "event_id":"$original"});
		let mut content = json!({"msgtype":"m.text", "body":edited["body"],
			"format":edited["format"], "formatted_body":edited["formatted_body"],
			(RELATION):relation, (NEW_CONTENT):edited});
		let plaintext = plaintext_bytes(&session.room_id, MESSAGE, &content)?;
		assert!(!encrypted_pdu_fits(&pdu, &content, &session, plaintext.len())?);
		compact_edit(&mut content);
		assert_eq!(content[NEW_CONTENT], edited);
		assert_eq!(content[RELATION], relation);
		assert!(content.get("format").is_none());
		assert!(content.get("formatted_body").is_none());
		assert_eq!(content["body"], format!("* {}…", "界".repeat(66)));
		let plaintext = plaintext_bytes(&session.room_id, MESSAGE, &content)?;
		assert!(encrypted_pdu_fits(&pdu, &content, &session, plaintext.len())?);
		let message = session.outbound.encrypt(&*plaintext);
		assert_eq!(message.message_index(), 0);
		encode(encrypted_pdu(pdu, &content, &session, message.to_base64()))?;
		Ok(())
	}

	#[test]
	fn sidecar_previews_shrink_to_fit_as_messages_and_edits() -> Result<()> {
		let session = session();
		let pdu = json!({"event_id":"$event", "unsigned":{"example":"x".repeat(62_000)}});
		let fits = |content: &Value| {
			let len = plaintext_bytes(&session.room_id, MESSAGE, content)?.len();
			encrypted_pdu_fits(&pdu, content, &session, len)
		};
		let original = json!({"msgtype":"m.notice", "body":"界".repeat(17_334),
			"io.mindroom.suppress_push":true, "io.mindroom.reasoning":"example", "com.mindroom.large":"x".repeat(2000)});
		let file = json!({"url":"mxc://example.com/generated"});
		let size = serde_json::to_vec(&original)?.len();
		let relation = json!({"rel_type":REPLACE, "event_id":"$original"});
		for edit in [false, true] {
			let content = if edit {
				json!({"msgtype":"m.notice", "body":"* edit", (RELATION):relation, (NEW_CONTENT):original})
			} else {
				original.clone()
			};
			assert!(!fits(&content)?);
			let preview = sidecar_preview(&content, edit, file.clone(), size, fits)?;
			assert!(fits(&preview)?);
			let part = if edit { &preview[NEW_CONTENT] } else { &preview };
			assert!(is_sidecar(part));
			assert_eq!(part["file"], file);
			assert_eq!(part["msgtype"], "m.notice");
			assert_eq!(part["io.mindroom.suppress_push"], true);
			assert!(part.get("io.mindroom.reasoning").is_none());
			assert!(part.get("com.mindroom.large").is_none());
			let body = part["body"].as_str().unwrap();
			assert!(body.len() < 4000);
			assert_eq!(part[LONG_TEXT]["preview_size"], body.chars().count());
			assert_eq!(part[LONG_TEXT]["original_event_size"], size);
			if edit {
				assert_eq!(preview[RELATION], relation);
				assert!(
					preview["body"]
						.as_str()
						.unwrap()
						.starts_with("* 界")
				);
			}
		}
		assert_eq!(session.outbound.message_index(), 0);
		Ok(())
	}
}
