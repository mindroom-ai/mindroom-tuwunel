use std::collections::BTreeMap;

use aes::Aes256;
use anyhow::{Context, Result, ensure};
use base64::{
	Engine,
	engine::general_purpose::{STANDARD_NO_PAD as B64, URL_SAFE_NO_PAD as URL64},
};
use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use ruma::{OwnedDeviceId, OwnedRoomId, OwnedUserId, RoomId, UserId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256, Sha512};
use vodozemac::{
	Curve25519PublicKey,
	megolm::{GroupSession, InboundGroupSession, SessionConfig},
	olm::{Account, Session},
	pk_encryption::PkEncryption,
};
use zeroize::Zeroizing;

pub const MEGOLM: &str = "m.megolm.v1.aes-sha2";
pub const OLM: &str = "m.olm.v1.curve25519-aes-sha2";
pub const BACKUP: &str = "m.megolm_backup.v1.curve25519-aes-sha2";
const HEADER: &str = "-----BEGIN MEGOLM SESSION DATA-----";
const FOOTER: &str = "-----END MEGOLM SESSION DATA-----";
const MAX_ROUNDS: u32 = 10_000_000;
type AesCtr = ctr::Ctr128BE<Aes256>;
type Auth = Hmac<Sha256>;

#[derive(Serialize, Deserialize, Clone)]
pub struct JwkKey {
	pub kty: String,
	pub alg: String,
	pub key_ops: Vec<String>,
	pub ext: bool,
	pub k: Zeroizing<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct EncryptedAttachment {
	pub v: String,
	pub url: String,
	pub key: JwkKey,
	pub iv: String,
	pub hashes: BTreeMap<String, String>,
}

pub fn encrypt_media_bytes(plaintext: &[u8], new_mxc: &str) -> (Vec<u8>, EncryptedAttachment) {
	let (key, iv) = media_key_iv();
	encrypt_media_bytes_with_key_iv(plaintext, new_mxc, &key, &iv)
}

pub(crate) fn media_key_iv() -> (Zeroizing<[u8; 32]>, [u8; 16]) {
	let key = Zeroizing::new(rand::random::<[u8; 32]>());
	let mut iv = [0; 16];
	iv[..8].copy_from_slice(&rand::random::<[u8; 8]>());
	(key, iv)
}

pub(crate) fn encrypt_media_bytes_with_key_iv(
	plaintext: &[u8],
	new_mxc: &str,
	key: &[u8; 32],
	iv: &[u8; 16],
) -> (Vec<u8>, EncryptedAttachment) {
	let mut ciphertext = plaintext.to_vec();
	AesCtr::new(key.into(), iv.into()).apply_keystream(&mut ciphertext);
	let file = EncryptedAttachment {
		v: "v2".into(),
		url: new_mxc.into(),
		iv: B64.encode(iv),
		key: JwkKey {
			kty: "oct".into(),
			alg: "A256CTR".into(),
			key_ops: vec!["encrypt".into(), "decrypt".into()],
			ext: true,
			k: Zeroizing::new(URL64.encode(key.as_slice())),
		},
		hashes: BTreeMap::from([("sha256".into(), B64.encode(Sha256::digest(&ciphertext)))]),
	};
	(ciphertext, file)
}

pub fn decrypt_media_bytes(ciphertext: &[u8], file: &EncryptedAttachment) -> Result<Vec<u8>> {
	ensure!(
		file.v == "v2" && file.key.kty == "oct" && file.key.alg == "A256CTR",
		"unsupported encrypted attachment"
	);
	ensure!(
		file.hashes.get("sha256") == Some(&B64.encode(Sha256::digest(ciphertext))),
		"attachment hash mismatch"
	);
	let key = Zeroizing::new(URL64.decode(file.key.k.as_bytes())?);
	let iv = B64.decode(&file.iv)?;
	let mut plaintext = ciphertext.to_vec();
	AesCtr::new_from_slices(&key, &iv)
		.context("invalid attachment key or IV length")?
		.apply_keystream(&mut plaintext);
	Ok(plaintext)
}

pub struct MigrationIdentity {
	pub account: Account,
	pub device_id: OwnedDeviceId,
}

impl MigrationIdentity {
	pub fn new(device_id: OwnedDeviceId) -> Self { Self { account: Account::new(), device_id } }
}

pub struct MigrationSession {
	pub room_id: OwnedRoomId,
	pub sender: OwnedUserId,
	pub device_id: OwnedDeviceId,
	pub sender_key: String,
	pub ed25519_key: String,
	pub session_id: String,
	pub session_key: Zeroizing<String>,
	pub exported_session_key: Zeroizing<String>,
	pub outbound: GroupSession,
}

impl MigrationSession {
	pub fn new(room_id: &RoomId, sender: &UserId, identity: &MigrationIdentity) -> Self {
		let outbound = GroupSession::new(SessionConfig::version_1());
		let keys = identity.account.identity_keys();
		let signed_key = outbound.session_key();
		let inbound = InboundGroupSession::new(&signed_key, SessionConfig::version_1());
		Self {
			room_id: room_id.to_owned(),
			sender: sender.to_owned(),
			device_id: identity.device_id.clone(),
			sender_key: keys.curve25519.to_base64(),
			ed25519_key: keys.ed25519.to_base64(),
			session_id: outbound.session_id(),
			session_key: Zeroizing::new(signed_key.to_base64()),
			exported_session_key: Zeroizing::new(
				inbound.export_at_first_known_index().to_base64(),
			),
			outbound,
		}
	}

