mod common;

use anyhow::Result;
use common::{
	Fixture, PASSPHRASE, alice, decrypt_event, decrypt_file, exports, other, room,
	verify_export_cli,
};
use ruma::OwnedMxcUri;
use serde_json::{Value, json};
use tuwunel_encrypt_rooms::{
	MigrationOptions,
	crypto::{EncryptedAttachment, MEGOLM, encrypt_media_bytes},
	delivery::export_path,
	migrate, run_preflight,
	verify::verify_rooms,
};
use tuwunel_matrix::pdu::MAX_PDU_BYTES;
use vodozemac::megolm::MegolmMessage;

async fn encrypted_media(f: &Fixture, id: &str, plaintext: &[u8]) -> Result<EncryptedAttachment> {
	let url = format!("mxc://example.com/{id}");
	let (ciphertext, file) = encrypt_media_bytes(plaintext, &url);
	let mxc = OwnedMxcUri::from(url);
	f.services
		.media
		.create(
			&mxc.parts()?,
			Some(alice()),
			None,
			Some("application/octet-stream"),
			&ciphertext,
		)
		.await?;
	Ok(file)
}

fn encrypted_preview(body: &str, file: &EncryptedAttachment) -> Value {
	json!({"msgtype":"m.file", "body":body, "file":file,
		"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}})
}

#[tokio::test]
async fn oversized_messages_migrate_losslessly_with_contiguous_ratchet() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let root = f.message(room(), "root").await?;
	let relation = json!({"rel_type":"m.replace", "event_id":root});
	let edited = json!({"body":"界".repeat(4333), "msgtype":"m.text",
		"format":"org.matrix.custom.html", "formatted_body":format!("<p>{}</p>", "x".repeat(13_000))});
	let compacted_edit = f
		.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({
				"body":format!("* {}", edited["body"].as_str().unwrap()), "msgtype":"m.text",
				"format":edited["format"], "formatted_body":edited["formatted_body"],
				"m.relates_to":relation, "m.new_content":edited,
			}),
		)
		.await?;
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let compact_preflight = run_preflight(&f.services, &rooms, &opts).await?;
	let events = compact_preflight.rooms[0].events;
	assert_eq!(events.oversized_edits_compacted, 1);
	assert_eq!(events.oversized_sidecars_created, 0);
	let mentions = json!({"user_ids": (0..80).map(|i| format!("@member{i}:example.com")).collect::<Vec<_>>()});
	let ai_run = json!({"example": "x".repeat(1400)});
	assert!(serde_json::to_vec(&mentions)?.len() > 1200);
	assert!(serde_json::to_vec(&ai_run)?.len() > 1200);
	let original = json!({"body":"🙂".repeat(13_500), "msgtype":"m.notice",
		"m.relates_to":{"rel_type":"m.thread", "event_id":root},
		"m.mentions":mentions, "io.mindroom.ai_run":ai_run, "io.mindroom.stream_status":"complete",
		"io.mindroom.route_revision":4, "io.mindroom.thread_model":"example-model",
		"io.mindroom.visible_body":"not on the preview", "io.mindroom.reasoning":{"text":"example reasoning"}, "com.mindroom.example":true});
	let message = f
		.append(room(), alice(), "m.room.message", None, original.clone())
		.await?;
	let large_edit = json!({"body":"界".repeat(17_334), "msgtype":"m.text",
		"m.mentions":mentions, "io.mindroom.ai_run":ai_run, "io.mindroom.tool_trace":["example trace"],
		"io.mindroom.agent_authored":true, "io.mindroom.member_notification":{"example":true},
		"io.mindroom.visible_body":"not on the preview"});
	let edit_envelope = json!({
		"body":"* edit fallback", "msgtype":"m.text", "m.relates_to":relation, "m.new_content":large_edit,
		"format":"org.matrix.custom.html", "formatted_body":"<em>Distinct outer fallback</em>",
		"io.mindroom.suppress_push":true, "com.mindroom.acting_requester":"@alice:example.com",
		"com.mindroom.turn_restrictions":{"example":true}, "com.mindroom.outer_example":{"example":"outer metadata"},
	});
	let sidecar_edit = f
		.append(room(), alice(), "m.room.message", None, edit_envelope.clone())
		.await?;
	let preflight = run_preflight(&f.services, &rooms, &opts).await?;
	let events = preflight.rooms[0].events;
	assert_eq!(events.oversized_sidecars_created, 2);
	assert_eq!(f.services.db["mediaid_file"].count().await, 0);
	assert!(!dir.exists());

	opts.apply = true;
	let report = migrate(&f.services, &rooms, &opts).await?;
	let room_report = &report.preflight.rooms[0];
	assert_eq!(room_report.replaced_media, 0, "sidecars are generated, not replacements");
	assert_eq!(room_report.events.oversized_edits_compacted, 1);
	assert_eq!(room_report.events.oversized_sidecars_created, 2);
	let verified = verify_export_cli(&f, &export_path(&dir, alice()))?;
	assert_eq!(verified["decrypted_events"], 4);
	assert_eq!(verified["verified_attachments"], 2);
	for (index, id) in [&root, &compacted_edit, &message, &sidecar_edit]
		.into_iter()
		.enumerate()
	{
		let encrypted = f.stored(id).await?;
		assert_eq!(encrypted["type"], "m.room.encrypted");
		assert!(serde_json::to_vec(&encrypted)?.len() <= MAX_PDU_BYTES);
		let ciphertext = encrypted["content"]["ciphertext"]
			.as_str()
			.unwrap();
		assert_eq!(MegolmMessage::from_base64(ciphertext)?.message_index() as usize, index);
	}
	let compacted = decrypt_event(&f, &compacted_edit, &dir).await?;
	let compacted = &compacted["content"];
	assert_eq!(compacted["m.new_content"], edited);
	assert_eq!(compacted["m.relates_to"], relation);
	assert_eq!(compacted["body"], format!("* {}…", "界".repeat(66)));
	assert!(compacted.get("format").is_none());
	assert!(compacted.get("formatted_body").is_none());

	let message = decrypt_event(&f, &message, &dir).await?;
	let message = &message["content"];
	for name in [
		"msgtype",
		"m.relates_to",
		"m.mentions",
		"io.mindroom.ai_run",
		"io.mindroom.stream_status",
		"io.mindroom.route_revision",
		"io.mindroom.thread_model",
		"com.mindroom.example",
	] {
		assert_eq!(message[name], original[name]);
	}
	assert!(message.get("io.mindroom.reasoning").is_none());
	let edit = decrypt_event(&f, &sidecar_edit, &dir).await?;
	let edit = &edit["content"];
	assert_eq!(edit["m.relates_to"], relation);
	assert_eq!(edit["io.mindroom.suppress_push"], true);
	for key in ["com.mindroom.acting_requester", "com.mindroom.turn_restrictions"] {
		assert_eq!(edit[key], edit_envelope[key]);
		assert!(edit["m.new_content"].get(key).is_none());
	}
	for key in [
		"m.mentions",
		"io.mindroom.ai_run",
		"io.mindroom.agent_authored",
		"io.mindroom.member_notification",
	] {
		assert_eq!(edit["m.new_content"][key], large_edit[key]);
		assert!(edit.get(key).is_none());
	}
	assert!(message.get("io.mindroom.visible_body").is_none());
	assert!(
		edit["m.new_content"]
			.get("io.mindroom.visible_body")
			.is_none()
	);
	assert!(
		edit["m.new_content"]
			.get("io.mindroom.tool_trace")
			.is_none()
	);
	assert!(edit.get("io.mindroom.long_text").is_none());
	assert!(edit.get("file").is_none());
	for (preview, original) in [(message, &original), (&edit["m.new_content"], &edit_envelope)] {
		let body = preview["body"].as_str().unwrap();
		assert!(body.ends_with("\n\n[Message continues in attached file]"));
		assert_eq!(
			preview["io.mindroom.long_text"],
			json!({
				"version":2,"encoding":"matrix_event_content_json",
				"original_event_size":serde_json::to_vec(original)?.len(),
				"preview_size":body.chars().count(), "is_complete_content":true,
			})
		);
		let bytes = decrypt_file(&f, preview["file"].clone()).await?;
		assert_eq!(&serde_json::from_slice::<Value>(&bytes)?, original);
	}
	Ok(())
}

