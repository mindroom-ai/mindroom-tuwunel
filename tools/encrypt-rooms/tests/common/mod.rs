//! Shared RocksDB fixture for the migration integration tests.

#![allow(dead_code)] // Each integration-test binary uses a different subset.

use std::{fs, path::Path, process::Command, sync::Arc};

use anyhow::Result;
use ruma::{EventId, OwnedEventId, OwnedMxcUri, RoomId, UserId, room_id, user_id};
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
use tuwunel_encrypt_rooms::delivery::DeliveryOptions;
use tuwunel_matrix::PduBuilder;
use tuwunel_service::{
	Services,
	delayed_events::{DelayId, Event},
};

pub fn alice() -> &'static UserId { user_id!("@alice:example.com") }
pub fn bob() -> &'static UserId { user_id!("@bob:example.com") }
pub fn room() -> &'static RoomId { room_id!("!room:example.com") }
pub fn other() -> &'static RoomId { room_id!("!other:example.com") }

pub const PASSPHRASE: &str = "example test passphrase";

pub struct Fixture {
	pub dir: TempDir,
	pub services: Arc<Services>,
}

impl Fixture {
	pub async fn new() -> Result<Self> { Self::with_media_replica(false).await }

	pub async fn with_media_replica(replica: bool) -> Result<Self> {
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

	pub async fn append(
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

	pub async fn room(&self, room: &RoomId, federate: bool) -> Result<()> {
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

	pub async fn join(&self, room: &RoomId, user: &UserId) -> Result<()> {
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

	pub async fn encryption(&self, room: &RoomId, algorithm: &str) -> Result<OwnedEventId> {
		self.append(room, alice(), "m.room.encryption", Some(""), json!({"algorithm":algorithm}))
			.await
	}

	pub async fn message(&self, room: &RoomId, body: &str) -> Result<OwnedEventId> {
		self.append(
			room,
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.text", "body":body}),
		)
		.await
	}

	pub fn schedule_message(&self, room: &RoomId, content: &Value) -> Result<DelayId> {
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

	pub async fn media(&self, id: &str, bytes: &[u8]) -> Result<String> {
		let uri = OwnedMxcUri::from(format!("mxc://example.com/{id}"));
		self.services
			.media
			.create(&uri.parts()?, Some(alice()), None, Some("text/plain"), bytes)
			.await?;
		Ok(uri.to_string())
	}

	pub async fn stored(&self, id: &EventId) -> Result<Value> {
		Ok(serde_json::to_value(self.services.timeline.get_pdu_json(id).await?)?)
	}

	pub async fn patch(&self, id: &EventId, value: &Value) -> Result<()> {
		let key = self.services.db["eventid_pduid"].get(id).await?;
		self.services.db["pduid_pdu"].insert(key.as_ref(), serde_json::to_vec(value)?);
		Ok(())
	}

	pub fn cli(&self, command: &str) -> Result<Command> {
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

pub fn exports(dir: &Path) -> DeliveryOptions<'_> {
	DeliveryOptions {
		to_device: false,
		key_backup: false,
		export: Some((dir, PASSPHRASE)),
	}
}
