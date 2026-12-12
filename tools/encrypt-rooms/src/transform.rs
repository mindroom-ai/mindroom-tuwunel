use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use ruma::{OwnedDeviceId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId};
use serde::Serialize;
use serde_json::{Value, json};
use tuwunel_core::utils::result::NotFound;
use tuwunel_service::Services;
use zeroize::Zeroizing;

use crate::{
	crypto::{MigrationIdentity, MigrationSession},
	media::{MediaMigrationState, is_sidecar, rewrite_content_media},
	preflight::{History, TIMELINE, event_id},
};

mod pdu;
mod sidecar;

pub(crate) use pdu::verify_bundles;
use pdu::{
	client_event, encode, encrypted_pdu, encrypted_pdu_fits, plaintext_bytes, rewrite_bundles,
};
use sidecar::{SidecarRef, compact_edit, require_text_message, sidecar_preview};

pub(crate) const ENCRYPTED: &str = "m.room.encrypted";
const RELATION: &str = "m.relates_to";
const REPLACE: &str = "m.replace";
const MESSAGE: &str = "m.room.message";
const NEW_CONTENT: &str = "m.new_content";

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
			let existing = SidecarRef::existing(&content, edit)
				.with_context(|| format!("existing sidecar at {}", pdu.event_id))?;
			if existing.is_none() {
				require_text_message(&content, edit, &pdu.event_id)?;
			}
			let compacted = if edit {
				let mut candidate = content.clone();
				compact_edit(&mut candidate);
				fits(&candidate)?.then_some(candidate)
			} else {
				None
			};
			if let Some(compacted) = compacted {
				content = compacted;
				result.events.oversized_edits_compacted += 1;
			} else {
				let sidecar = if let Some(existing) = existing {
					existing
				} else {
					// Both first-party readers hydrate the entire edit event content,
					// then extract m.new_content. Keep the original fallback too.
					let bytes = Zeroizing::new(serde_json::to_vec(&content)?);
					let attachment = result
						.media
						.encrypt_generated_bytes(services, &bytes, &pdu.sender, dry_run)
						.await?;
					result.events.oversized_sidecars_created += 1;
					SidecarRef::generated(attachment, bytes.len())?
				};
				content = sidecar_preview(&content, edit, sidecar, fits)
					.with_context(|| format!("sizing sidecar preview at {}", pdu.event_id))?;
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
	use serde_json::json;

	use super::*;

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
}
