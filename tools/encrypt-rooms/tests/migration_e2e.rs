use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command, sync::Arc};

use anyhow::Result;
use futures::StreamExt;
use ruma::{
	DeviceId, EventId, OwnedEventId, OwnedMxcUri, RoomId, UserId, device_id, room_id, serde::Raw,
	user_id,
};
use serde_json::{Value, json, value::to_raw_value};
use tempfile::TempDir;
use tokio::runtime::Handle;
use tracing::subscriber::NoSubscriber;
use tuwunel_core::{
	Server,
	config::{Config, Figment, Sources},
	log::{LogLevelReloadHandles, Logging, capture::State},
	metrics::Metrics,
	utils::time::now_millis,
};
use tuwunel_database::{Interfix, serialize_key};
use tuwunel_encrypt_rooms::{
	MigrationOptions,
	crypto::{EncryptedAttachment, MEGOLM, decrypt_media_bytes, decrypt_room_key_export},
	delivery::{DeliveryOptions, export_path},
	migrate, run_preflight,
	verify::verify_rooms,
};
use tuwunel_matrix::{PduBuilder, PduCount, PduId, RawPduId};
use tuwunel_service::{
	Services,
	delayed_events::{DelayId, Event},
};
use vodozemac::{
	Curve25519PublicKey,
	megolm::{ExportedSessionKey, InboundGroupSession, MegolmMessage, SessionConfig},
	olm::{Account, OlmMessage, Session},
	pk_encryption::{Message, PkDecryption},
};

fn alice() -> &'static UserId { user_id!("@alice:example.com") }
fn bob() -> &'static UserId { user_id!("@bob:example.com") }
fn room() -> &'static RoomId { room_id!("!room:example.com") }
fn other() -> &'static RoomId { room_id!("!other:example.com") }
fn otk() -> &'static DeviceId { device_id!("ONE_TIME") }
fn fallback_device() -> &'static DeviceId { device_id!("FALLBACK") }
const PASSPHRASE: &str = "example test passphrase";

struct Fixture {
	dir: TempDir,
	services: Arc<Services>,
}

impl Fixture {
	async fn new() -> Result<Self> { Self::with_media_replica(false).await }

	async fn with_media_replica(replica: bool) -> Result<Self> {
		let dir = tempfile::tempdir()?;
		let mut config = Figment::new()
			.merge(("server_name", "example.com"))
			.merge(("database_path", dir.path().to_str().unwrap()))
			.merge(("federation.enable", false))
			.merge(("database_migrations", false));
		if replica {
			let path = dir.path().join("replica");
			fs::create_dir(&path)?;
			config = config
				.merge(("storage_provider.replica.local.base_path", path))
				.merge(("media.storage_providers", ["media", "replica"]));
		}
		let config = Config::new(&config)?;
		let runtime = Handle::current();
		let logging = Logging {
			subscriber: Arc::new(NoSubscriber::new()),
			reload: LogLevelReloadHandles::default(),
			capture: Arc::new(State::new()),
		};
		let server = Arc::new(Server::new(
			config,
			Sources::default(),
			Some(&runtime),
			logging,
			Metrics::new(Some(&runtime)),
		));
		let services = Services::build(server).await?;
		for user in [alice(), bob()] {
			services.users.create(user, None, None).await?;
		}
		Ok(Self { dir, services })
	}

	async fn append(
		&self,
		room: &RoomId,
		sender: &UserId,
		kind: &str,
		state: Option<&str>,
		content: Value,
	) -> Result<OwnedEventId> {
		let lock = self.services.state.mutex.lock(room).await;
		let builder = PduBuilder {
			event_type: kind.into(),
			state_key: state.map(Into::into),
			content: to_raw_value(&content)?.into(),
			..PduBuilder::default()
		};
		Ok(self
			.services
			.timeline
			.build_and_append_pdu(builder, sender, room, &lock)
			.await?)
	}

	async fn room(&self, room: &RoomId, federate: bool) -> Result<()> {
		self.services
			.short
			.get_or_create_shortroomid(room)
			.await;
		self.append(
			room,
			alice(),
			"m.room.create",
			Some(""),
			json!({"room_version":"11", "m.federate":federate}),
		)
		.await?;
		self.join(room, alice()).await?;
		self.append(room, alice(), "m.room.join_rules", Some(""), json!({"join_rule":"public"}))
			.await?;
		self.append(
			room,
			alice(),
			"m.room.history_visibility",
			Some(""),
			json!({"history_visibility":"joined"}),
		)
		.await?;
		Ok(())
	}