#[tokio::test]
async fn oversized_native_sidecar_previews_reuse_the_rewritten_media() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let root = f.message(room(), "root").await?;
	let relation = json!({"rel_type":"m.replace", "event_id":root});
	let mut originals = Vec::new();
	for edit in [false, true] {
		let text = json!({"msgtype":"m.text", "body":"界".repeat(20_000)});
		let original = if edit {
			json!({"msgtype":"m.text", "body":"* edit", "m.relates_to":relation, "m.new_content":text})
		} else {
			text
		};
		let bytes = serde_json::to_vec(&original)?;
		let old = f
			.media(if edit { "edit_sidecar" } else { "message_sidecar" }, &bytes)
			.await?;
		let note = "\n\n[Message continues in attached file]";
		let body = format!("{}{note}", "界".repeat(17_000));
		let preview = json!({
			"msgtype":"m.file", "body":body, "url":old, "filename":"message-content.json",
			"info":{"mimetype":"application/json"},
			"io.mindroom.long_text":{"version":2, "encoding":"matrix_event_content_json",
				"original_event_size":bytes.len(), "preview_size":body.chars().count(), "is_complete_content":true},
		});
		let content = if edit {
			json!({"msgtype":"m.text", "body":"* edit", "m.relates_to":relation, "m.new_content":preview})
		} else {
			preview
		};
		let event = f
			.append(room(), alice(), "m.room.message", None, content)
			.await?;
		originals.push((event, original, old, edit));
	}
	let dir = f.dir.path().join("exports");
	let report = migrate(&f.services, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	let info = &report.preflight.rooms[0];
	assert_eq!(info.replaced_media, 2);
	assert_eq!(info.events.long_text_sidecars, 2);
	assert_eq!(info.events.oversized_sidecars_created, 0);
	assert_eq!(
		f.services.db["mediaid_file"].count().await,
		4,
		"two originals and two replacements"
	);
	let verified = verify_export_cli(&f, &export_path(&dir, alice()))?;
	assert_eq!(verified["decrypted_events"], 3);
	assert_eq!(verified["verified_attachments"], 2);
	for (event, original, old, edit) in originals {
		let decrypted = decrypt_event(&f, &event, &dir).await?;
		let mut preview = &decrypted["content"];
		if edit {
			assert!(preview.get("io.mindroom.long_text").is_none());
			assert_eq!(preview["m.relates_to"], relation);
			preview = &preview["m.new_content"];
		}
		assert_eq!(preview["msgtype"], "m.file");
		assert_eq!(preview["filename"], "message-content.json");
		assert!(preview.get("url").is_none());
		assert_ne!(preview["file"]["url"], old);
		let body = preview["body"].as_str().unwrap();
		assert_eq!(
			body.matches("[Message continues in attached file]")
				.count(),
			1
		);
		assert_eq!(preview["io.mindroom.long_text"]["preview_size"], body.chars().count());
		let bytes = decrypt_file(&f, preview["file"].clone()).await?;
		assert_eq!(serde_json::from_slice::<Value>(&bytes)?, original);
	}
	Ok(())
}

