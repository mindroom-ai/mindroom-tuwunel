use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, ensure};
use ruma::OwnedRoomId;
use serde::Serialize;
use serde_json::Value;
use tuwunel_service::Services;
use vodozemac::megolm::{ExportedSessionKey, InboundGroupSession, MegolmMessage, SessionConfig};
use zeroize::Zeroizing;

use crate::{
	crypto::{EncryptedAttachment, MEGOLM, decrypt_media_bytes, decrypt_room_key_export},
	media::{is_encrypted_file_object, is_sidecar, read_local},
	preflight::{OUTLIERS, TIMELINE, load_row, read_histories, validate_delayed_events},
	scrub::verify_scrub,
	transform::{ENCRYPTED, plaintext, redacted, verify_bundles},
};

#[derive(Default, Serialize)]
pub struct VerifyReport {
	pub rooms: usize,
	pub encrypted_events: usize,
	pub decrypted_events: usize,
	pub verified_attachments: usize,
}

pub async fn verify_rooms(
	services: &Services,
	rooms: &[OwnedRoomId],
	decrypt_export: Option<(&Path, &str)>,
) -> Result<VerifyReport> {
	let histories = read_histories(services, rooms).await?;
	validate_delayed_events(services, &histories).await?;
	verify_scrub(services, histories.values()).await?;
	let mut sessions = BTreeMap::new();
	if let Some((path, passphrase)) = decrypt_export {
		for entry in decrypt_room_key_export(&fs::read_to_string(path)?, passphrase)? {
			ensure!(entry.algorithm == MEGOLM, "unsupported exported algorithm");
			let key = ExportedSessionKey::from_base64(&entry.session_key)?;
			let inbound = InboundGroupSession::import(&key, SessionConfig::version_1());
			ensure!(inbound.session_id() == entry.session_id, "export session ID mismatch");
			ensure!(
				sessions
					.insert((entry.room_id, entry.sender_key, entry.session_id), inbound)
					.is_none(),
				"duplicate exported session"
			);
		}
	}
	let mut report = VerifyReport {
		rooms: histories.len(),
		..VerifyReport::default()
	};
	for (room, history) in histories {
		let keys = history
			.timeline_keys
			.into_iter()
			.map(|key| (TIMELINE, key))
			.chain(
				history
					.outlier_keys
					.into_iter()
					.map(|key| (OUTLIERS, key)),
			);
		for (column, key) in keys {
			let row = load_row(services, column, &key).await?;
			let id = &row.pdu.event_id;
			ensure!(!plaintext(&row.value), "retained plaintext event {id} in {column}");
			verify_bundles(&row.value).with_context(|| format!("event {id}"))?;
			if column != TIMELINE || row.value["type"] != ENCRYPTED || redacted(&row.value) {
				continue;
			}
			report.encrypted_events += 1;
			if decrypt_export.is_none() {
				continue;
			}
			let content = &row.value["content"];
			ensure!(content["algorithm"] == MEGOLM, "wrong Megolm algorithm at {id}");
			let field = |name: &str| {
				content[name]
					.as_str()
					.with_context(|| format!("missing encrypted {name} at {id}"))
			};
			let key =
				(room.clone(), field("sender_key")?.to_owned(), field("session_id")?.to_owned());
			let session = sessions
				.get_mut(&key)
				.with_context(|| format!("export does not cover event {id}"))?;
			let message = MegolmMessage::from_base64(field("ciphertext")?)?;
			let bytes = Zeroizing::new(session.decrypt(&message)?.plaintext);
			let inner: Value = serde_json::from_slice(&bytes)
				.map_err(|_| anyhow::anyhow!("invalid decrypted JSON at {id}"))?;
			ensure!(
				inner["room_id"] == room.as_str()
					&& inner["type"]
						.as_str()
						.is_some_and(|kind| !kind.is_empty())
					&& inner["content"].is_object(),
				"invalid decrypted event at {id}"
			);
			report.verified_attachments += verify_media(services, &inner["content"], 0)
				.await
				.with_context(|| format!("event {id}"))?;
			report.decrypted_events += 1;
		}
	}
	Ok(report)
}

async fn verify_media(services: &Services, value: &Value, depth: usize) -> Result<usize> {
	ensure!(depth <= 64, "encrypted media nesting limit exceeded");
	let mut count = 0;
	match value {
		// Some writers mirror the descriptor in info. Validate the actual
		// attachment at file/thumbnail_file; the duplicate is opaque metadata.
		| Value::Object(_) if is_encrypted_file_object(value) => {},
		| Value::Object(fields) =>
			for (name, child) in fields {
				if matches!(name.as_str(), "file" | "thumbnail_file")
					&& (child.get("url").is_some() || child.get("v").is_some())
				{
					let attachment: EncryptedAttachment = serde_json::from_value(child.clone())
						.map_err(|_| {
						anyhow::anyhow!("invalid encrypted attachment metadata")
					})?;
					let ciphertext = read_local(services, &attachment.url).await?;
					let decrypted =
						Zeroizing::new(decrypt_media_bytes(&ciphertext, &attachment)?);
					count += 1;
					if name == "file" && is_sidecar(value) {
						let sidecar: Value = serde_json::from_slice(&decrypted)
							.map_err(|_| anyhow::anyhow!("invalid decrypted sidecar JSON"))?;
						ensure!(sidecar.is_object(), "decrypted sidecar is not a content object");
						count += Box::pin(verify_media(services, &sidecar, depth + 1)).await?;
					}
				} else if child.is_object() || child.is_array() {
					count += Box::pin(verify_media(services, child, depth + 1)).await?;
				}
			},
		| Value::Array(children) =>
			for child in children {
				count += Box::pin(verify_media(services, child, depth + 1)).await?;
			},
		| _ => {},
	}
	Ok(count)
}