	async fn join(&self, room: &RoomId, user: &UserId) -> Result<()> {
		self.append(
			room,
			user,
			"m.room.member",
			Some(user.as_str()),
			json!({"membership":"join"}),
		)
		.await?;
		Ok(())
	}

	async fn encryption(&self, room: &RoomId, algorithm: &str) -> Result<OwnedEventId> {
		self.append(room, alice(), "m.room.encryption", Some(""), json!({"algorithm":algorithm}))
			.await
	}

	async fn message(&self, room: &RoomId, body: &str) -> Result<OwnedEventId> {
		self.append(
			room,
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.text", "body":body}),
		)
		.await
	}

	fn schedule_message(&self, room: &RoomId, content: &Value) -> Result<DelayId> {
		let delay_ms = 60_000;
		Ok(self.services.delayed_events.schedule(
			&Event {
				user_id: alice().to_owned(),
				room_id: room.to_owned(),
				event_type: "m.room.message".into(),
				state_key: None,
				content: to_raw_value(content)?.into(),
				redacts: None,
				timestamp: None,
				delay_ms,
				due_ms: now_millis() + delay_ms,
				finalised: None,
				sticky_duration_ms: None,
			},
			None,
		))
	}

	async fn media(&self, id: &str, bytes: &[u8]) -> Result<String> {
		let uri = OwnedMxcUri::from(format!("mxc://example.com/{id}"));
		self.services
			.media
			.create(&uri.parts()?, Some(alice()), None, Some("text/plain"), bytes)
			.await?;
		Ok(uri.to_string())
	}

	async fn stored(&self, id: &EventId) -> Result<Value> {
		Ok(serde_json::to_value(self.services.timeline.get_pdu_json(id).await?)?)
	}

	async fn patch(&self, id: &EventId, value: &Value) -> Result<()> {
		let key = self.services.db["eventid_pduid"].get(id).await?;
		self.services.db["pduid_pdu"].insert(key.as_ref(), serde_json::to_vec(value)?);
		Ok(())
	}

	fn cli(&self, command: &str) -> Result<Command> {
		let config = self.dir.path().join("test.toml");
		fs::write(
			&config,
			format!(
				"[global]\nserver_name = 'example.com'\ndatabase_path = '{}'\n\
				 [global.well_known]\nclient = 'https://example.com'\n\
				 [global.smtp]\nconnection_uri = 'smtps://example.com:465'\nsender = 'alice@example.com'\n",
				self.dir.path().display()
			),
		)?;
		self.services.db.engine.sync()?;
		let mut cli = Command::new(env!("CARGO_BIN_EXE_tuwunel-encrypt-rooms"));
		cli.args([command, "--config"])
			.arg(config)
			.args(["--room", room().as_str(), "--json"]);
		Ok(cli)
	}
}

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

