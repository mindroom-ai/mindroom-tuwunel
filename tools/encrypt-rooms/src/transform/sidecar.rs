use anyhow::{Context, Result, ensure};
use ruma::{EventId, OwnedMxcUri};
use serde_json::{Value, json};
use tuwunel_service::Services;
use zeroize::Zeroizing;

use super::{
	NEW_CONTENT, RELATION, mindroom_key,
	pdu::{VISIBLE_FLAGS, VISIBLE_STRINGS},
};
use crate::{
	crypto::{EncryptedAttachment, decrypt_media_bytes},
	media::{LONG_TEXT, MediaMigrationState, is_sidecar, parse_sidecar, read_local},
};

const CONTINUATION: &str = "\n\n[Message continues in attached file]";

fn preview_text(body: &str, budget: usize, suffix: &str) -> String {
	if body.len() <= budget {
		body.to_owned()
	} else {
		format!("{}{suffix}", &body[..body.floor_char_boundary(budget)])
	}
}

fn edit_fallback(body: &str) -> String { format!("* {}", preview_text(body, 200, "…")) }

pub(super) fn compact_edit(content: &mut Value) {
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
					| "io.mindroom.visible_body"
			))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MetadataTier {
	Required,
	Priority,
	Other,
}

fn metadata_tier(key: &str, attachment_fields: bool) -> Option<MetadataTier> {
	if matches!(
		key,
		RELATION
			| "m.mentions"
			| "io.mindroom.route_revision"
			| "io.mindroom.thread_model"
			| "com.mindroom.acting_requester"
			| "com.mindroom.turn_restrictions"
			| "io.mindroom.agent_authored"
			| "io.mindroom.member_notification"
	) || VISIBLE_STRINGS.contains(&key)
		|| VISIBLE_FLAGS.contains(&key)
	{
		Some(MetadataTier::Required)
	} else if key == "io.mindroom.ai_run"
		|| (attachment_fields && matches!(key, "filename" | "info"))
	{
		Some(MetadataTier::Priority)
	} else {
		preview_metadata(key).then_some(MetadataTier::Other)
	}
}

pub(super) struct SidecarRef {
	file: Value,
	metadata: Value,
	existing_attachment: Option<EncryptedAttachment>,
}

fn msgtype(content: &Value) -> Option<&str> { content["msgtype"].as_str() }

fn is_text(content: &Value) -> bool {
	matches!(msgtype(content), Some("m.text" | "m.notice" | "m.emote"))
}

pub(super) fn require_text_message(content: &Value, edit: bool, id: &EventId) -> Result<()> {
	ensure!(
		is_text(content) && (!edit || is_text(&content[NEW_CONTENT])),
		"oversized PDU {id} has an unsupported msgtype: long-text externalization requires \
		 m.text, m.notice, or m.emote"
	);
	Ok(())
}

impl SidecarRef {
	pub(super) fn existing(content: &Value, edit: bool) -> Result<Option<Self>> {
		let (carrier, other) = if edit {
			(&content[NEW_CONTENT], content)
		} else {
			(content, &content[NEW_CONTENT])
		};
		// Both clients can look in either place, but their precedence differs.
		// Only shrink the writer's canonical shape, with one unambiguous pointer.
		ensure!(other.get(LONG_TEXT).is_none(), "long-text marker is in the wrong content layer");
		let Some(metadata) = carrier.get(LONG_TEXT) else { return Ok(None) };
		ensure!(is_sidecar(carrier), "unsupported long-text sidecar version or encoding");
		// Existing writer previews may be m.file; that exception does not
		// permit turning an ordinary attachment into a newly generated sidecar.
		let supported_carrier =
			|value: &Value| is_text(value) || msgtype(value) == Some("m.file");
		ensure!(
			supported_carrier(carrier) && supported_carrier(content),
			"unsupported msgtype for long-text preview"
		);
		ensure!(
			carrier.get("url").is_none(),
			"long-text sidecar was not rewritten to encrypted media"
		);
		let file = &carrier["file"];
		let attachment: EncryptedAttachment =
			serde_json::from_value(file.clone()).map_err(|_| {
				anyhow::anyhow!("long-text sidecar has no valid encrypted file descriptor")
			})?;
		ensure!(
			attachment.v == "v2"
				&& attachment.key.kty == "oct"
				&& attachment.key.alg == "A256CTR"
				&& attachment.hashes.contains_key("sha256")
				&& OwnedMxcUri::from(attachment.url.as_str())
					.parts()
					.is_ok(),
			"invalid encrypted long-text sidecar descriptor"
		);
		Ok(Some(Self {
			file: file.clone(),
			metadata: metadata.clone(),
			existing_attachment: Some(attachment),
		}))
	}

