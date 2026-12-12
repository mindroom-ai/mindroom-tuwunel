use std::{collections::BTreeSet, pin::pin};

use anyhow::{Result, ensure};
use futures::TryStreamExt;
use ruma::EventId;
use tuwunel_database::{Txn, compact::Options};
use tuwunel_service::Services;

use crate::preflight::{History, ORIGINALS, prefix_count};

const EXPIRY: &str = "timeredacted_eventid";
const PREFIXED: [&str; 2] = ["tokenids", "threadrootid_titlecounts"];

/// Stage the auxiliary scrubs in the same RocksDB write batch as rewritten PDUs.
pub(crate) async fn scrub_room(
	services: &Services,
	histories: impl Iterator<Item = &History>,
	txn: &mut Txn,
	touched: &mut BTreeSet<&'static str>,
) -> Result<()> {
	let mut ids = BTreeSet::<&EventId>::new();
	for history in histories {
		ids.extend(history.rows.iter().map(|row| &*row.pdu.event_id));
		for row in &history.originals {
			ids.insert(&row.pdu.event_id);
			txn.del_raw(&services.db[ORIGINALS], &row.key);
			touched.insert(ORIGINALS);
		}
		for column in PREFIXED {
			let Ok(map) = services.db.get(column) else {
				continue;
			};
			let mut keys = pin!(map.raw_keys_prefix(&history.prefix));
			while let Some(key) = keys.try_next().await? {
				txn.del_raw(map, key);
				touched.insert(column);
			}
		}
	}
	let map = &services.db[EXPIRY];
	let mut expiry = pin!(map.keys::<(u64, &EventId)>());
	while let Some(key @ (_, id)) = expiry.try_next().await? {
		if ids.contains(id) {
			txn.del(map, key);
			touched.insert(EXPIRY);
		}
	}
	Ok(())
}

pub(crate) async fn verify_scrub(
	services: &Services,
	histories: impl Iterator<Item = &History>,
) -> Result<()> {
	let mut ids = BTreeSet::<&EventId>::new();
	for history in histories {
		for column in PREFIXED {
			ensure!(
				prefix_count(services, column, &history.prefix).await? == 0,
				"retained rows in {column}"
			);
		}
		ensure!(history.originals.is_empty(), "retained redaction originals");
		ids.extend(history.rows.iter().map(|row| &*row.pdu.event_id));
	}
	let mut expiry = pin!(services.db[EXPIRY].keys::<(u64, &EventId)>());
	while let Some((_, id)) = expiry.try_next().await? {
		ensure!(!ids.contains(id), "retained redaction expiry row for {id}");
	}
	Ok(())
}

pub(crate) fn compact(services: &Services, touched: BTreeSet<&'static str>) -> Result<()> {
	for column in touched {
		services.db[column].compact_blocking(Options {
			exhaustive: true,
			exclusive: true,
			..Options::default()
		})?;
	}
	Ok(())
}
