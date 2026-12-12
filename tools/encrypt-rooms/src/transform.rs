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
	media::{MediaMigrationState, rewrite_content_media},
	preflight::{History, TIMELINE, event_id},
};

pub(crate) const ENCRYPTED: &str = "m.room.encrypted";
const RELATION: &str = "m.relates_to";
const BUNDLES: &str = "/unsigned/m.relations";
const THREAD: &str = "m.thread";
const REPLACE: &str = "m.replace";
const TITLES: [&str; 2] = ["io.mindroom.title", "io.mindroom.latest_reply"];
const MAX_PDU_BYTES: usize = 65_535;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Inventory {
	pub encrypted_events: usize,
	pub skipped_events: usize,
	pub already_encrypted: usize,
	pub redacted: usize,
	pub edits: usize,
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

fn encode(value: Value) -> Result<Vec<u8>> {
	let id = event_id(&value["event_id"])?.to_owned();
	let canonical: CanonicalJsonObject =
		serde_json::from_value(value).map_err(|_| anyhow::anyhow!("noncanonical PDU {id}"))?;
	let bytes = serde_json::to_vec(&canonical)?;
	ensure!(bytes.len() <= MAX_PDU_BYTES, "PDU {id} exceeds 65,535 bytes after encryption");
	Ok(bytes)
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
		let kind = match row.value["type"]
			.as_str()
			.context("missing PDU type")?
		{
			| "m.sticker" => {
				result.events.stickers_converted += 1;
				value["content"]["msgtype"] = json!("m.image");
				"m.room.message"
			},
			| kind if kind == "m.room.message" || kind.starts_with("io.mindroom.") => kind,
			| _ => anyhow::bail!("unsupported plaintext timeline type at {}", pdu.event_id),
		};
		if value["content"][RELATION]["rel_type"] == REPLACE {
			let target = event_id(&value["content"][RELATION]["event_id"])?;
			let target = timeline
				.get(target)
				.context("edit target missing from this room's timeline")?;
			ensure!(
				target.pdu.event_id != pdu.event_id
					&& target.pdu.sender == pdu.sender
					&& target.pdu.state_key.is_none()
					&& (target.value["type"] == ENCRYPTED || target.pdu.kind == pdu.kind),
				"edit target doesn't match its sender or type at {}",
				pdu.event_id
			);
			let edited = &value["content"]["m.new_content"];
			ensure!(
				edited.is_object()
					&& (row.value["type"] != "m.room.message"
						|| (edited["body"].is_string() && edited["msgtype"].is_string())),
				"invalid m.new_content on edit {}",
				pdu.event_id
			);
			result.events.edits += 1;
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
		let content = &mut value["content"];
		result.events.long_text_sidecars += usize::from(crate::media::is_sidecar(content))
			+ usize::from(crate::media::is_sidecar(&content["m.new_content"]));
		rewrite_content_media(services, content, &pdu.sender, dry_run, &mut result.media).await?;
		let plaintext = Zeroizing::new(serde_json::to_vec(
			&json!({"room_id": room, "type": kind, "content": content}),
		)?);
		let session = &mut result.sessions[index].session;
		let ciphertext = session.outbound.encrypt(&*plaintext).to_base64();
		value["type"] = json!(ENCRYPTED);
		value["content"] = wrap_content(&row.value["content"], session, ciphertext);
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

	#[test]
	fn classification() {
		for kind in [ENCRYPTED, "m.reaction", "m.room.redaction"] {
			assert!(!plaintext(&json!({"type":kind,"content":{"key":"value"}})));
		}
		for kind in ["m.room.message", "m.sticker", "io.mindroom.example"] {
			assert!(plaintext(&json!({"type":kind,"content":{"key":"value"}})));
			assert!(!plaintext(&json!({"type":kind,"content":{}})));
			assert!(!plaintext(&json!({"type":kind,"state_key":"","content":{"key":"value"}})));
		}
	}

	#[test]
	fn envelope_only_copies_allowed_fields() {
		let identity = MigrationIdentity::new(device_id!("MIGRATE_12345678").into());
		let session = MigrationSession::new(
			room_id!("!room:example.com"),
			user_id!("@alice:example.com"),
			&identity,
		);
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
}
