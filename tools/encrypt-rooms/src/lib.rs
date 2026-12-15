//! Offline encryption of explicitly selected Tuwunel room histories.

use std::{
	collections::{BTreeMap, BTreeSet},
	path::Path,
	sync::Arc,
};

use anyhow::{Result, ensure};
use figment::{Figment, Profile, Provider, providers::Format};
use ruma::OwnedRoomId;
use serde::Serialize;
use tokio::runtime::Handle;
use tuwunel_core::{
	Server,
	config::{Config, Sources, StorageProvider},
	log::{LogLevelReloadHandles, Logging, capture::State},
	metrics::Metrics,
};
use tuwunel_service::Services;

pub mod crypto;
pub mod delivery;
pub mod media;
pub mod preflight;
mod scrub;
pub mod transform;
pub mod verify;

use delivery::{DeliveryOptions, DeliveryReport, deliver_keys, plan_delivery};
use media::{
	MediaDeleteReport, Overlay, delete_unreferenced_media, inventory_removed_media,
	plan_deletions,
};
use preflight::{
	History, MemberReadiness, ORIGINALS, OUTLIERS, PreflightSummary, RoomPreflightReport,
	joined_members, member_readiness, prefix_count, read_histories, validate_rooms,
};
use transform::{RoomMigrationResult, transform_room};

// Match Tuwunel's TOML format without figment's additional older TOML stack.
struct Toml;

impl Format for Toml {
	type Error = toml::de::Error;

	const NAME: &'static str = "TOML";

	fn from_str<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Self::Error> {
		toml::from_str(text)
	}
}

/// Opens the existing database and builds services without starting workers.
pub async fn open_offline(path: &Path, apply: bool) -> Result<Arc<Services>> {
	let sources = Sources {
		paths: vec![path.to_path_buf()],
		..Sources::default()
	};
	ensure!(path.is_file(), "configuration file does not exist");
	// Read exactly the operator-selected file; runtime environment overlays
	// must not redirect an offline migration to a different database.
	let toml = Toml::file(path);
	let data = toml
		.data()
		.map_err(|_| anyhow::anyhow!("invalid Tuwunel TOML configuration"))?;
	let global = data
		.get(&Profile::Default)
		.is_some_and(|values| values.contains_key("global"));
	let file = if global {
		toml.nested()
	} else {
		toml.profile(Profile::new("global"))
	};
	let mut config = Config::new(&Figment::new().merge(Config::normalize(file)?))?;
	ensure!(
		!config.rocksdb.repair
			&& config.database_restore_backup.is_none()
			&& config.test.is_empty(),
		"repair, restore, and test directives are not supported offline"
	);
	ensure!(
		config.database_path.join("CURRENT").is_file(),
		"not an existing RocksDB database"
	);
	ensure!(
		!config.rocksdb.secondary && (!apply || !config.rocksdb.read_only),
		"migration requires a primary database, writable for --apply"
	);
	check_storage(&config)?;
	// Even building the local backend can create a missing directory. Refuse
	// that configuration instead of silently creating an empty media store.
	for (_, provider) in config.storage_provider_sections() {
		if let StorageProvider::local(local) = provider.as_ref()
			&& !local.base_path.is_empty()
		{
			ensure!(
				Path::new(&local.base_path).is_dir(),
				"configured local media directory does not exist"
			);
		}
	}
	config.rocksdb.read_only = !apply;
	config.rocksdb.never_drop_columns = true;
	config.database_migrations = false;
	config.federation.enable = false;
	config.smtp.connection_uri = None; // This offline build has no email transport.
	let runtime = Handle::current();
	let logging = Logging {
		subscriber: Arc::new(tracing::subscriber::NoSubscriber::new()),
		reload: LogLevelReloadHandles::default(),
		capture: Arc::new(State::new()),
	};
	let server = Arc::new(Server::new(
		config,
		sources,
		Some(&runtime),
		logging,
		Metrics::new(Some(&runtime)),
	));
	Ok(Services::build(server).await?)
}

fn check_storage(config: &Config) -> Result<()> {
	ensure!(
		config
			.storage_provider_sections()
			.all(|(_, provider)| matches!(
				provider.as_ref(),
				StorageProvider::local(_) | StorageProvider::None
			)),
		"only local filesystem media storage is supported offline"
	);
	Ok(())
}

pub struct MigrationOptions<'a> {
	pub allow_unfederated_history: bool,
	pub apply: bool,
	pub compact: bool,
	pub delete_unreferenced_media: bool,
	pub delivery: DeliveryOptions<'a>,
}

impl Default for MigrationOptions<'_> {
	fn default() -> Self {
		Self {
			allow_unfederated_history: false,
			apply: false,
			compact: true,
			delete_unreferenced_media: false,
			delivery: DeliveryOptions::default(),
		}
	}
}

#[derive(Serialize)]
pub struct MigrationReport {
	pub applied: bool,
	pub preflight: PreflightSummary,
	pub delivery: DeliveryReport,
	pub media: MediaDeleteReport,
}

struct Plan {
	histories: BTreeMap<OwnedRoomId, History>,
	readiness: BTreeMap<ruma::OwnedUserId, MemberReadiness>,
	rooms: Vec<RoomMigrationResult>,
	summary: PreflightSummary,
}

