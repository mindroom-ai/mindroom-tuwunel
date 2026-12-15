mod common;

use std::{fs, os::unix::fs::PermissionsExt};

use anyhow::Result;
use common::{Fixture, PASSPHRASE, alice, bob, exports, other, room};
use ruma::{OwnedMxcUri, events::room::message::RoomMessageEventContent};
use serde_json::{Value, json};
use tuwunel_encrypt_rooms::{
	MigrationOptions, crypto::MEGOLM, delivery::export_path, migrate, run_preflight,
	verify::verify_rooms,
};
use tuwunel_matrix::{PduBuilder, PduCount};
use tuwunel_service::rooms::timeline::Backfilled;

#[tokio::test]
async fn cli_opens_smtp_enabled_config_without_starting_email() -> Result<()> {
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	for command in ["preflight", "migrate", "verify"] {
		let output = f.cli(command)?.output()?;
		assert!(
			output.status.success(),
			"{command}: {}",
			String::from_utf8_lossy(&output.stderr)
		);
	}
	Ok(())
}

#[tokio::test]
async fn failed_directory_durability_leaves_pdus_and_plaintext_media_intact() -> Result<()> {
	for block_export_parent in [true, false] {
		let f = Fixture::with_media_replica(true).await?;
		let s = &f.services;
		f.room(room(), false).await?;
		f.encryption(room(), MEGOLM).await?;
		let plaintext = b"original attachment";
		let image = f.media("image", plaintext).await?;
		let event = f
			.append(
				room(),
				alice(),
				"m.room.message",
				None,
				json!({"msgtype":"m.image", "body":"image", "url":image}),
			)
			.await?;
		let original = f.stored(&event).await?;
		let export_parent = f.dir.path().join("private");
		fs::create_dir(&export_parent)?;
		let dir = export_parent.join("exports");
		let (denied, expected) = if block_export_parent {
			(export_parent, "creating durable export directory")
		} else {
			(f.dir.path().join("replica"), "syncing ciphertext media directory")
		};

		// Creating files still works, but opening the directory for fsync does
		// not. Privileged test runners can bypass this permission check.
		let permissions = fs::metadata(&denied)?.permissions();
		fs::set_permissions(&denied, fs::Permissions::from_mode(0o300))?;
		if fs::File::open(&denied).is_ok() {
			fs::set_permissions(&denied, permissions)?;
			return Ok(());
		}
		let result = migrate(s, &[room().to_owned()], &MigrationOptions {
			apply: true,
			compact: false,
			delete_unreferenced_media: true,
			delivery: exports(&dir),
			..MigrationOptions::default()
		})
		.await;
		fs::set_permissions(&denied, permissions)?;
		let err = result
			.err()
			.unwrap_or_else(|| panic!("must fail at {expected}"));
		assert!(err.to_string().contains(expected), "{err:#}");
		assert_eq!(f.stored(&event).await?, original);
		assert_eq!(
			s.media
				.get_stored(&OwnedMxcUri::from(image.as_str()).parts()?)
				.await?
				.content,
			plaintext
		);
	}
	Ok(())
}

#[tokio::test]
async fn finalised_delayed_plaintext_blocks_migration_and_verification() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	let rooms = [room().to_owned()];
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let content = json!({"msgtype":"m.text", "body":"scheduled message"});
	let delay = f.schedule_message(room(), &content)?;
	let event = s
		.delayed_events
		.send(&delay, Some(alice()))
		.await?;
	let map = &s.db["delayid_finalised"];
	let record = map.get(delay.as_str()).await?.to_vec();
	let finalised: Value = serde_json::from_slice(&record)?;
	assert_eq!(finalised["finalised"]["event_id"], event.as_str());
	assert_eq!(finalised["content"], content);

	let dir = f.dir.path().join("exports");
	let mut opts = MigrationOptions {
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let err = run_preflight(s, &rooms, &opts)
		.await
		.err()
		.expect("preflight must refuse");
	assert!(
		err.to_string()
			.contains("finalised delayed event retains plaintext")
	);
	opts.apply = true;
	let err = migrate(s, &rooms, &opts)
		.await
		.err()
		.expect("apply must refuse");
	assert!(
		err.to_string()
			.contains("finalised delayed event retains plaintext")
	);
	assert_eq!(f.stored(&event).await?["content"], content);
	assert!(!dir.exists());

	// Model a prior migration that encrypted the timeline but missed this copy.
	map.remove(delay.as_str());
	migrate(s, &rooms, &opts).await?;
	assert_eq!(
		verify_rooms(s, &rooms, None)
			.await?
			.encrypted_events,
		1
	);
	map.insert(delay.as_str(), &record);
	let err = verify_rooms(s, &rooms, None)
		.await
		.err()
		.expect("verification must refuse");
	assert!(
		err.to_string()
			.contains("finalised delayed event retains plaintext")
	);
	Ok(())
}

