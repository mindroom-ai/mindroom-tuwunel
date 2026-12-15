mod common;

use std::{fs, process::Command};

use anyhow::Result;
use common::{Fixture, PASSPHRASE, alice, bob, exports, room};
use futures::StreamExt;
use ruma::{DeviceId, UserId, device_id, serde::Raw};
use serde_json::{Value, json, value::to_raw_value};
use tuwunel_encrypt_rooms::{
	MigrationOptions,
	crypto::{MEGOLM, decrypt_room_key_export},
	delivery::{DeliveryOptions, export_path},
	migrate, run_preflight,
};
use tuwunel_service::Services;
use vodozemac::{
	Curve25519PublicKey,
	megolm::{ExportedSessionKey, InboundGroupSession, MegolmMessage, SessionConfig},
	olm::{Account, OlmMessage, Session},
	pk_encryption::{Message, PkDecryption},
};

fn otk() -> &'static DeviceId { device_id!("ONE_TIME") }
fn fallback_device() -> &'static DeviceId { device_id!("FALLBACK") }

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
async fn device_less_member_outside_history_does_not_require_exports() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	let rooms = [room().to_owned()];
	f.room(room(), false).await?; // history_visibility = joined
	let early = f.message(room(), "before Bob joined").await?;
	f.join(room(), bob()).await?;
	f.encryption(room(), MEGOLM).await?;
	let mut alice_device = add_device(s, alice(), otk(), false).await?;
	let mut opts = MigrationOptions {
		compact: false,
		..MigrationOptions::default()
	};

	let summary = run_preflight(s, &rooms, &opts).await?;
	let bob_readiness = &summary.rooms[0].members[bob()];
	assert!(bob_readiness.devices.is_empty() && bob_readiness.backup_version.is_none());
	assert_eq!(summary.rooms[0].events.encrypted_events, 1);

	opts.apply = true;
	let report = migrate(s, &rooms, &opts).await?;
	assert_eq!(report.delivery.export_files, 0);
	assert_eq!(report.delivery.to_device_events, 1);
	let keys = delivered(s, alice(), otk(), &mut alice_device).await?;
	assert_eq!(keys.len(), 1);
	assert_eq!(
		keys[0]["content"]["session_id"],
		f.stored(&early).await?["content"]["session_id"]
	);
	Ok(())
}

#[tokio::test]
async fn device_less_history_recipient_requires_exports() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	let rooms = [room().to_owned()];
	f.room(room(), false).await?; // history_visibility = joined
	f.join(room(), bob()).await?;
	let message = f.message(room(), "after Bob joined").await?;
	f.encryption(room(), MEGOLM).await?;
	add_device(s, alice(), otk(), false).await?;
	let original = f.stored(&message).await?;
	let mut opts = MigrationOptions {
		compact: false,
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
		let message = err.to_string();
		assert!(
			message.contains(bob().as_str()) && message.contains("--export-keys-dir"),
			"{err:#}"
		);
	}
	assert_eq!(f.stored(&message).await?, original);
	assert_eq!(s.db["onetimekeyid4225_otk"].count().await, 1);
	assert_eq!(s.db["todeviceid_events"].count().await, 0);
	Ok(())
}

#[tokio::test]
async fn matrix_nio_imports_exported_room_keys() -> Result<()> {
	let Some(python) = std::env::var_os("MATRIX_NIO_PYTHON") else {
		return Ok(());
	};
	let f = Fixture::new().await?;
	f.room(room(), false).await?;
	f.message(room(), "message with an exported key")
		.await?;
	f.encryption(room(), MEGOLM).await?;
	let dir = f.dir.path().join("exports");
	migrate(&f.services, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	let pass = f.dir.path().join("passphrase.txt");
	fs::write(&pass, PASSPHRASE)?;
	let result = Command::new(python)
		.arg("tests/import_nio.py")
		.arg(export_path(&dir, alice()))
		.arg(pass)
		.status()?;
	assert!(result.success(), "matrix-nio import exited with {result}");
	Ok(())
}