	pub fn export(&self) -> ExportedKeyEntry {
		ExportedKeyEntry {
			algorithm: MEGOLM.into(),
			room_id: self.room_id.clone(),
			session_id: self.session_id.clone(),
			sender_key: self.sender_key.clone(),
			session_key: self.exported_session_key.clone(),
			sender_claimed_keys: BTreeMap::from([("ed25519".into(), self.ed25519_key.clone())]),
			forwarding_curve25519_key_chain: Vec::new(),
		}
	}
}

#[derive(Serialize, Deserialize)]
pub struct ExportedKeyEntry {
	pub algorithm: String,
	pub room_id: OwnedRoomId,
	pub session_id: String,
	pub sender_key: String,
	pub session_key: Zeroizing<String>,
	pub sender_claimed_keys: BTreeMap<String, String>,
	pub forwarding_curve25519_key_chain: Vec<String>,
}

pub fn encrypt_backup_session(public_key: &str, session: &MigrationSession) -> Result<Value> {
	// Backups omit the room/session identifiers contained in a file export.
	#[derive(Serialize)]
	struct Backup<'a> {
		algorithm: &'a str,
		sender_key: &'a str,
		session_key: &'a str,
		sender_claimed_keys: BTreeMap<&'a str, &'a str>,
		forwarding_curve25519_key_chain: [&'a str; 0],
	}
	let plaintext = Zeroizing::new(serde_json::to_vec(&Backup {
		algorithm: MEGOLM,
		sender_key: &session.sender_key,
		session_key: &session.exported_session_key,
		sender_claimed_keys: BTreeMap::from([("ed25519", session.ed25519_key.as_str())]),
		forwarding_curve25519_key_chain: [],
	})?);
	let message = PkEncryption::from_key(Curve25519PublicKey::from_base64(public_key)?)
		.encrypt(&plaintext)?;
	Ok(json!({"first_message_index": 0, "forwarded_count": 0, "is_verified": false,
		"session_data": {"ciphertext": B64.encode(message.ciphertext), "mac": B64.encode(message.mac),
			"ephemeral": message.ephemeral_key.to_base64()}}))
}

pub fn encrypt_olm_room_key(
	olm: &mut Session,
	recipient: &UserId,
	recipient_ed25519: &str,
	recipient_curve25519: &str,
	session: &MigrationSession,
) -> Result<Value> {
	#[derive(Serialize)]
	struct Key<'a> {
		algorithm: &'a str,
		room_id: &'a RoomId,
		session_id: &'a str,
		session_key: &'a str,
	}
	#[derive(Serialize)]
	struct Payload<'a> {
		sender: &'a UserId,
		sender_device: &'a ruma::DeviceId,
		recipient: &'a UserId,
		keys: BTreeMap<&'a str, &'a str>,
		recipient_keys: BTreeMap<&'a str, &'a str>,
		#[serde(rename = "type")]
		kind: &'a str,
		content: Key<'a>,
	}
	let plaintext = Zeroizing::new(serde_json::to_vec(&Payload {
		sender: &session.sender,
		sender_device: &session.device_id,
		recipient,
		keys: BTreeMap::from([("ed25519", session.ed25519_key.as_str())]),
		recipient_keys: BTreeMap::from([("ed25519", recipient_ed25519)]),
		kind: "m.room_key",
		content: Key {
			algorithm: MEGOLM,
			room_id: &session.room_id,
			session_id: &session.session_id,
			session_key: &session.session_key,
		},
	})?);
	Ok(json!({"algorithm": OLM, "sender_key": session.sender_key,
		"ciphertext": {recipient_curve25519: olm.encrypt(&*plaintext)?}}))
}