async fn prepare(
	services: &Services,
	room_ids: &[OwnedRoomId],
	opts: &MigrationOptions<'_>,
) -> Result<Plan> {
	check_storage(&services.server.config)?;
	let histories = read_histories(services, room_ids).await?;
	validate_rooms(services, &histories, opts.allow_unfederated_history).await?;
	let mut rooms = Vec::new();
	let mut summary = PreflightSummary { rooms: Vec::new() };
	let mut device_ids = BTreeSet::new();
	let mut media_ids = BTreeSet::new();
	let mut readiness = BTreeMap::new();
	for (room, history) in &histories {
		let joined = joined_members(services, room).await?;
		for user in &joined {
			if !readiness.contains_key(user) {
				let ready = member_readiness(services, user).await?;

				readiness.insert(user.clone(), ready);
			}
		}
		let plan =
			transform_room(services, room, history, &joined, opts, &mut device_ids).await?;
		for mxc in plan.media.new_mxcs() {
			ensure!(media_ids.insert(mxc.clone()), "generated media identifier collision");
		}
		summary.rooms.push(RoomPreflightReport {
			room_id: room.clone(),
			federating: services.state_accessor.is_federating(room).await,
			members: joined
				.into_iter()
				.map(|user| (user.clone(), readiness[&user].clone()))
				.collect(),
			events: plan.events,
			search_tokens: prefix_count(services, "tokenids", &history.prefix).await?,
			retained_originals: history.original_keys.len(),
			replaced_media: plan.media.replaced_mxcs().len(),
			inline_mxc_warnings: plan
				.media
				.inline_mxc_warnings
				.iter()
				.cloned()
				.collect(),
			skipped_external_mxcs: plan
				.media
				.skipped_external_mxcs
				.iter()
				.cloned()
				.collect(),
		});
		rooms.push(plan);
	}
	Ok(Plan { histories, readiness, rooms, summary })
}

pub async fn run_preflight(
	services: &Services,
	room_ids: &[OwnedRoomId],
	opts: &MigrationOptions<'_>,
) -> Result<PreflightSummary> {
	ensure!(!opts.apply, "preflight is read-only");
	let plan = prepare(services, room_ids, opts).await?;
	scrub::expiry_in_rooms(services, plan.histories.values()).await?;
	plan_delivery(&plan.rooms, &plan.readiness, &opts.delivery)?;
	Ok(plan.summary)
}

pub async fn migrate(
	services: &Services,
	room_ids: &[OwnedRoomId],
	opts: &MigrationOptions<'_>,
) -> Result<MigrationReport> {
	ensure!(
		!opts.apply || !services.db.is_read_only(),
		"--apply requires a writable database"
	);
	let Plan { histories, readiness, mut rooms, summary } =
		prepare(services, room_ids, opts).await?;
	let media = if opts.delete_unreferenced_media {
		let mut overlay = Overlay::new();
		let mut old_mxcs = BTreeSet::new();
		let mut protected = BTreeSet::new();
		let originals = histories
			.values()
			.flat_map(|history| &history.original_keys);
		let removed = originals
			.clone()
			.map(|key| (ORIGINALS, key.as_slice()))
			.chain(
				rooms
					.iter()
					.flat_map(|room| &room.removed_outlier_keys)
					.map(|key| (OUTLIERS, key.as_slice())),
			);
		inventory_removed_media(services, removed, &mut old_mxcs).await?;
		for key in originals {
			overlay.insert((ORIGINALS, key.as_slice()), None);
		}
		for room in &rooms {
			for change in &room.writes {
				overlay.insert((change.column, &change.key), Some(&change.bytes));
			}
			old_mxcs.extend(room.media.replaced_mxcs());
			protected.extend(room.media.inline_mxc_warnings.iter().cloned());
			protected.extend(room.media.retained_encrypted_mxcs.iter().cloned());
		}
		let retained_sidecars = rooms
			.iter()
			.flat_map(|room| room.media.retained_encrypted_sidecars());
		plan_deletions(services, &old_mxcs, overlay, protected, retained_sidecars).await?
	} else {
		MediaDeleteReport::default()
	};
	let delivery = plan_delivery(&rooms, &readiness, &opts.delivery)?;
	let mut report = MigrationReport {
		applied: opts.apply,
		preflight: summary,
		delivery: delivery.report,
		media,
	};
	// Validate the expiry index even in a dry run, before delivering any keys
	// or storing media. Only original/expiry deletes are staged at this point.
	let mut txn = services.db.txn();
	let mut touched = BTreeSet::new();
	scrub::scrub_events(services, histories.values(), &mut txn, &mut touched).await?;
	if !opts.apply {
		return Ok(report);
	}

	// Validation and ciphertext planning finished before any write.
	// Write and sync blobs and keys first: a failure must not publish unreadable history.
	deliver_keys(services, delivery, &mut touched).await?;
	for room in &mut rooms {
		if room.media.has_pending() {
			touched.extend(["mediaid_file", "mediaid_user"]);
		}
		room.media.store(services).await?;
	}
	services.db.engine.sync()?;
	// Search counts can reveal matches without reading the event. Durably scrub
	// indexed plaintext before publishing any encrypted PDU.
	scrub::scrub_search_indexes(services, histories.values(), &mut touched).await?;
	for history in histories.values() {
		ensure!(
			prefix_count(services, "tokenids", &history.prefix).await? == 0,
			"search rows still present after scrub"
		);
	}
	for room in &mut rooms {
		for change in room.writes.drain(..) {
			txn.insert_raw(&services.db[change.column], change.key, change.bytes);
			touched.insert(change.column);
		}
	}
	txn.try_execute()?;
	if opts.delete_unreferenced_media {
		delete_unreferenced_media(services, &mut report.media).await?;
		if !report.media.deleted.is_empty() {
			touched.extend([
				"mediaid_file",
				"mediaid_user",
				"mediaid_lazy",
				"mediaid_lazycontent",
			]);
		}
	}
	if opts.compact && !touched.is_empty() {
		services.db.engine.sort()?;
		scrub::compact(services, touched)?;
	}
	services.db.engine.sync()?;
	Ok(report)
}