#[tokio::test]
async fn fail_closed_dry_run_and_idempotency() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	let rooms = [room().to_owned()];
	let dir = f.dir.path().join("exports");
	let mut opts = MigrationOptions {
		apply: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	f.room(room(), false).await?;
	let note = f
		.message(room(), "plaintext before migration")
		.await?;
	let original = f.stored(&note).await?;
	assert!(
		migrate(s, &rooms, &opts)
			.await
			.err()
			.expect("migration must fail")
			.to_string()
			.contains("missing or invalid m.room.encryption")
	);
	f.encryption(room(), "unsupported").await?;
	assert!(
		migrate(s, &rooms, &opts)
			.await
			.err()
			.expect("migration must fail")
			.to_string()
			.contains("wrong m.room.encryption")
	);
	f.encryption(room(), MEGOLM).await?;
	assert!(
		migrate(s, &rooms, &MigrationOptions {
			apply: true,
			..MigrationOptions::default()
		})
		.await
		.err()
		.expect("migration must fail")
		.to_string()
		.contains("supply --export-keys-dir")
	);
	let mut remote = original.clone();
	remote["event_id"] = json!("$historical");
	remote["type"] = json!("m.room.member");
	remote["state_key"] = json!(format!("{}:8448", bob()));
	remote["content"] = json!({"membership":"leave"});
	s.db["eventid_outlierpdu"].insert("$historical", serde_json::to_vec(&remote)?);
	assert!(
		migrate(s, &rooms, &opts)
			.await
			.err()
			.expect("migration must fail")
			.to_string()
			.contains("remote historical member")
	);
	s.db["eventid_outlierpdu"].remove("$historical");
	s.db["delayid_event"].insert(
		"example",
		serde_json::to_vec(&json!({"room_id":room(),"type":"m.room.message","content":{}}))?,
	);
	assert!(
		migrate(s, &rooms, &opts)
			.await
			.err()
			.expect("migration must fail")
			.to_string()
			.contains("pending delayed event")
	);
	s.db["delayid_event"].remove("example");
	f.room(other(), false).await?;
	f.encryption(other(), MEGOLM).await?;
	// Oversized messages have a sidecar fallback; custom timeline types do not.
	f.append(
		other(),
		alice(),
		"io.mindroom.example",
		None,
		json!({"body":"x".repeat(50_000)}),
	)
	.await?;
	assert!(
		migrate(s, &[room().to_owned(), other().to_owned()], &opts)
			.await
			.err()
			.expect("migration must fail")
			.to_string()
			.contains("exceeds 65,535 bytes")
	);
	assert_eq!(f.stored(&note).await?, original);
	assert!(!dir.exists());
	let count = s.globals.current_count();
	opts.apply = false;
	let summary = run_preflight(s, &rooms, &opts).await?;
	assert_eq!(summary.rooms[0].events.encrypted_events, 1);
	let pass = f.dir.path().join("passphrase.txt");
	fs::write(&pass, PASSPHRASE)?;
	let cli = f
		.cli("migrate")?
		.arg("--export-keys-dir")
		.arg(&dir)
		.arg("--export-passphrase-file")
		.arg(pass)
		.output()?;
	assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
	let dry_run: Value = serde_json::from_slice(&cli.stdout)?;
	assert_eq!(dry_run["applied"], false);
	assert_eq!(s.globals.current_count(), count);
	assert_eq!(f.stored(&note).await?, original);
	assert!(!dir.exists());
	opts.apply = true;
	migrate(s, &rooms, &opts).await?;
	let ciphertext = f.stored(&note).await?;
	let export = fs::read(export_path(&dir, alice()))?;
	let second = migrate(s, &rooms, &opts).await?;
	assert_eq!(second.preflight.rooms[0].events.encrypted_events, 0);
	assert_eq!(second.delivery.export_files, 0);
	assert_eq!(fs::read(export_path(&dir, alice()))?, export);
	assert_eq!(f.stored(&note).await?, ciphertext);
	Ok(())
}

