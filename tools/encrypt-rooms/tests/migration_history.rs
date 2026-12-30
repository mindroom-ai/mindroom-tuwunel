mod common;

use std::{fs, os::unix::fs::PermissionsExt};

use anyhow::Result;
use common::{
	Fixture, PASSPHRASE, alice, decrypt_event, decrypt_file, exports, other, room,
	verify_export_cli,
};
use futures::StreamExt;
use ruma::OwnedMxcUri;
use serde_json::{Value, json};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_encrypt_rooms::{
	MigrationOptions,
	crypto::MEGOLM,
	delivery::{DeliveryOptions, export_path},
	migrate, run_preflight,
	verify::verify_rooms,
};
use tuwunel_matrix::{
	Pdu, PduCount, PduId, RawPduId,
	pdu::{MAX_PDU_BYTES, MAX_SERVED_PDU_BYTES},
};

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

#[tokio::test]
async fn search_scrub_crosses_batch_boundary_without_touching_other_rooms() -> Result<()> {
	let f = Fixture::new().await?;
	let services = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let event = f.message(room(), "example").await?;
	let unrelated = f.message(other(), "unrelated").await?;
	let selected = services
		.short
		.get_shortroomid(room())
		.await?
		.to_be_bytes();
	let other_prefix = services
		.short
		.get_shortroomid(other())
		.await?
		.to_be_bytes();
	let tokens = &services.db["tokenids"];
	let mut seed = services.db.txn();
	let mut key = vec![b'x'; 4096];
	key[..8].copy_from_slice(&selected);
	for index in 0..4500_u32 {
		key[8..12].copy_from_slice(&index.to_be_bytes());
		seed.insert_raw(tokens, &key, [] as [u8; 0]);
	}
	seed.try_execute()?;
	let expiry = &services.db["timeredacted_eventid"];
	for event in [&event, &unrelated] {
		expiry.put((1_u64, event), [] as [u8; 0]);
	}
	let rooms = [room().to_owned()];
	let dir = f.dir.path().join("exports");
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let audit = migrate(services, &rooms, &opts).await?;
	assert!(audit.preflight.rooms[0].search_tokens >= 4500);
	assert_eq!(expiry.count().await, 2);
	opts.apply = true;
	migrate(services, &rooms, &opts).await?;
	assert_eq!(tokens.raw_keys_prefix(&selected).count().await, 0);
	assert!(
		tokens
			.raw_keys_prefix(&other_prefix)
			.count()
			.await
			> 0
	);
	assert_eq!(expiry.count().await, 1);
	assert!(expiry.qry(&(1_u64, unrelated)).await.is_ok());
	assert_eq!(
		verify_rooms(services, &rooms, None)
			.await?
			.encrypted_events,
		1
	);
	Ok(())
}