#[tokio::test]
async fn mirrored_encrypted_descriptors_survive_media_cleanup() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let root = f.message(room(), "root").await?;
	let mut sidecars = Vec::new();
	for (id, edit, oversized) in [
		("message_sidecar", false, false),
		("edit_sidecar", true, false),
		("large_edit_sidecar", true, true),
	] {
		let relation = json!({"rel_type":"m.replace", "event_id":root});
		let text = json!({"msgtype":"m.text", "body":"example full text"});
		let original = if edit {
			json!({"msgtype":"m.text", "body":"* example", "m.relates_to":relation, "m.new_content":text})
		} else {
			text
		};
		let plaintext = serde_json::to_vec(&original)?;
		let file = encrypted_media(&f, id, &plaintext).await?;
		let url = file.url.clone();
		// A second event references the same blob as plaintext media, so the
		// old URL becomes a deletion candidate independently of file/info.
		f.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.file", "url":url, "body":"example"}),
		)
		.await?;
		let descriptor = serde_json::to_value(file)?;
		let body = if oversized {
			"x".repeat(52_000)
		} else {
			"example preview".to_owned()
		};
		let preview = json!({"msgtype":"m.file", "body":body, "file":descriptor, "info":descriptor,
			"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json",
				"original_event_size":plaintext.len(), "preview_size":body.len(), "is_complete_content":true}});
		let content = if edit {
			json!({"msgtype":"m.text", "body":"* example", "m.relates_to":relation, "m.new_content":preview})
		} else {
			preview
		};
		let event = f
			.append(room(), alice(), "m.room.message", None, content)
			.await?;
		sidecars.push((event, url, descriptor, original, edit, oversized));
	}
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let report = migrate(&f.services, &rooms, &MigrationOptions {
		apply: true,
		compact: false,
		delete_unreferenced_media: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(
		report.preflight.rooms[0]
			.events
			.oversized_sidecars_created,
		0
	);
	assert_eq!(report.media.retained.len(), 3);
	assert!(report.media.eligible.is_empty());
	assert!(report.media.deleted.is_empty());
	let verified =
		verify_rooms(&f.services, &rooms, Some((&export_path(&dir, alice()), PASSPHRASE)))
			.await?;
	assert_eq!(verified.decrypted_events, 7);
	assert_eq!(verified.verified_attachments, 6);
	for (event, url, descriptor, original, edit, oversized) in sidecars {
		assert!(report.media.retained.contains(&url));
		let decrypted = decrypt_event(&f, &event, &dir).await?;
		let preview = if edit {
			&decrypted["content"]["m.new_content"]
		} else {
			&decrypted["content"]
		};
		assert_eq!(preview["file"], descriptor);
		assert_eq!(preview["info"], descriptor);
		if oversized {
			assert!(preview["body"].as_str().unwrap().len() < 5000);
		}
		let bytes = decrypt_file(&f, preview["file"].clone()).await?;
		assert_eq!(serde_json::from_slice::<Value>(&bytes)?, original);
	}
	Ok(())
}

#[tokio::test]
async fn retained_encrypted_sidecar_payloads_protect_media_from_cleanup() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let image = f.media("inline_image", b"inline image").await?;
	let shared = f.media("shared_image", b"shared image").await?;
	let unused = f.media("unused_image", b"unused image").await?;
	let descriptor = encrypted_media(&f, "attachment", b"ordinary attachment").await?;
	let body = "x".repeat(52_000);
	let payload = json!({"msgtype":"m.text", "body":body, "format":"org.matrix.custom.html",
		"formatted_body":format!("<p>{body}</p><img src=\"{image}\">"),
		"file":descriptor, "info":descriptor});
	let sidecar = encrypted_media(&f, "sidecar", &serde_json::to_vec(&payload)?).await?;
	let preview = encrypted_preview(&body, &sidecar);
	let event = f
		.append(room(), alice(), "m.room.message", None, preview)
		.await?;

	// The other room's compact preview only exposes the outer descriptor.
	let nested = json!({"msgtype":"m.image", "body":"shared", "url":shared});
	let nested = encrypted_media(&f, "nested_sidecar", &serde_json::to_vec(&nested)?).await?;
	let other_payload = json!({"msgtype":"m.text", "body":"other",
		"nested":[encrypted_preview("nested", &nested)]});
	let outer =
		encrypted_media(&f, "other_sidecar", &serde_json::to_vec(&other_payload)?).await?;
	let preview = encrypted_preview("other preview", &outer);
	let untouched = f
		.append(other(), alice(), "m.room.message", None, preview)
		.await?;

	// Make even the existing ciphertext blobs deletion candidates via
	// independent plaintext references in the room selected for migration.
	for url in [&image, &shared, &unused, &descriptor.url, &sidecar.url] {
		let content = json!({"msgtype":"m.image", "body":"image", "url":url});
		f.append(room(), alice(), "m.room.message", None, content)
			.await?;
	}
	let dir = f.dir.path().join("exports");
	let report = migrate(&f.services, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
		delete_unreferenced_media: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(report.media.deleted, std::slice::from_ref(&unused));
	for url in [&image, &shared, &descriptor.url, &sidecar.url] {
		assert!(report.media.retained.contains(url), "did not retain {url}");
	}
	for (url, bytes) in [(image, b"inline image".as_slice()), (shared, b"shared image")] {
		let mxc = OwnedMxcUri::from(url);
		assert_eq!(
			f.services
				.media
				.get_stored(&mxc.parts()?)
				.await?
				.content,
			bytes
		);
	}
	let mxc = OwnedMxcUri::from(unused);
	assert!(
		f.services
			.media
			.get_stored(&mxc.parts()?)
			.await
			.is_err()
	);
	assert_eq!(f.stored(&untouched).await?["type"], "m.room.message");

	let event = decrypt_event(&f, &event, &dir).await?;
	let preview = &event["content"];
	assert!(preview["body"].as_str().unwrap().len() < 5000);
	assert_eq!(preview["file"], serde_json::to_value(sidecar)?);
	let plaintext = decrypt_file(&f, preview["file"].clone()).await?;
	assert_eq!(serde_json::from_slice::<Value>(&plaintext)?, payload);
	assert_eq!(decrypt_file(&f, payload["file"].clone()).await?, b"ordinary attachment");
	Ok(())
}

#[tokio::test]
async fn preflight_refuses_to_drop_required_metadata_that_cannot_fit() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	f.append(
		room(),
		alice(),
		"m.room.message",
		None,
		json!({"msgtype":"m.text", "body":"example",
		"com.mindroom.turn_restrictions":{"example":"x".repeat(51_000)}}),
	)
	.await?;
	let dir = f.dir.path().join("exports");
	let opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let err = run_preflight(&f.services, &[room().to_owned()], &opts)
		.await
		.err()
		.expect("preflight must fail");
	assert!(
		format!("{err:#}").contains("required preview metadata com.mindroom.turn_restrictions")
	);
	assert!(!dir.exists());
	Ok(())
}

