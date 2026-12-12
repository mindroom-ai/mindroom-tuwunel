use std::{
	collections::{BTreeMap, BTreeSet},
	fs::{self, DirBuilder, OpenOptions},
	io::Write,
	os::unix::fs::{DirBuilderExt, OpenOptionsExt},
	path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::stream;
use ruma::{
	OwnedDeviceId, OwnedRoomId, OwnedUserId, UserId, api::client::backup::KeyBackupData,
	serde::Raw,
};
use serde::Serialize;
use serde_json::Value;
use tuwunel_service::Services;
use vodozemac::olm::{Session, SessionConfig};

use crate::{
	crypto::{
		ExportedKeyEntry, encrypt_backup_session, encrypt_olm_room_key, encrypt_room_key_export,
		validate_export_passphrase,
	},
	preflight::{DeviceReadiness, MemberReadiness, PreKey, json_row, prekey_curve},
	transform::{ENCRYPTED, RoomMigrationResult},
};

pub struct DeliveryOptions<'a> {
	pub to_device: bool,
	pub key_backup: bool,
	pub export: Option<(&'a Path, &'a str)>,
}

impl Default for DeliveryOptions<'_> {
	fn default() -> Self {
		Self {
			to_device: true,
			key_backup: true,
			export: None,
		}
	}
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct DeliveryReport {
	pub to_device_events: usize,
	pub one_time_keys: usize,
	pub fallback_claims: usize,
	pub backup_keys: usize,
	pub export_files: usize,
}

struct Claim<'a> {
	user: &'a UserId,
	device: &'a DeviceReadiness,
	key: PreKey,
	fallback: bool,
}

type Target<'a> = (&'a UserId, &'a ruma::DeviceId);
type QueueEntry<'a> = (&'a UserId, Target<'a>, Value);
type BackupEntry<'a> = (&'a ruma::RoomId, &'a str, Raw<KeyBackupData>);

#[derive(Default)]
pub(crate) struct DeliveryPlan<'a> {
	claims: Vec<Claim<'a>>,
	messages: Vec<QueueEntry<'a>>,
	backups: BTreeMap<(&'a UserId, &'a str), Vec<BackupEntry<'a>>>,
	exports: BTreeMap<PathBuf, String>,
	pub report: DeliveryReport,
}

pub fn export_path(dir: &Path, user: &UserId) -> PathBuf {
	dir.join(format!("{}.megolm", URL_SAFE_NO_PAD.encode(user.as_bytes())))
}

pub(crate) fn plan_delivery<'a>(
	rooms: &'a [RoomMigrationResult],
	readiness: &'a BTreeMap<OwnedUserId, MemberReadiness>,
	opts: &DeliveryOptions<'_>,
) -> Result<DeliveryPlan<'a>> {
	if let Some((_, passphrase)) = opts.export {
		validate_export_passphrase(passphrase)?;
	}
	let mut plan = DeliveryPlan::default();
	let mut used = BTreeMap::<Target<'_>, usize>::new();
	let mut exports = BTreeMap::<&UserId, Vec<ExportedKeyEntry>>::new();
	let mut olm =
		BTreeMap::<(&OwnedRoomId, &OwnedUserId, &UserId, &OwnedDeviceId), Option<Session>>::new();
	for room in rooms {
		for group in &room.sessions {
			let key = &group.session;
			for user in &group.recipients {
				let member = &readiness[user];
				let mut reachable = opts.export.is_some();
				if opts.export.is_some() {
					exports
						.entry(user)
						.or_default()
						.push(key.export());
				}
				if opts.key_backup
					&& let (Some(version), Some(public)) =
						(&member.backup_version, &member.backup_public_key)
				{
					let raw = Raw::from_json(serde_json::value::to_raw_value(
						&encrypt_backup_session(public, key)?,
					)?);
					plan.backups
						.entry((user, version))
						.or_default()
						.push((&room.room_id, &key.session_id, raw));
					plan.report.backup_keys += 1;
					reachable = true;
				}
				if opts.to_device {
					for device in &member.devices {
						let target = (user.as_ref(), device.device_id.as_ref());
						let identity = &room.identities[&key.sender];
						let slot =
							olm.entry((&room.room_id, &key.sender, user, &device.device_id));
						let session = match slot {
							| std::collections::btree_map::Entry::Occupied(entry) =>
								entry.into_mut(),
							| std::collections::btree_map::Entry::Vacant(entry) => {
								let used = used.entry(target).or_default();
								let claimed = if let Some(otk) = device.otks.get(*used) {
									*used += 1;
									Some((otk, false))
								} else {
									device.fallback.as_ref().map(|key| (key, true))
								};
								let session = if let Some((key, fallback)) = claimed {
									let session = identity.account.create_outbound_session(
										SessionConfig::version_1(),
										device.curve,
										key.curve,
									)?;
									plan.claims.push(Claim {
										user,
										device,
										key: key.clone(),
										fallback,
									});
									plan.report.one_time_keys += usize::from(!fallback);
									plan.report.fallback_claims += usize::from(fallback);
									Some(session)
								} else {
									None
								};
								entry.insert(session)
							},
						};
						if let Some(session) = session {
							let envelope = encrypt_olm_room_key(
								session,
								&key.sender,
								&key.ed25519_key,
								user,
								&device.ed.to_base64(),
								&device.curve.to_base64(),
								key,
							)?;
							plan.messages
								.push((&key.sender, target, envelope));
							plan.report.to_device_events += 1;
							reachable = true;
						}
					}
				}
				ensure!(
					reachable,
					"no enabled delivery path for {user} in {} (possibly not enough one-time \
					 keys); supply --export-keys-dir",
					room.room_id
				);
			}
		}
	}
	if let Some((dir, passphrase)) = opts.export {
		for (user, entries) in exports {
			let path = export_path(dir, user);
			ensure!(
				path.symlink_metadata()
					.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
				"export file already exists for {user}"
			);
			let ciphertext = encrypt_room_key_export(&entries, passphrase, 100_000)?;
			plan.exports.insert(path, ciphertext);
			plan.report.export_files += 1;
		}
	}
	Ok(plan)
}