	pub(super) async fn validate_payload(
		&self,
		services: &Services,
		media: &MediaMigrationState,
	) -> Result<()> {
		let Some(attachment) = &self.existing_attachment else { return Ok(()) };
		// A replacement from a plaintext MXC was already parsed during media
		// planning. Its new MXC does not exist on disk yet, even during apply.
		if !media.new_mxcs().contains(&attachment.url) {
			let ciphertext = read_local(services, &attachment.url).await?;
			let plaintext = Zeroizing::new(decrypt_media_bytes(&ciphertext, attachment)?);
			drop(ciphertext);
			parse_sidecar(&plaintext, &attachment.url)?;
		}
		Ok(())
	}

	pub(super) fn generated(
		attachment: EncryptedAttachment,
		original_size: usize,
	) -> Result<Self> {
		Ok(Self {
			file: serde_json::to_value(attachment)?,
			metadata: json!({"version": 2, "encoding": "matrix_event_content_json",
				"original_event_size": original_size, "is_complete_content": true}),
			existing_attachment: None,
		})
	}
}

fn set_preview_body(preview: &mut Value, body: &str, budget: usize, edit: bool) {
	let prefix = body.strip_suffix(CONTINUATION).unwrap_or(body);
	let end = prefix.floor_char_boundary(budget);
	let suffix = if budget > 0 && end < body.len() {
		CONTINUATION
	} else {
		""
	};
	let body = format!("{}{suffix}", &prefix[..end]);
	if edit {
		preview["body"] = json!(edit_fallback(&body));
	}
	let part = message_part(preview, edit);
	part[LONG_TEXT]["preview_size"] = json!(body.chars().count());
	part["body"] = Value::String(body);
}

pub(super) fn sidecar_preview(
	content: &Value,
	edit: bool,
	sidecar: SidecarRef,
	fits: impl Fn(&Value) -> Result<bool>,
) -> Result<Value> {
	let original = if edit { &content[NEW_CONTENT] } else { content };
	let reused = sidecar.existing_attachment.is_some();
	let mut preview = json!({"msgtype": msgtype(original), "file": sidecar.file, (LONG_TEXT): sidecar.metadata});
	if edit {
		preview = json!({"msgtype": msgtype(content), (NEW_CONTENT): preview});
		// Keep an existing m.file edit's independent attachment fallback,
		// but never copy the long-text marker to the wrapper.
		if reused
			&& msgtype(content) == Some("m.file")
			&& let Some(file) = content.get("file")
		{
			preview["file"] = file.clone();
		}
	}
	let body = original["body"]
		.as_str()
		.context("missing long-text preview body")?;
	set_preview_body(&mut preview, body, 0, edit);
	ensure!(fits(&preview)?, "PDU exceeds 65,535 bytes even with a minimal sidecar preview");

	// Routing, provenance and push rules can depend on the wire preview. Fit
	// them before optional metadata or body text, keeping each source layer.
	for tier in [MetadataTier::Required, MetadataTier::Priority, MetadataTier::Other] {
		for (source, nested) in [(content, false), (original, true)]
			.into_iter()
			.take(1 + usize::from(edit))
		{
			let attachment_fields =
				reused && (nested || !edit || msgtype(source) == Some("m.file"));
			for (key, value) in source
				.as_object()
				.expect("validated message content")
			{
				if metadata_tier(key, attachment_fields) != Some(tier) {
					continue;
				}
				message_part(&mut preview, nested)[key] = value.clone();
				if !fits(&preview)? {
					ensure!(
						tier != MetadataTier::Required,
						"required preview metadata {key} does not fit on {}",
						if nested { NEW_CONTENT } else { "outer content" }
					);
					message_part(&mut preview, nested)
						.as_object_mut()
						.expect("preview object")
						.remove(key);
				}
			}
		}
	}
	let mut budget = 4000;
	loop {
		set_preview_body(&mut preview, body, budget, edit);
		if fits(&preview)? {
			return Ok(preview);
		}
		ensure!(budget > 0, "PDU exceeds 65,535 bytes even with a minimal sidecar preview");
		budget /= 2;
	}
}

