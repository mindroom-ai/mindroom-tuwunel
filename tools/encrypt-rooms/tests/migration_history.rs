mod common;

use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use anyhow::Result;
use common::{Fixture, PASSPHRASE, alice, exports, other, room};
use futures::StreamExt;
use ruma::{EventId, OwnedMxcUri};
use serde_json::{Value, json};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_encrypt_rooms::{
	MigrationOptions,
	crypto::{EncryptedAttachment, MEGOLM, decrypt_media_bytes, decrypt_room_key_export},
	delivery::{DeliveryOptions, export_path},
	migrate, run_preflight,
	verify::verify_rooms,
};
use tuwunel_matrix::{
	Pdu, PduCount, PduId, RawPduId,
	pdu::{MAX_PDU_BYTES, MAX_SERVED_PDU_BYTES},
};
use vodozemac::megolm::{ExportedSessionKey, InboundGroupSession, MegolmMessage, SessionConfig};

async fn decrypt_event(f: &Fixture, id: &EventId, dir: &Path) -> Result<Value> {
	let event = f.stored(id).await?;
	let keys =
		decrypt_room_key_export(&fs::read_to_string(export_path(dir, alice()))?, PASSPHRASE)?;
	let content = &event["content"];
	let key = keys
		.iter()
		.find(|k| content["session_id"] == k.session_id)
		.unwrap();
	let mut session = InboundGroupSession::import(
		&ExportedSessionKey::from_base64(&key.session_key)?,
		SessionConfig::version_1(),
	);
	let message = MegolmMessage::from_base64(content["ciphertext"].as_str().unwrap())?;
	Ok(serde_json::from_slice(&session.decrypt(&message)?.plaintext)?)
}

async fn decrypt_file(f: &Fixture, value: Value) -> Result<Vec<u8>> {
	let file: EncryptedAttachment = serde_json::from_value(value)?;
	let uri = OwnedMxcUri::from(file.url.as_str());
	let stored = f.services.media.get_stored(&uri.parts()?).await?;
	assert_eq!(stored.content_type.as_deref(), Some("application/octet-stream"));
	assert!(stored.content_disposition.is_none());
	decrypt_media_bytes(&stored.content, &file)
}

fn verify_export_cli(f: &Fixture, exported: &Path) -> Result<Value> {
	let pass = f.dir.path().join("passphrase.txt");
	fs::write(&pass, PASSPHRASE)?;
	let verify = f
		.cli("verify")?
		.arg("--decrypt-with-export")
		.arg(exported)
		.arg("--passphrase-file")
		.arg(&pass)
		.output()?;
	assert!(verify.status.success(), "{}", String::from_utf8_lossy(&verify.stderr));
	Ok(serde_json::from_slice(&verify.stdout)?)
}