fn derive(passphrase: &str, salt: &[u8], rounds: u32) -> Result<Zeroizing<[u8; 64]>> {
	ensure!((1..=MAX_ROUNDS).contains(&rounds), "invalid export iteration count");
	let mut key = Zeroizing::new([0; 64]);
	pbkdf2_hmac::<Sha512>(passphrase.as_bytes(), salt, rounds, &mut *key);
	Ok(key)
}

pub(crate) fn validate_export_passphrase(passphrase: &str) -> Result<()> {
	ensure!(!passphrase.is_empty(), "empty export passphrase");
	// matrix-nio encodes string passphrases as Latin-1, not UTF-8.
	ensure!(
		passphrase.is_ascii(),
		"export passphrase must be ASCII for client compatibility"
	);
	Ok(())
}

pub fn encrypt_room_key_export(
	sessions: &[ExportedKeyEntry],
	passphrase: &str,
	rounds: u32,
) -> Result<String> {
	validate_export_passphrase(passphrase)?;
	let salt = rand::random::<[u8; 16]>();
	let mut iv = rand::random::<[u8; 16]>();
	iv[8] &= 0x7F;
	let key = derive(passphrase, &salt, rounds)?;
	let mut payload = Zeroizing::new(serde_json::to_vec(sessions)?);
	AesCtr::new_from_slices(&key[..32], &iv)?.apply_keystream(&mut payload);
	let mut bytes = vec![1];
	bytes.extend(salt);
	bytes.extend(iv);
	bytes.extend(rounds.to_be_bytes());
	bytes.extend_from_slice(&payload);
	let mut mac = Auth::new_from_slice(&key[32..])?;
	mac.update(&bytes);
	bytes.extend(mac.finalize().into_bytes());
	Ok(format!("{HEADER}\n{}\n{FOOTER}\n", B64.encode(bytes)))
}

pub fn decrypt_room_key_export(armored: &str, passphrase: &str) -> Result<Vec<ExportedKeyEntry>> {
	let data = armored
		.trim()
		.strip_prefix(HEADER)
		.and_then(|s| s.strip_suffix(FOOTER))
		.context("invalid export armor")?;
	let mut bytes = Zeroizing::new(
		B64.decode(
			data.split_whitespace()
				.collect::<String>()
				.trim_end_matches('='),
		)?,
	);
	ensure!(bytes.len() >= 69 && bytes[0] == 1, "invalid export header");
	let (body, tag) = bytes.split_at(bytes.len() - 32);
	let key = derive(passphrase, &body[1..17], u32::from_be_bytes(body[33..37].try_into()?))?;
	let mut mac = Auth::new_from_slice(&key[32..])?;
	mac.update(body);
	mac.verify_slice(tag)
		.context("export authentication failed")?;
	let mut cipher = AesCtr::new_from_slices(&key[..32], &body[17..33])?;
	let end = body.len();
	cipher.apply_keystream(&mut bytes[37..end]);
	serde_json::from_slice(&bytes[37..end]).context("invalid room key export entries")
}

#[cfg(test)]
mod tests {
	use ruma::{device_id, room_id, user_id};
	use vodozemac::{
		megolm::{ExportedSessionKey, SessionKey},
		olm::OlmMessage,
		pk_encryption::{Message, PkDecryption},
	};

	use super::*;

	fn session(identity: &MigrationIdentity) -> MigrationSession {
		MigrationSession::new(
			room_id!("!room:example.com"),
			user_id!("@alice:example.com"),
			identity,
		)
	}

	#[test]
	fn media_roundtrip_and_tamper_detection() -> Result<()> {
		let (mut bytes, file) =
			encrypt_media_bytes(b"attachment", "mxc://example.com/attachment");
		assert_eq!(file.v, "v2");
		assert_eq!(file.key.k.len(), 43);
		assert_eq!(&B64.decode(&file.iv)?[8..], &[0; 8]);
		assert_eq!(file.hashes["sha256"].len(), 43);
		assert_eq!(decrypt_media_bytes(&bytes, &file)?, b"attachment");
		bytes[0] ^= 1;
		assert!(decrypt_media_bytes(&bytes, &file).is_err());
		Ok(())
	}