#[cfg(test)]
mod tests {
	use ruma::{device_id, room_id, user_id};

	use super::{
		super::{
			MESSAGE, REPLACE,
			pdu::{encode, encrypted_pdu, encrypted_pdu_fits, plaintext_bytes},
		},
		*,
	};
	use crate::crypto::{MigrationIdentity, MigrationSession};

	fn session() -> MigrationSession {
		MigrationSession::new(
			room_id!("!room:example.com"),
			user_id!("@alice:example.com"),
			&MigrationIdentity::new(device_id!("MIGRATE_12345678").into()),
		)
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
	fn unsupported_long_text_markers_cannot_be_wrapped_again() {
		for marker in [
			json!({"version":1}),
			json!({"version":2,"encoding":"matrix_event_content_json"}),
		] {
			let legacy = json!({"msgtype":"m.text", "body":"preview", "url":"mxc://example.com/legacy", (LONG_TEXT):marker});
			assert!(SidecarRef::existing(&legacy, false).is_err());
		}
		let misplaced = json!({"msgtype":"m.text", "body":"* preview", (NEW_CONTENT):{},
			(LONG_TEXT):{"version":2,"encoding":"matrix_event_content_json"}});
		assert!(SidecarRef::existing(&misplaced, true).is_err());
	}

	#[test]
	fn authoritative_metadata_stays_on_its_layer_and_cannot_be_dropped() -> Result<()> {
		let metadata = json!({
			"m.mentions":{"user_ids": (0..80).map(|i| format!("@member{i}:example.com")).collect::<Vec<_>>()},
			"io.mindroom.ai_run":{"example":"x".repeat(1400)},
			"io.mindroom.route_revision":4, "io.mindroom.thread_model":"example-model",
			"com.mindroom.acting_requester":"@alice:example.com", "com.mindroom.turn_restrictions":{"example":true},
			"io.mindroom.agent_authored":true, "io.mindroom.member_notification":{"example":true},
		});
		let generated = || {
			SidecarRef::generated(
				crate::crypto::encrypt_media_bytes(b"example", "mxc://example.com/generated").1,
				54_000,
			)
		};
		for edit in [false, true] {
			let mut source = json!({"msgtype":"m.text", "body":"x".repeat(54_000),
				"io.mindroom.visible_body":"sidecar only"});
			source
				.as_object_mut()
				.unwrap()
				.extend(metadata.as_object().unwrap().clone());
			let mut content = if edit {
				json!({"msgtype":"m.text", "body":"* edit", (RELATION):{"rel_type":REPLACE,"event_id":"$original"}, (NEW_CONTENT):source})
			} else {
				source
			};
			let fits = |preview: &Value| Ok(serde_json::to_vec(preview)?.len() <= 4500);
			let preview = sidecar_preview(&content, edit, generated()?, fits)?;
			let part = if edit { &preview[NEW_CONTENT] } else { &preview };
			for (key, value) in metadata.as_object().unwrap() {
				assert_eq!(&part[key], value);
				if edit {
					assert!(preview.get(key).is_none());
				}
			}
			assert!(part.get("io.mindroom.visible_body").is_none());
			message_part(&mut content, edit)["com.mindroom.turn_restrictions"] =
				json!("x".repeat(5000));
			let err = sidecar_preview(&content, edit, generated()?, fits).unwrap_err();
			assert!(
				err.to_string()
					.contains("required preview metadata com.mindroom.turn_restrictions")
			);
		}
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
			"io.mindroom.suppress_push":true, "io.mindroom.reasoning":"example", "com.mindroom.large":"x".repeat(6000)});
		let size = serde_json::to_vec(&original)?.len();
		let relation = json!({"rel_type":REPLACE, "event_id":"$original"});
		for edit in [false, true] {
			let content = if edit {
				json!({"msgtype":"m.notice", "body":"* edit", (RELATION):relation, (NEW_CONTENT):original})
			} else {
				original.clone()
			};
			assert!(!fits(&content)?);
			let sidecar = SidecarRef::generated(
				crate::crypto::encrypt_media_bytes(b"example", "mxc://example.com/generated").1,
				size,
			)?;
			let file = sidecar.file.clone();
			let preview = sidecar_preview(&content, edit, sidecar, fits)?;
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