#[tokio::test]
async fn unreadable_encrypted_sidecar_blocks_preview_shrinking() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let event = f.message(room(), "example").await?;
	let mut row = f.stored(&event).await?;
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	for (name, payload, expected) in [
		("missing", r#"{"body":"example"}"#, "no stored local original"),
		("tampered", r#"{"body":"example"}"#, "attachment hash mismatch"),
		("not_object", "[]", "expected a long-text sidecar content object"),
	] {
		let url = format!("mxc://example.com/{name}");
		let (mut ciphertext, file) = encrypt_media_bytes(payload.as_bytes(), &url);
		if name != "missing" {
			if name == "tampered" {
				ciphertext[0] ^= 1;
			}
			f.media(name, &ciphertext).await?;
		}
		row["content"] = json!({"msgtype":"m.file", "body":"x".repeat(52_000), "file":file,
			"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}});
		f.patch(&event, &row).await?;
		opts.apply = false;
		let preflight = run_preflight(s, &rooms, &opts)
			.await
			.err()
			.expect("preflight must fail");
		opts.apply = true;
		let apply = migrate(s, &rooms, &opts)
			.await
			.err()
			.expect("apply must fail");
		for err in [preflight, apply] {
			assert!(format!("{err:#}").contains(expected), "{err:#}");
		}
		assert_eq!(f.stored(&event).await?, row);
		assert!(!dir.exists());
	}
	Ok(())
}

#[tokio::test]
async fn unreadable_short_encrypted_sidecar_blocks_only_cleanup() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let image = f.media("image", b"image").await?;
	let content = json!({"msgtype":"m.image", "body":"image", "url":image});
	let image_event = f
		.append(room(), alice(), "m.room.message", None, content)
		.await?;
	let (_, file) = encrypt_media_bytes(b"{}", "mxc://example.com/missing");
	let preview = encrypted_preview("short preview", &file);
	let event = f
		.append(room(), alice(), "m.room.message", None, preview.clone())
		.await?;
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	run_preflight(&f.services, &rooms, &opts).await?;
	opts.delete_unreferenced_media = true;
	for apply in [false, true] {
		opts.apply = apply;
		let err = migrate(&f.services, &rooms, &opts)
			.await
			.err()
			.expect("cleanup must fail closed");
		assert!(format!("{err:#}").contains("no stored local original"), "{err:#}");
		assert_eq!(f.stored(&image_event).await?["content"]["url"], image);
		assert_eq!(f.stored(&event).await?["content"], preview);
		assert!(!dir.exists());
	}
	opts.delete_unreferenced_media = false;
	migrate(&f.services, &rooms, &opts).await?;
	assert_eq!(decrypt_event(&f, &event, &dir).await?["content"], preview);
	Ok(())
}