fn exports(dir: &Path) -> DeliveryOptions<'_> {
	DeliveryOptions {
		to_device: false,
		key_backup: false,
		export: Some((dir, PASSPHRASE)),
	}
}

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
	let sidecar = f
		.media(
			"sidecar",
			&serde_json::to_vec(
				&json!({"msgtype":"m.notice", "body":"long text", "custom":{"url":nested}}),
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
	let backfilled = f
		.append(
			room(),
			alice(),
			"io.mindroom.example",
			None,
			json!({"formatted_body":"<img src='mxc://example.com/inline'>", "body":"backfilled custom"}),
		)
		.await?;
	let old = s.db["eventid_pduid"].get(&backfilled).await?;
	let shortroomid = s.short.get_shortroomid(room()).await?;
	let key = RawPduId::from(PduId {
		shortroomid,
		count: PduCount::Backfilled(-7),
	});
	s.db["pduid_pdu"].insert(&key, serde_json::to_vec(&f.stored(&backfilled).await?)?);
	s.db["pduid_pdu"].remove(old.as_ref());
	s.db["eventid_pduid"].insert(&backfilled, key);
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
	assert_eq!(f.stored(&backfilled).await?["type"], "m.room.encrypted");
	let exported = export_path(&dir, alice());
	assert_eq!(fs::metadata(&exported)?.permissions().mode() & 0o777, 0o600);
	let verified = verify_rooms(s, &[room().to_owned()], Some((&exported, PASSPHRASE))).await?;
	assert_eq!(verified.decrypted_events, 5);
	assert_eq!(verified.verified_attachments, 5);
	let pass = f.dir.path().join("passphrase.txt");
	fs::write(&pass, PASSPHRASE)?;
	let verify = f
		.cli("verify")?
		.arg("--decrypt-with-export")
		.arg(&exported)
		.arg("--passphrase-file")
		.arg(&pass)
		.output()?;
	assert!(verify.status.success(), "{}", String::from_utf8_lossy(&verify.stderr));
	let cli_report: Value = serde_json::from_slice(&verify.stdout)?;
	assert_eq!(cli_report["decrypted_events"], 5);
	if let Some(python) = std::env::var_os("MATRIX_NIO_PYTHON") {
		assert!(
			Command::new(python)
				.arg("tests/import_nio.py")
				.arg(&exported)
				.arg(&pass)
				.status()?
				.success()
		);
	}
	let decrypted_sticker = decrypt_event(&f, &sticker, &dir).await?;
	assert_eq!(decrypted_sticker["type"], "m.room.message");
	assert_eq!(decrypted_sticker["content"]["msgtype"], "m.image");
	assert!(decrypted_sticker["content"].get("url").is_none());
	assert_eq!(
		decrypt_file(&f, decrypted_sticker["content"]["file"].clone()).await?,
		b"full image"
	);
	let encrypted_edit = f.stored(&edit).await?;
	assert_eq!(encrypted_edit["content"]["m.relates_to"]["event_id"], root.as_str());
	assert!(
		encrypted_edit["content"]
			.get("m.new_content")
			.is_none()
	);
	let inner_edit = decrypt_event(&f, &edit, &dir).await?;
	let bytes = decrypt_file(&f, inner_edit["content"]["m.new_content"]["file"].clone()).await?;
	let sidecar: Value = serde_json::from_slice(&bytes)?;
	assert!(sidecar["custom"].get("url").is_none());
	assert_eq!(decrypt_file(&f, sidecar["custom"]["file"].clone()).await?, b"nested object");
	Ok(())
}

#[tokio::test]
async fn removes_media_in_scrubbed_sidecars_unless_retained_elsewhere() -> Result<()> {
	async fn sidecar(f: &Fixture, name: &str, content: Value) -> Result<Value> {
		let url = f
			.media(name, &serde_json::to_vec(&content)?)
			.await?;
		Ok(json!({"msgtype":"m.notice", "body":"sidecar preview", "url":url,
			"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}}))
	}

	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let image = f
		.media("unique", b"only in a redaction original")
		.await?;
	let shared = f
		.media("shared", b"also in a retained sidecar")
		.await?;
	let nested =
		sidecar(&f, "nested", json!({"url":image, "info":{"thumbnail_url":shared}})).await?;
	let original = sidecar(&f, "original", json!({"nested":nested})).await?;
	let id = f
		.append(room(), alice(), "m.room.message", None, original.clone())
		.await?;
	let mut row = f.stored(&id).await?;
	s.db["eventid_originalpdu"].insert(&id, serde_json::to_vec(&row)?);
	row["content"] = json!({});
	f.patch(&id, &row).await?;

	let retained = sidecar(&f, "retained", json!({"url":shared})).await?;
	f.append(other(), alice(), "m.room.message", None, retained)
		.await?;
	let orphan_image = f
		.media("orphan_image", b"only in a scrubbed outlier")
		.await?;
	let orphan = sidecar(&f, "orphan", json!({"url":orphan_image})).await?;
	row["event_id"] = json!("$orphan");
	row["content"] = orphan.clone();
	s.db["eventid_outlierpdu"].insert("$orphan", serde_json::to_vec(&row)?);

	let mut opts = MigrationOptions {
		delete_unreferenced_media: true,
		compact: false,
		..MigrationOptions::default()
	};
	let rooms = [room().to_owned()];
	let dry_run = migrate(s, &rooms, &opts).await?;
	assert!(dry_run.media.deleted.is_empty());
	assert!(dry_run.media.eligible.contains(&image));
	assert_eq!(dry_run.media.retained, std::slice::from_ref(&shared));
	opts.apply = true;
	let report = migrate(s, &rooms, &opts).await?;
	for url in [
		&image,
		nested["url"].as_str().unwrap(),
		original["url"].as_str().unwrap(),
		&orphan_image,
		orphan["url"].as_str().unwrap(),
	] {
		assert!(
			report
				.media
				.deleted
				.iter()
				.any(|deleted| deleted == url),
			"not deleted: {url}"
		);
		assert!(
			s.media
				.get_stored(&OwnedMxcUri::from(url).parts()?)
				.await
				.is_err()
		);
	}
	assert_eq!(report.media.retained, std::slice::from_ref(&shared));
	assert_eq!(
		s.media
			.get_stored(&OwnedMxcUri::from(shared).parts()?)
			.await?
			.content,
		b"also in a retained sidecar"
	);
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

async fn add_device(
	s: &Services,
	user: &UserId,
	device: &DeviceId,
	fallback: bool,
) -> Result<Account> {
	let mut account = Account::new();
	s.users
		.create_device(user, Some(device), (None, None), None, None, None)
		.await?;
	s.users
		.add_device_keys(
			user,
			device,
			&Raw::from_json(to_raw_value(&json!({"user_id":user,"device_id":device,
		"algorithms":[MEGOLM,"m.olm.v1.curve25519-aes-sha2"], "signatures":{},
		"keys": {format!("curve25519:{device}"):account.curve25519_key().to_base64(),
			format!("ed25519:{device}"):account.ed25519_key().to_base64()}}))?),
		)
		.await?;
	let curve = if fallback {
		account.generate_fallback_key();
		*account.fallback_key().values().next().unwrap()
	} else {
		account.generate_one_time_keys(1);
		*account.one_time_keys().values().next().unwrap()
	};
	let mut key = json!({"key":curve.to_base64()});
	if fallback {
		key["fallback"] = true.into();
	}
	let signature = account
		.sign(serde_json::to_vec(&key)?)
		.to_base64();
	key["signatures"] = json!({user.as_str(): {format!("ed25519:{device}"):signature}});
	let id: ruma::OwnedOneTimeKeyId = "signed_curve25519:example".try_into()?;
	let key = Raw::from_json(to_raw_value(&key)?);
	if fallback {
		s.users
			.add_fallback_keys(user, device, [(&*id, &key)].into_iter())
			.await?;
	} else {
		s.users
			.add_one_time_keys(user, device, &[(id, key)].into(), 1)
			.await?;
	}
	Ok(account)
}

async fn delivered(
	s: &Services,
	user: &UserId,
	device: &DeviceId,
	account: &mut Account,
) -> Result<Vec<Value>> {
	let mut inbound: Option<Session> = None;
	let mut keys = Vec::new();
	let mut queue = std::pin::pin!(
		s.users
			.get_to_device_events(user, device, None, None)
	);
	while let Some((_, raw)) = queue.next().await {
		let event: Value = serde_json::from_str(raw.json().get())?;
		assert_eq!(event["sender"], alice().as_str());
		let content = &event["content"];
		let message = serde_json::from_value(
			content["ciphertext"][account.curve25519_key().to_base64()].clone(),
		)?;
		let decrypted = if let Some(olm) = inbound.as_mut() {
			olm.decrypt(&message)?
		} else {
			let sender =
				Curve25519PublicKey::from_base64(content["sender_key"].as_str().unwrap())?;
			let OlmMessage::PreKey(message) = message else {
				panic!("missing pre-key");
			};
			let created = account.create_inbound_session(
				vodozemac::olm::SessionConfig::version_1(),
				sender,
				&message,
			)?;
			inbound = Some(created.session);
			created.plaintext
		};
		let key: Value = serde_json::from_slice(&decrypted)?;
		assert_eq!(key["type"], "m.room_key");
		assert_eq!(key["sender"], alice().as_str());
		assert_eq!(key["recipient"], user.as_str());
		assert_eq!(key["recipient_keys"]["ed25519"], account.ed25519_key().to_base64());
		assert!(
			key["sender_device"]
				.as_str()
				.unwrap()
				.starts_with("MIGRATE_")
		);
		keys.push(key);
	}
	Ok(keys)
}

#[tokio::test]
async fn joined_visibility_and_three_way_key_delivery() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	let early = f.message(room(), "only Alice joined").await?;
	f.join(room(), bob()).await?;
	let late = f.message(room(), "both joined").await?;
	f.encryption(room(), MEGOLM).await?;
	let mut otk_account = add_device(s, alice(), otk(), false).await?;
	let mut fallback = add_device(s, alice(), fallback_device(), true).await?;
	let mut bob_account = add_device(s, bob(), fallback_device(), true).await?;
	let mut backups = Vec::new();
	for user in [alice(), bob()] {
		let pk = PkDecryption::new();
		let raw = Raw::from_json(to_raw_value(
			&json!({"algorithm":"m.megolm_backup.v1.curve25519-aes-sha2",
			"auth_data":{"public_key":pk.public_key().to_base64(), "signatures":{}}}),
		)?);
		let version = s.key_backups.create_backup(user, &raw).await?;
		let etag = s.key_backups.get_etag(user, &version).await?;
		backups.push((user, pk, version, etag));
	}
	let dir = f.dir.path().join("exports");
	let options = MigrationOptions {
		apply: true,
		compact: false,
		delivery: DeliveryOptions {
			export: Some((&dir, PASSPHRASE)),
			..DeliveryOptions::default()
		},
		..MigrationOptions::default()
	};
	let report = migrate(s, &[room().to_owned()], &options).await?;
	assert_eq!(
		(
			report.delivery.one_time_keys,
			report.delivery.fallback_claims,
			report.delivery.to_device_events
		),
		(1, 2, 5)
	);
	let early = f.stored(&early).await?;
	let late = f.stored(&late).await?;
	assert_ne!(early["content"]["session_id"], late["content"]["session_id"]);
	assert_eq!(early["content"]["sender_key"], late["content"]["sender_key"]);
	for (user, id, account, allowed) in [
		(alice(), otk(), &mut otk_account, vec![&early, &late]),
		(alice(), fallback_device(), &mut fallback, vec![&early, &late]),
		(bob(), fallback_device(), &mut bob_account, vec![&late]),
	] {
		let keys = delivered(s, user, id, account).await?;
		assert_eq!(keys.len(), allowed.len());
		for (key, event) in keys.iter().zip(allowed) {
			assert_eq!(key["content"]["session_id"], event["content"]["session_id"]);
			assert_eq!(key["sender_device"], event["content"]["device_id"]);
		}
	}
	assert_eq!(s.db["onetimekeyid4225_otk"].count().await, 0);
	for (user, pk, version, etag) in backups {
		let expected: Vec<_> = if user == alice() {
			vec![&early, &late]
		} else {
			vec![&late]
		};
		let file = fs::read_to_string(export_path(&dir, user))?;
		let exports = decrypt_room_key_export(&file, PASSPHRASE)?;
		let stored = s
			.key_backups
			.get_room(user, &version, room())
			.await;
		assert_eq!((exports.len(), stored.len()), (expected.len(), expected.len()));
		assert!(s.key_backups.get_etag(user, &version).await? > etag);
		for event in expected {
			let id = event["content"]["session_id"].as_str().unwrap();
			let slot: Value = serde_json::from_str(stored[id].json().get())?;
			assert_eq!(slot["first_message_index"], 0);
			let field = |name: &str| slot["session_data"][name].as_str().unwrap();
			let message =
				Message::from_base64(field("ciphertext"), field("mac"), field("ephemeral"))?;
			let plaintext: Value = serde_json::from_slice(&pk.decrypt(&message)?)?;
			let key = exports
				.iter()
				.find(|key| key.session_id == id)
				.unwrap();
			assert_eq!(plaintext["session_key"], key.session_key.as_str());
			let mut megolm = InboundGroupSession::import(
				&ExportedSessionKey::from_base64(&key.session_key)?,
				SessionConfig::version_1(),
			);
			let message =
				MegolmMessage::from_base64(event["content"]["ciphertext"].as_str().unwrap())?;
			assert_eq!(megolm.decrypt(&message)?.message_index, 0);
		}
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
async fn pending_delayed_sidecar_protects_media_in_another_room() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let bytes = b"shared attachment";
	let image = f.media("scheduled_image", bytes).await?;
	let image_content = json!({"msgtype":"m.image", "body":"image", "url":image});
	f.append(room(), alice(), "m.room.message", None, image_content.clone())
		.await?;
	let sidecar = f
		.media("scheduled_sidecar", &serde_json::to_vec(&image_content)?)
		.await?;
	let content = json!({"msgtype":"m.notice", "body":"sidecar preview", "url":sidecar,
		"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}});
	let delay = f.schedule_message(other(), &content)?;

	let dir = f.dir.path().join("exports");
	let report = migrate(s, &[room().to_owned()], &MigrationOptions {
		apply: true,
		delete_unreferenced_media: true,
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(report.media.retained, std::slice::from_ref(&image));
	let sent = s
		.delayed_events
		.send(&delay, Some(alice()))
		.await?;
	assert_eq!(f.stored(&sent).await?["content"], content);
	assert_eq!(
		s.media
			.get_stored(&OwnedMxcUri::from(image).parts()?)
			.await?
			.content,
		bytes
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
		.contains("no enabled key delivery")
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
	f.message(other(), &"x".repeat(50_000)).await?;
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
