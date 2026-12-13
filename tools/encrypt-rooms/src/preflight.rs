use std::{
	borrow::Cow,
	collections::{BTreeMap, VecDeque},
	pin::pin,
};

use anyhow::{Context, Result, ensure};
use futures::TryStreamExt;
use ruma::{
	CanonicalJsonObject, EventId, OneTimeKeyAlgorithm, OneTimeKeyId, OwnedDeviceId, OwnedRoomId,
	OwnedUserId, RoomId, ServerName, UserId, events::StateEventType,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tuwunel_core::utils::result::NotFound;
use tuwunel_database::{Ignore, Interfix};
use tuwunel_matrix::{Pdu, RawPduId};
use tuwunel_service::Services;
use vodozemac::{Curve25519PublicKey, Ed25519PublicKey, Ed25519Signature};

use crate::{
	crypto::{BACKUP, MEGOLM},
	transform::{Inventory, plaintext},
};

pub(crate) const TIMELINE: &str = "pduid_pdu";
pub(crate) const OUTLIERS: &str = "eventid_outlierpdu";
pub(crate) const ORIGINALS: &str = "eventid_originalpdu";
pub(crate) const PENDING_DELAYS: &str = "delayid_event";
pub(crate) const FINALISED_DELAYS: &str = "delayid_finalised";

#[derive(Serialize, Clone)]
pub struct RoomPreflightReport {
	pub room_id: OwnedRoomId,
	pub federating: bool,
	pub members: BTreeMap<OwnedUserId, MemberReadiness>,
	#[serde(flatten)]
	pub events: Inventory,
	pub search_tokens: usize,
	pub retained_originals: usize,
	pub replaced_media: usize,
	pub inline_mxc_warnings: Vec<String>,
	pub skipped_external_mxcs: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct MemberReadiness {
	pub devices: Vec<DeviceReadiness>,
	pub backup_version: Option<String>,
	#[serde(skip)]
	pub(crate) backup_public_key: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct DeviceReadiness {
	pub device_id: OwnedDeviceId,
	pub one_time_keys: usize,
	pub fallback_key: bool,
	#[serde(skip)]
	pub(crate) curve: Curve25519PublicKey,
	#[serde(skip)]
	pub(crate) ed: Ed25519PublicKey,
	#[serde(skip)]
	pub(crate) otks: VecDeque<PreKey>,
	#[serde(skip)]
	pub(crate) fallback: Option<PreKey>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PreKey {
	pub algorithm: OneTimeKeyAlgorithm,
	pub curve: Curve25519PublicKey,
}

#[derive(Serialize, Clone)]
pub struct PreflightSummary {
	pub rooms: Vec<RoomPreflightReport>,
}

pub(crate) struct Row {
	pub value: Value,
	pub pdu: Pdu,
}

impl Row {
	fn parse(column: &'static str, key: &[u8], bytes: &[u8]) -> Result<Self> {
		let value = json_row(column, bytes)?;
		let pdu: Pdu = serde_json::from_slice(bytes)
			.map_err(|_| anyhow::anyhow!("invalid PDU in {column}"))?;
		ensure!(value["content"].is_object(), "non-object PDU content in {column}");
		if column != TIMELINE {
			ensure!(key == pdu.event_id.as_bytes(), "mismatched event ID in {column}");
		}
		Ok(Self { value, pdu })
	}

	pub(crate) fn check_local(&self, room: &RoomId, server: &ServerName) -> Result<()> {
		let pdu = &self.pdu;
		ensure!(pdu.room_id == room, "timeline room ID mismatch in {room}");
		ensure!(
			pdu.sender.server_name() == server
				&& pdu
					.origin
					.as_deref()
					.is_none_or(|origin| origin == server),
			"remote sender or origin in {room} at {}",
			pdu.event_id
		);
		if self.value["type"] == "m.room.member" {
			let member = UserId::parse(
				pdu.state_key
					.as_deref()
					.context("missing member state key")?,
			)?;
			ensure!(
				member.server_name() == server,
				"remote historical member in {room} at {}",
				pdu.event_id
			);
		}
		Ok(())
	}
}

pub(crate) struct History {
	pub prefix: [u8; 8],
	pub timeline_keys: Vec<Vec<u8>>,
	pub outlier_keys: Vec<Vec<u8>>,
	pub original_keys: Vec<Vec<u8>>,
}

pub(crate) async fn load_row(
	services: &Services,
	column: &'static str,
	key: &[u8],
) -> Result<Row> {
	Row::parse(column, key, &services.db[column].get(key).await?)
}

pub(crate) async fn read_histories(
	services: &Services,
	rooms: &[OwnedRoomId],
) -> Result<BTreeMap<OwnedRoomId, History>> {
	ensure!(!rooms.is_empty(), "select at least one room");
	let mut histories = BTreeMap::new();
	for room in rooms {
		let prefix = services
			.short
			.get_shortroomid(room)
			.await
			.with_context(|| format!("missing short room ID for {room}"))?
			.to_be_bytes();
		let mut scan = pin!(services.db[TIMELINE].raw_keys_prefix(&prefix));
		let mut timeline = Vec::new();
		while let Some(key) = scan.try_next().await? {
			let id = RawPduId::try_from_bytes(key).context("invalid timeline key length")?;
			let count = id.pdu_count();
			ensure!(
				match count {
					| tuwunel_matrix::PduCount::Normal(n) => n <= i64::MAX as u64,
					| tuwunel_matrix::PduCount::Backfilled(n) => n <= 0 && key[8..16] == [0; 8],
				},
				"invalid timeline key count"
			);
			timeline.push((count, key.to_vec()));
		}
		timeline.sort_unstable_by_key(|(count, _)| *count);
		histories.insert(room.clone(), History {
			prefix,
			timeline_keys: timeline.into_iter().map(|(_, key)| key).collect(),
			outlier_keys: Vec::new(),
			original_keys: Vec::new(),
		});
	}
	#[derive(Deserialize)]
	struct Owner<'a> {
		#[serde(borrow)]
		room_id: Option<Cow<'a, str>>,
	}
	for column in [OUTLIERS, ORIGINALS] {
		let mut scan = pin!(services.db[column].raw_scan());
		while let Some((key, bytes)) = scan.try_next().await? {
			let owner: Owner<'_> = serde_json::from_slice(bytes)
				.map_err(|_| anyhow::anyhow!("undecodable JSON in {column}"))?;
			let owner: &RoomId = owner
				.room_id
				.as_deref()
				.context("stored row has no room ID")?
				.try_into()?;
			if let Some(history) = histories.get_mut(owner) {
				let keys = if column == OUTLIERS {
					&mut history.outlier_keys
				} else {
					&mut history.original_keys
				};
				keys.push(key.to_vec());
			}
		}
	}
	Ok(histories)
}

pub(crate) fn json_row(column: &str, bytes: &[u8]) -> Result<Value> {
	serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("undecodable JSON in {column}"))
}

pub(crate) fn room_id(value: &Value) -> Result<&RoomId> {
	Ok(value["room_id"]
		.as_str()
		.context("stored row has no room ID")?
		.try_into()?)
}

pub(crate) async fn joined_members(
	services: &Services,
	room: &RoomId,
) -> Result<Vec<OwnedUserId>> {
	let mut joined: Vec<_> = services
		.state_cache
		.room_members_checked(room)
		.map_ok(UserId::to_owned)
		.try_collect()
		.await?;
	joined.sort_unstable();
	ensure!(
		joined
			.iter()
			.all(|user| user.server_name() == services.globals.server_name()),
		"remote joined member in {room}"
	);
	Ok(joined)
}

pub(crate) async fn validate_rooms(
	services: &Services,
	histories: &BTreeMap<OwnedRoomId, History>,
	allow_federating: bool,
) -> Result<()> {
	for room in histories.keys() {
		let encryption: Value = services
			.state_accessor
			.room_state_get_content(room, &StateEventType::RoomEncryption, "")
			.await
			.map_err(|_| anyhow::anyhow!("missing or invalid m.room.encryption in {room}"))?;
		ensure!(encryption["algorithm"] == MEGOLM, "wrong m.room.encryption algorithm in {room}");
		let server = services.globals.server_name();
		let prefix = (room, Interfix);
		let mut servers =
			pin!(services.db["roomserverids"].keys_prefix::<(Ignore, &ServerName), _>(&prefix));
		while let Some((_, name)) = servers.try_next().await? {
			ensure!(name == server, "remote server recorded in {room}");
		}
		let create: Value = services
			.state_accessor
			.room_state_get_content(room, &StateEventType::RoomCreate, "")
			.await
			.map_err(|_| anyhow::anyhow!("missing or invalid m.room.create in {room}"))?;
		ensure!(
			create["m.federate"] == false || allow_federating,
			"{room} is not explicitly non-federating; use --allow-unfederated-history only \
			 after reviewing the risks"
		);
	}
	validate_delayed_events(services, histories).await
}

pub(crate) async fn validate_delayed_events(
	services: &Services,
	histories: &BTreeMap<OwnedRoomId, History>,
) -> Result<()> {
	for column in [PENDING_DELAYS, FINALISED_DELAYS] {
		let mut delays = pin!(services.db[column].raw_stream());
		while let Some((_, bytes)) = delays.try_next().await? {
			let delay = json_row(column, bytes)?;
			let room = room_id(&delay)?;
			if !histories.contains_key(room) {
				continue;
			}
			ensure!(column != PENDING_DELAYS, "pending delayed event in {room}");
			// The management API still returns the original content after a send.
			ensure!(
				!plaintext(&delay),
				"finalised delayed event retains plaintext in {room}; wait for the record to \
				 expire"
			);
		}
	}
	Ok(())
}

pub(crate) async fn prefix_count(
	services: &Services,
	column: &str,
	prefix: &[u8],
) -> Result<usize> {
	let Ok(map) = services.db.get(column) else {
		return Ok(0);
	};
	Ok(map
		.raw_keys_prefix(prefix)
		.try_fold(0, |n, _| futures::future::ready(Ok(n + 1)))
		.await?)
}

pub(crate) async fn member_readiness(
	services: &Services,
	user: &UserId,
) -> Result<MemberReadiness> {
	let prefix = (user, Interfix);
	let mut device_rows = pin!(
		services.db["userdeviceid_metadata"].keys_prefix::<(Ignore, &ruma::DeviceId), _>(&prefix)
	);
	let mut devices = Vec::new();
	while let Some((_, id)) = device_rows.try_next().await? {
		let Some(raw) = services
			.users
			.get_device_keys(user, id)
			.await
			.present()?
		else {
			continue;
		};
		let value = json_row("keyid_key", raw.json().get().as_bytes())?;
		if value["user_id"] != user.as_str() || value["device_id"] != id.as_str() {
			continue;
		}
		let Some(curve) = value["keys"][format!("curve25519:{id}")]
			.as_str()
			.and_then(|s| Curve25519PublicKey::from_base64(s).ok())
		else {
			continue;
		};
		let Some(ed) = value["keys"][format!("ed25519:{id}")]
			.as_str()
			.and_then(|s| Ed25519PublicKey::from_base64(s).ok())
		else {
			continue;
		};
		let mut device = DeviceReadiness {
			device_id: id.to_owned(),
			curve,
			ed,
			one_time_keys: 0,
			fallback_key: false,
			otks: VecDeque::new(),
			fallback: None,
		};
		let mut invalid_head = Vec::new();
		if let Ok(map) = services.db.get("onetimekeyid4225_otk") {
			let prefix = (user, id, Interfix);
			type Key<'a> = (Ignore, Ignore, u64, &'a OneTimeKeyId);
			let mut otks = pin!(map.stream_prefix::<Key<'_>, &[u8], _>(&prefix));
			while let Some(((.., key_id), value)) = otks.try_next().await? {
				let algorithm = key_id.algorithm();
				if invalid_head.contains(&algorithm) {
					continue;
				}
				let key = json_row("onetimekeyid4225_otk", value)?;
				if let Some(curve) = prekey_curve(&key, user, &device, &algorithm) {
					device.otks.push_back(PreKey { algorithm, curve });
				} else {
					invalid_head.push(algorithm);
				}
			}
		}
		for algorithm in [OneTimeKeyAlgorithm::SignedCurve25519, "curve25519".into()] {
			if let Some(row) = services.db["userdeviceidalgorithm_fallback"]
				.qry(&(user, id, &algorithm))
				.await
				.present()?
			{
				let value = json_row("userdeviceidalgorithm_fallback", &row)?;
				if let Some(curve) = prekey_curve(&value["key"], user, &device, &algorithm) {
					device.fallback = Some(PreKey { algorithm, curve });
					break;
				}
			}
		}
		device.one_time_keys = device.otks.len();
		device.fallback_key = device.fallback.is_some();
		devices.push(device);
	}
	let mut member = MemberReadiness {
		devices,
		backup_version: None,
		backup_public_key: None,
	};
	if let Some((version, raw)) = services
		.key_backups
		.get_latest_backup(user)
		.await
		.present()?
	{
		let value = json_row("backupid_algorithm", raw.json().get().as_bytes())?;
		if value["algorithm"] == BACKUP
			&& let Some(public) = value["auth_data"]["public_key"].as_str()
			&& Curve25519PublicKey::from_base64(public).is_ok()
		{
			services
				.key_backups
				.get_etag(user, &version)
				.await?;
			member.backup_version = Some(version);
			member.backup_public_key = Some(public.to_owned());
		}
	}
	Ok(member)
}

pub(crate) fn prekey_curve(
	value: &Value,
	user: &UserId,
	device: &DeviceReadiness,
	algorithm: &OneTimeKeyAlgorithm,
) -> Option<Curve25519PublicKey> {
	let key = match algorithm {
		| a if a == &OneTimeKeyAlgorithm::from("curve25519") => value.as_str()?,
		| OneTimeKeyAlgorithm::SignedCurve25519 => {
			let signature = value["signatures"][user.as_str()]
				[format!("ed25519:{}", device.device_id)]
			.as_str()?;
			let signature = Ed25519Signature::from_base64(signature).ok()?;
			let mut object: CanonicalJsonObject = serde_json::from_value(value.clone()).ok()?;
			object.remove("signatures");
			object.remove("unsigned");
			device
				.ed
				.verify(&serde_json::to_vec(&object).ok()?, &signature)
				.ok()?;
			value["key"].as_str()?
		},
		| _ => return None,
	};
	Curve25519PublicKey::from_base64(key).ok()
}

pub(crate) fn event_id(value: &Value) -> Result<&EventId> {
	Ok(value
		.as_str()
		.context("missing event ID")?
		.try_into()?)
}