#[tokio::test]
async fn full_room_migration_and_verify() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	let encryption = f.encryption(room(), MEGOLM).await?;
	let original_state = f.stored(&encryption).await?;
	let image = f.media("image", b"full image").await?;
	let thumbnail = f.media("thumb", b"small image").await?;
	let nested = f.media("nested", b"nested object").await?;
	let mxc = OwnedMxcUri::from(image.as_str());
	let dimensions: &[u32] = &[16, 16];
	let variant = serialize_key((&mxc.parts()?, dimensions, None::<&str>, Some("image/png")))?;
	let variant_path = s.media.get_media_path_sha256(&variant);
	fs::write(&variant_path, b"old variant")?;
	s.db["mediaid_file"].insert(variant.as_slice(), []);
	let nested_sidecar = f
		.media("nested_sidecar", &serde_json::to_vec(&json!({"url":nested}))?)
		.await?;
	let sidecar = f
		.media(
			"sidecar",
			&serde_json::to_vec(
				&json!({"msgtype":"m.notice", "body":"long text", "custom":{"url":nested_sidecar,
					"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}}}),
			)?,
		)
		.await?;
	f.append(
		other(),
		alice(),
		"m.room.message",
		None,
		json!({"msgtype":"m.image", "body":"shared", "url":thumbnail}),
	)
	.await?;
	let root = f.message(room(), "root body").await?;
	let reply = f
		.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.notice", "body":"private reply",
		"m.relates_to":{"rel_type":"m.thread", "event_id":root}, "io.mindroom.thread_summary":true}),
		)
		.await?;
	let edit = f.append(room(), alice(), "m.room.message", None, json!({"msgtype":"m.text", "body":"* edit",
		"m.relates_to":{"rel_type":"m.replace", "event_id":root}, "io.mindroom.stream_status":"complete",
		"io.mindroom.silent_scheduled":true, "com.mindroom.visible_router_voice_echo":true,
		"com.mindroom.config_confirmation_reaction":"$reaction",
		"m.new_content":{"msgtype":"m.notice", "body":"sidecar preview", "url":sidecar,
			"info":{"thumbnail_url":thumbnail}, "io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}}})).await?;
	let sticker = f
		.append(
			room(),
			alice(),
			"m.sticker",
			None,
			json!({"body":"image", "url":image, "info":{"thumbnail_url":thumbnail}}),
		)
		.await?;
	let reaction = f
		.append(
			room(),
			alice(),
			"m.reaction",
			None,
			json!({"m.relates_to":{"rel_type":"m.annotation", "event_id":root, "key":"example"}}),
		)
		.await?;
	let mut reaction_before = f.stored(&reaction).await?;
	let reply_before = f.stored(&reply).await?;
	let mut root_before = f.stored(&root).await?;
	let thread = json!({"m.relations":{"m.thread":{"latest_event":reply_before, "count":1,
		"io.mindroom.title":"private title", "io.mindroom.latest_reply":"private preview"}}});
	for (id, value) in [(&root, &mut root_before), (&reaction, &mut reaction_before)] {
		value["unsigned"] = thread.clone();
		value["unknown_field"] = json!("preserved");
		f.patch(id, value).await?;
	}
	let erased = f.message(room(), "retained original").await?;
	let mut erased_row = f.stored(&erased).await?;
	s.db["eventid_originalpdu"].insert(&erased, serde_json::to_vec(&erased_row)?);
	s.db["timeredacted_eventid"].put((1_u64, &erased), [] as [u8; 0]);
	erased_row["content"] = json!({});
	f.patch(&erased, &erased_row).await?;
	let mut outlier = reply_before.clone();
	outlier["event_id"] = json!("$orphan");
	s.db["eventid_outlierpdu"].insert("$orphan", serde_json::to_vec(&outlier)?);
	// Re-key a locally appended event to exercise the 24-byte layout while
	// keeping its historical state snapshot. Real backfill can lack one.
	let snapshot_at_backfill_key = f
		.append(
			room(),
			alice(),
			"io.mindroom.example",
			None,
			json!({"formatted_body":"<img src='mxc://example.com/inline'>", "body":"custom event"}),
		)
		.await?;
	s.state
		.pdu_shortstatehash(&snapshot_at_backfill_key)
		.await?;
	let old = s.db["eventid_pduid"]
		.get(&snapshot_at_backfill_key)
		.await?;
	let shortroomid = s.short.get_shortroomid(room()).await?;
	let key = RawPduId::from(PduId {
		shortroomid,
		count: PduCount::Backfilled(-7),
	});
	assert_eq!(key.as_bytes().len(), 24);
	s.db["pduid_pdu"]
		.insert(&key, serde_json::to_vec(&f.stored(&snapshot_at_backfill_key).await?)?);
	s.db["pduid_pdu"].remove(old.as_ref());
	s.db["eventid_pduid"].insert(&snapshot_at_backfill_key, key);
	s.search
		.index_pdu(shortroomid, &key, "retained plaintext search");
	assert!(s.db["threadrootid_titlecounts"].count().await > 0);
	assert!(s.db["tokenids"].count().await > 0);

	let dir = f.dir.path().join("private/exports");
	// Reject passphrases stock matrix-nio would not be able to import, before
	// changing history or producing files. The ASCII retry is imported below.
	for passphrase in ["café", "example 🌱"] {
		let err = migrate(s, &[room().to_owned()], &MigrationOptions {
			apply: true,
			delete_unreferenced_media: true,
			delivery: DeliveryOptions {
				export: Some((&dir, passphrase)),
				..exports(&dir)
			},
			..MigrationOptions::default()
		})
		.await
		.err()
		.expect("must reject incompatible passphrase");
		assert!(err.to_string().contains("must be ASCII"));
		assert!(!dir.exists());
		assert_eq!(f.stored(&root).await?, root_before);
		assert!(variant_path.exists());
	}
	let report = migrate(s, &[room().to_owned()], &MigrationOptions {
		apply: true,
		delete_unreferenced_media: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert!(
		report.preflight.rooms[0]
			.inline_mxc_warnings
			.contains(&"mxc://example.com/inline".to_owned())
	);
	assert!(
		report.media.deleted.contains(&image)
			&& report.media.deleted.contains(&sidecar)
			&& report.media.deleted.contains(&nested_sidecar)
			&& report.media.deleted.contains(&nested)
	);
	assert!(report.media.retained.contains(&thumbnail));
	assert!(!variant_path.exists());
	assert_eq!(
		s.db["mediaid_file"]
			.keys_prefix_raw(&(&mxc.parts()?, Interfix))
			.count()
			.await,
		0
	);
	assert_eq!(
		s.db["mediaid_user"]
			.keys_prefix_raw(&(&mxc.parts()?, Interfix))
			.count()
			.await,
		0
	);
	assert!(
		s.media
			.get_metadata(&OwnedMxcUri::from(thumbnail.as_str()).parts()?)
			.await
			.is_some()
	);
	assert_eq!(s.db["eventid_originalpdu"].count().await, 0);
	assert_eq!(s.db["timeredacted_eventid"].count().await, 0);
	assert_eq!(
		s.db["tokenids"]
			.raw_keys_prefix(&shortroomid.to_be_bytes())
			.count()
			.await,
		0
	);
	assert!(s.db["tokenids"].count().await > 0, "non-migrated search rows survived");
	assert_eq!(s.db["threadrootid_titlecounts"].count().await, 0);
	let orphan: Value =
		serde_json::from_slice(&s.db["eventid_outlierpdu"].get("$orphan").await?)?;
	assert_eq!(orphan["content"], json!({}));
	assert_eq!(f.stored(&encryption).await?, original_state);
	assert_eq!(f.stored(&erased).await?, erased_row);
	assert_eq!(f.stored(&reaction).await?["content"], reaction_before["content"]);
	for id in [&root, &reaction] {
		let row = f.stored(id).await?;
		assert_eq!(row["unknown_field"], "preserved");
		let thread = &row["unsigned"]["m.relations"]["m.thread"];
		let copy = &thread["latest_event"];
		assert_eq!(copy["event_id"], reply.as_str());
		assert_eq!(copy["type"], "m.room.encrypted");
		assert_eq!(copy["content"], f.stored(&reply).await?["content"]);
		assert!(
			thread.get("io.mindroom.title").is_none()
				&& thread.get("io.mindroom.latest_reply").is_none()
		);
	}
	assert_eq!(f.stored(&snapshot_at_backfill_key).await?["type"], "m.room.encrypted");
	let exported = export_path(&dir, alice());
	assert_eq!(fs::metadata(&exported)?.permissions().mode() & 0o777, 0o600);
	let verified = verify_rooms(s, &[room().to_owned()], Some((&exported, PASSPHRASE))).await?;
	assert_eq!(verified.decrypted_events, 5);
	assert_eq!(verified.verified_attachments, 6);
	assert_eq!(verify_export_cli(&f, &exported)?["decrypted_events"], 5);
	let decrypted_sticker = decrypt_event(&f, &sticker, &dir).await?;
	assert_eq!(decrypted_sticker["type"], "m.room.message");
	assert_eq!(decrypted_sticker["content"]["msgtype"], "m.image");
	assert!(decrypted_sticker["content"].get("url").is_none());
	assert_eq!(
		decrypt_file(&f, decrypted_sticker["content"]["file"].clone()).await?,
		b"full image"
	);
	let encrypted_edit = f.stored(&edit).await?;
	assert_eq!(encrypted_edit["type"], "m.room.encrypted");
	let outer_content = &encrypted_edit["content"];
	assert_eq!(outer_content["m.relates_to"]["event_id"], root.as_str());
	assert_eq!(outer_content["io.mindroom.stream_status"], "complete");
	assert_eq!(outer_content["io.mindroom.silent_scheduled"], true);
	assert_eq!(outer_content["com.mindroom.visible_router_voice_echo"], true);
	assert_eq!(outer_content["com.mindroom.config_confirmation_reaction"], "$reaction");
	assert!(outer_content.get("m.new_content").is_none());
	let inner_edit = decrypt_event(&f, &edit, &dir).await?;
	let bytes = decrypt_file(&f, inner_edit["content"]["m.new_content"]["file"].clone()).await?;
	let sidecar: Value = serde_json::from_slice(&bytes)?;
	assert!(sidecar["custom"].get("url").is_none());
	let bytes = decrypt_file(&f, sidecar["custom"]["file"].clone()).await?;
	let nested: Value = serde_json::from_slice(&bytes)?;
	assert_eq!(decrypt_file(&f, nested["file"].clone()).await?, b"nested object");
	Ok(())
}

#[tokio::test]
async fn encrypts_orphan_edits_and_additional_timeline_types() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let edit = f.message(room(), "* edit").await?;
	let edit_content = json!({
		"body":"* edit", "msgtype":"m.text",
		"m.relates_to":{"rel_type":"m.replace", "event_id":"$missing"},
		"m.new_content":{"body":"edit", "msgtype":"m.text"},
	});
	let mut row = f.stored(&edit).await?;
	row["content"] = edit_content.clone();
	row["content"]["m.new_content"]["body"] = json!(42);
	f.patch(&edit, &row).await?;
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let err = run_preflight(&f.services, &rooms, &opts)
		.await
		.err()
		.expect("malformed edit must fail");
	assert!(err.to_string().contains("invalid m.new_content"));
	row["content"] = edit_content.clone();
	f.patch(&edit, &row).await?;

	let mut expected = vec![(edit, "m.room.message", edit_content)];
	for (kind, content) in [
		("com.mindroom.thread.tag", json!({"tag":"example"})),
		("org.matrix.msc4075.rtc.notification", json!({"notification_type":"ring"})),
	] {
		let id = f
			.append(room(), alice(), kind, None, content.clone())
			.await?;
		expected.push((id, kind, content));
	}
	let preflight = run_preflight(&f.services, &rooms, &opts).await?;
	let events = preflight.rooms[0].events;
	assert_eq!(events.orphan_edits, 1);
	assert_eq!(events.edits, 0);
	assert_eq!(events.encrypted_events, 3);
	assert!(!dir.exists());
	opts.apply = true;
	let report = migrate(&f.services, &rooms, &opts).await?;
	assert_eq!(report.preflight.rooms[0].events.orphan_edits, 1);
	assert_eq!(verify_export_cli(&f, &export_path(&dir, alice()))?["decrypted_events"], 3);
	for (id, kind, content) in expected {
		assert_eq!(f.stored(&id).await?["type"], "m.room.encrypted");
		let inner = decrypt_event(&f, &id, &dir).await?;
		assert_eq!(inner["type"], kind);
		assert_eq!(inner["content"], content);
	}
	Ok(())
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
	let original = json!({"body":"🙂".repeat(13_500), "msgtype":"m.notice",
		"m.relates_to":{"rel_type":"m.thread", "event_id":root},
		"m.mentions":{"user_ids":[alice()]}, "io.mindroom.stream_status":"complete",
		"io.mindroom.reasoning":{"text":"example reasoning"}, "com.mindroom.example":true});
	let message = f
		.append(room(), alice(), "m.room.message", None, original.clone())
		.await?;
	let large_edit = json!({"body":"界".repeat(17_334), "msgtype":"m.text",
		"m.mentions":{"user_ids":[alice()]}, "io.mindroom.tool_trace":["example trace"]});
	let edit_envelope = json!({
		"body":"* edit fallback", "msgtype":"m.text", "m.relates_to":relation, "m.new_content":large_edit,
		"format":"org.matrix.custom.html", "formatted_body":"<em>Distinct outer fallback</em>",
		"io.mindroom.suppress_push":true, "com.mindroom.outer_example":{"example":"outer metadata"},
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
		"io.mindroom.stream_status",
		"com.mindroom.example",
	] {
		assert_eq!(message[name], original[name]);
	}
	assert!(message.get("io.mindroom.reasoning").is_none());
	let edit = decrypt_event(&f, &sidecar_edit, &dir).await?;
	let edit = &edit["content"];
	assert_eq!(edit["m.relates_to"], relation);
	assert_eq!(edit["io.mindroom.suppress_push"], true);
	assert_eq!(edit["m.new_content"]["m.mentions"], large_edit["m.mentions"]);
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
async fn thread_bundle_can_exceed_raw_pdu_budget_without_losing_latest_reply() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let root_body = "r".repeat(27_000);
	let reply_body = "s".repeat(27_000);
	let root = f.message(room(), &root_body).await?;
	let reply = f
		.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.text", "body":reply_body,
		"m.relates_to":{"rel_type":"m.thread", "event_id":root}}),
		)
		.await?;
	let before = f.stored(&root).await?;
	assert!(serde_json::to_vec(&before)?.len() <= MAX_PDU_BYTES);
	assert_eq!(
		before["unsigned"]["m.relations"]["m.thread"]["latest_event"]["event_id"],
		reply.as_str()
	);
	let dir = f.dir.path().join("exports");
	let report = migrate(&f.services, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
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
	let after = f.stored(&root).await?;
	let size = serde_json::to_vec(&after)?.len();
	assert!(size > MAX_PDU_BYTES && size <= MAX_SERVED_PDU_BYTES);
	let typed: Pdu = f.services.timeline.get_non_outlier(&root).await?;
	assert!(typed.unsigned.is_some());
	let thread = &after["unsigned"]["m.relations"]["m.thread"];
	assert_eq!(thread["count"], 1);
	assert_eq!(thread["latest_event"]["type"], "m.room.encrypted");
	assert_eq!(thread["latest_event"]["content"], f.stored(&reply).await?["content"]);
	assert_eq!(decrypt_event(&f, &root, &dir).await?["content"]["body"], root_body);
	assert_eq!(decrypt_event(&f, &reply, &dir).await?["content"]["body"], reply_body);
	let report = verify_export_cli(&f, &export_path(&dir, alice()))?;
	assert_eq!(report["decrypted_events"], 2);
	Ok(())
}