	#[test]
	fn pk_backup_roundtrip() -> Result<()> {
		let mut session = session(&MigrationIdentity::new(device_id!("MIGRATE_12345678").into()));
		let encrypted = session.outbound.encrypt(b"first");
		let pk = PkDecryption::new();
		let backup = encrypt_backup_session(&pk.public_key().to_base64(), &session)?;
		let data = &backup["session_data"];
		let field = |name: &str| data[name].as_str().unwrap();
		let ciphertext =
			Message::from_base64(field("ciphertext"), field("mac"), field("ephemeral"))?;
		let plaintext: Value = serde_json::from_slice(&pk.decrypt(&ciphertext)?)?;
		let key = ExportedSessionKey::from_base64(plaintext["session_key"].as_str().unwrap())?;
		let mut inbound = InboundGroupSession::import(&key, SessionConfig::version_1());
		assert_eq!(inbound.decrypt(&encrypted)?.plaintext, b"first");
		Ok(())
	}

	#[test]
	fn room_key_export_authentication() -> Result<()> {
		let session = session(&MigrationIdentity::new(device_id!("MIGRATE_12345678").into()));
		let armored = encrypt_room_key_export(&[session.export()], "example passphrase", 100)?;
		let keys = decrypt_room_key_export(&armored, "example passphrase")?;
		assert_eq!(keys[0].session_key.as_str(), session.exported_session_key.as_str());
		assert!(decrypt_room_key_export(&armored, "wrong passphrase").is_err());
		let mut bytes = B64.decode(armored.lines().nth(1).unwrap())?;
		*bytes.last_mut().unwrap() ^= 1;
		let tampered = format!("{HEADER}\n{}\n{FOOTER}", B64.encode(bytes));
		assert!(decrypt_room_key_export(&tampered, "example passphrase").is_err());
		Ok(())
	}

	#[test]
	fn room_key_export_rejects_passphrases_incompatible_with_nio() {
		for passphrase in ["café", "example 🌱"] {
			let err = encrypt_room_key_export(&[], passphrase, 100).unwrap_err();
			assert!(err.to_string().contains("must be ASCII"));
		}
	}

	#[test]
	fn olm_room_key_delivery_roundtrip() -> Result<()> {
		let identity = MigrationIdentity::new(device_id!("MIGRATE_12345678").into());
		let mut recipient = Account::new();
		recipient.generate_one_time_keys(1);
		let otk = *recipient.one_time_keys().values().next().unwrap();
		let mut outbound = identity.account.create_outbound_session(
			vodozemac::olm::SessionConfig::version_1(),
			recipient.curve25519_key(),
			otk,
		)?;
		let mut inbound: Option<Session> = None;
		for _ in 0..2 {
			let mut session = session(&identity);
			let key = recipient.curve25519_key().to_base64();
			let envelope = encrypt_olm_room_key(
				&mut outbound,
				user_id!("@bob:example.com"),
				&recipient.ed25519_key().to_base64(),
				&key,
				&session,
			)?;
			let message = serde_json::from_value(envelope["ciphertext"][key].clone())?;
			let plaintext = match inbound.as_mut() {
				| Some(olm) => olm.decrypt(&message)?,
				| None => {
					let OlmMessage::PreKey(prekey) = &message else {
						panic!("expected pre-key message")
					};
					let created = recipient.create_inbound_session(
						vodozemac::olm::SessionConfig::version_1(),
						identity.account.curve25519_key(),
						prekey,
					)?;
					inbound = Some(created.session);
					created.plaintext
				},
			};
			let plaintext: Value = serde_json::from_slice(&plaintext)?;
			assert_eq!(plaintext["sender"], session.sender.as_str());
			assert_eq!(plaintext["sender_device"], session.device_id.as_str());
			let key = SessionKey::from_base64(
				plaintext["content"]["session_key"]
					.as_str()
					.unwrap(),
			)?;
			let mut megolm = InboundGroupSession::new(&key, SessionConfig::version_1());
			assert_eq!(
				megolm
					.decrypt(&session.outbound.encrypt(b"history"))?
					.plaintext,
				b"history"
			);
		}
		Ok(())
	}
}