#[tokio::test]
async fn backfilled_message_without_history_snapshot_is_refused() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	let rooms = [room().to_owned()];
	f.room(room(), false).await?;
	let builder = PduBuilder::timeline(&RoomMessageEventContent::text_plain("old history"));
	let lock = s.state.mutex.lock(room()).await;
	let (pdu, json) = s
		.timeline
		.create_hash_and_sign_event(builder, alice(), room(), &lock)
		.await?;
	drop(lock);
	f.join(room(), bob()).await?;
	f.encryption(room(), MEGOLM).await?;

	// Feed a signed event through actual backfill ingestion instead of moving a
	// normally appended PDU (which already has a recorded state snapshot).
	let version = s.state.get_room_version(room()).await?;
	let incoming = s
		.federation
		.format_pdu_into(json, Some(&version))
		.await;
	let outcome = s
		.timeline
		.backfill_pdu(room(), s.globals.server_name(), incoming)
		.await?;
	assert_eq!(outcome, Backfilled::Prepended);
	let id = &pdu.event_id;
	let key = s.timeline.get_pdu_id(id).await?;
	assert_eq!(key.as_bytes().len(), 24);
	assert!(matches!(key.pdu_count(), PduCount::Backfilled(_)));
	let missing = s
		.state
		.pdu_shortstatehash(id)
		.await
		.expect_err("backfill must have no snapshot");
	assert!(missing.is_not_found(), "{missing:#}");
	// Tuwunel's ordinary read path falls back to current membership, which would
	// wrongly grant Bob a share of the migrated session for this older event.
	assert!(
		s.state_accessor
			.try_user_can_see_event(bob(), &pdu)
			.await?
	);
	let original = f.stored(id).await?;
	assert_eq!(original["type"], "m.room.message");

	let dir = f.dir.path().join("exports");
	let mut opts = MigrationOptions {
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let preflight = run_preflight(s, &rooms, &opts)
		.await
		.err()
		.expect("preflight must refuse");
	opts.apply = true;
	let apply = migrate(s, &rooms, &opts)
		.await
		.err()
		.expect("apply must refuse");
	for err in [preflight, apply] {
		assert_eq!(err.to_string(), format!("missing history snapshot for {id}"));
	}
	assert_eq!(f.stored(id).await?, original);
	assert!(!dir.exists());
	Ok(())
}

#[tokio::test]
async fn oversized_media_messages_fail_closed_instead_of_replacing_the_attachment() -> Result<()>
{
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let root = f.message(room(), "root").await?;
	let original = f.media("image", b"example attachment").await?;
	let content = json!({"msgtype":"m.image", "body":"x".repeat(52_000), "url":original});
	let event = f.message(room(), "fallback").await?;
	let mut row = f.stored(&event).await?;
	let dir = f.dir.path().join("exports");
	let rooms = [room().to_owned()];
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	for content in [
		content.clone(),
		json!({
			"msgtype":"m.text", "body":"* edit", "m.new_content":content,
			"m.relates_to":{"rel_type":"m.replace", "event_id":root},
		}),
	] {
		row["content"] = content;
		f.patch(&event, &row).await?;
		opts.apply = false;
		let err = run_preflight(&f.services, &rooms, &opts)
			.await
			.err()
			.expect("preflight must fail");
		assert!(err.to_string().contains("unsupported msgtype"));
		opts.apply = true;
		let err = migrate(&f.services, &rooms, &opts)
			.await
			.err()
			.expect("apply must fail");
		assert!(err.to_string().contains("unsupported msgtype"));
		assert_eq!(f.stored(&event).await?, row);
		assert!(!dir.exists());
		assert_eq!(f.services.db["mediaid_file"].count().await, 1);
	}
	Ok(())
}

#[tokio::test]
async fn malformed_expiry_key_blocks_preflight_and_migration_before_writes() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let plaintext = b"example attachment";
	let url = f.media("image", plaintext).await?;
	let event = f
		.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.image", "body":"example", "url":url}),
		)
		.await?;
	let original = f.stored(&event).await?;
	// An expiry key starts with an eight-byte timestamp; this cannot decode.
	s.db["timeredacted_eventid"].insert(b"x", [] as [u8; 0]);
	let rooms = [room().to_owned()];
	let dir = f.dir.path().join("exports");
	let mut opts = MigrationOptions {
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	};
	let preflight = run_preflight(s, &rooms, &opts)
		.await
		.err()
		.expect("preflight must fail");
	let dry_run = migrate(s, &rooms, &opts)
		.await
		.err()
		.expect("dry run must fail");
	opts.apply = true;
	let apply = migrate(s, &rooms, &opts)
		.await
		.err()
		.expect("apply must fail");
	for err in [preflight, dry_run, apply] {
		assert_eq!(err.to_string(), "reading timeredacted_eventid keys");
	}
	assert!(!dir.exists());
	assert_eq!(f.stored(&event).await?, original);
	assert_eq!(s.db["mediaid_file"].count().await, 1);
	let mxc = OwnedMxcUri::from(url.as_str());
	assert_eq!(s.media.get_stored(&mxc.parts()?).await?.content, plaintext);
	Ok(())
}
