use std::{
	collections::{BTreeMap, BTreeSet},
	pin::pin,
};

use anyhow::{Context, Result, ensure};
use futures::TryStreamExt;
use ruma::{EventId, OwnedEventId};
use tuwunel_database::{Deserialized, Txn, compact::Options};
use tuwunel_matrix::Pdu;
use tuwunel_service::Services;

use crate::preflight::{History, ORIGINALS, TIMELINE, prefix_count};

const EXPIRY: &str = "timeredacted_eventid";
const PREFIXED: [&str; 2] = ["tokenids", "threadrootid_titlecounts"];
const SEARCH_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Inventory the expiry column first. If populated, match only IDs in that
/// column instead of collecting every event ID in the selected rooms.
pub(crate) async fn expiry_in_rooms<'a>(
	services: &Services,
	histories: impl Iterator<Item = &'a History>,
) -> Result<Vec<(u64, OwnedEventId)>> {
	let mut expiry = pin!(services.db[EXPIRY].keys::<(u64, &EventId)>());
	let mut pending = BTreeMap::<OwnedEventId, Vec<u64>>::new();
	while let Some((ts, id)) = expiry
		.try_next()
		.await
		.context("reading timeredacted_eventid keys")?
	{
		if let Some(times) = pending.get_mut(id) {
			times.push(ts);
		} else {
			pending.insert(id.to_owned(), vec![ts]);
		}
	}
	let mut matched = Vec::new();
	for history in histories {
		if pending.is_empty() {
			break;
		}
		for key in history
			.outlier_keys
			.iter()
			.chain(&history.original_keys)
		{
			// These columns are keyed directly by event ID.
			let id = <&EventId>::try_from(std::str::from_utf8(key)?)?;
			if let Some((id, times)) = pending.remove_entry(id) {
				matched.extend(times.into_iter().map(|ts| (ts, id.clone())));
			}
		}
		for key in &history.timeline_keys {
			if pending.is_empty() {
				break;
			}
			let row: Pdu = services.db[TIMELINE]
				.get(key)
				.await?
				.deserialized()?;
			if let Some((id, times)) = pending.remove_entry(&row.event_id) {
				matched.extend(times.into_iter().map(|ts| (ts, id.clone())));
			}
		}
	}
	Ok(matched)
}

/// Stage retained originals and expiry deletes atomically with the PDU rewrites.
pub(crate) async fn scrub_events<'a>(
	services: &Services,
	histories: impl Iterator<Item = &'a History> + Clone,
	txn: &mut Txn,
	touched: &mut BTreeSet<&'static str>,
) -> Result<()> {
	for (ts, id) in expiry_in_rooms(services, histories.clone()).await? {
		txn.del(&services.db[EXPIRY], (ts, &id));
		touched.insert(EXPIRY);
	}
	for history in histories {
		for key in &history.original_keys {
			txn.del_raw(&services.db[ORIGINALS], key);
			touched.insert(ORIGINALS);
		}
	}
	Ok(())
}

/// Derived search indexes can contain hundreds of keys per event. Scrub them
/// after the history commit, bounding the write batch without collecting keys.
pub(crate) async fn scrub_search_indexes<'a>(
	services: &Services,
	histories: impl Iterator<Item = &'a History>,
	touched: &mut BTreeSet<&'static str>,
) -> Result<()> {
	let mut batch = services.db.txn();
	for history in histories {
		for column in PREFIXED {
			let Ok(map) = services.db.get(column) else { continue };
			let mut keys = pin!(map.raw_keys_prefix(&history.prefix));
			while let Some(key) = keys.try_next().await? {
				batch.del_raw(map, key);
				touched.insert(column);
				if batch.size_in_bytes() >= SEARCH_BATCH_BYTES {
					std::mem::replace(&mut batch, services.db.txn()).try_write()?;
				}
			}
		}
	}
	batch.try_write()?;
	services.db.engine.sync()?;
	Ok(())
}

pub(crate) async fn verify_scrub<'a>(
	services: &Services,
	histories: impl Iterator<Item = &'a History> + Clone,
) -> Result<()> {
	for history in histories.clone() {
		for column in PREFIXED {
			ensure!(
				prefix_count(services, column, &history.prefix).await? == 0,
				"retained rows in {column}"
			);
		}
		ensure!(history.original_keys.is_empty(), "retained redaction originals");
	}
	if let Some((_, id)) = expiry_in_rooms(services, histories)
		.await?
		.first()
	{
		anyhow::bail!("retained redaction expiry row for {id}");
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