fn create_export_dir(dir: &Path) -> Result<()> {
	if dir.is_dir() {
		return Ok(());
	}
	let parent = dir
		.parent()
		.context("missing export directory ancestor")?;
	let parent = if parent.as_os_str().is_empty() {
		Path::new(".")
	} else {
		parent
	};
	create_export_dir(parent)?;
	DirBuilder::new().mode(0o700).create(dir)?;
	// Persist the newly created directory's entry, not just its contents.
	fs::File::open(parent)?.sync_all()?;
	Ok(())
}

/// Commit delivery before exposing ciphertext PDUs. The caller holds exclusive
/// access to the offline database from planning through commit.
pub(crate) async fn deliver_keys(
	services: &Services,
	plan: DeliveryPlan<'_>,
	touched: &mut BTreeSet<&'static str>,
) -> Result<()> {
	for (path, export) in plan.exports {
		let dir = path
			.parent()
			.filter(|dir| !dir.as_os_str().is_empty())
			.unwrap_or(Path::new("."));
		create_export_dir(dir).context("creating durable export directory")?;
		let mut file = OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(&path)?;
		file.write_all(export.as_bytes())?;
		file.sync_all()?;
		fs::File::open(dir)?.sync_all()?;
	}
	for claim in plan.claims {
		let id = &claim.device.device_id;
		let algorithm = &claim.key.algorithm;
		let (key_id, raw) = if claim.fallback {
			touched.insert("userdeviceidalgorithm_fallback");
			services
				.users
				.take_fallback_key(claim.user, id, algorithm)
				.await?
		} else {
			touched.extend(["global", "onetimekeyid4225_otk", "userid_lastonetimekeyupdate"]);
			services
				.users
				.take_one_time_key(claim.user, id, algorithm)
				.await?
		};
		let key = json_row("claimed pre-key", raw.json().get().as_bytes())?;
		ensure!(
			key_id.algorithm() == *algorithm
				&& prekey_curve(&key, claim.user, claim.device, algorithm)
					== Some(claim.key.curve),
			"key inventory changed during offline migration"
		);
	}
	for (sender, (user, device), content) in plan.messages {
		services
			.users
			.add_to_device_event(sender, user, device, ENCRYPTED, &content);
		touched.extend(["global", "todeviceid_events"]);
	}
	for ((user, version), entries) in plan.backups {
		services
			.key_backups
			.add_keys(
				user,
				version,
				stream::iter(
					entries
						.iter()
						.map(|(room, id, raw)| (*room, *id, raw)),
				),
			)
			.await?;
		touched.extend(["global", "backupkeyid_backup", "backupid_etag"]);
	}
	Ok(())
}
