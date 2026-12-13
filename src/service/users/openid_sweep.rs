use std::pin::pin;

use futures::StreamExt;
use tuwunel_core::{implement, utils, warn};

// Every examined row counts. If all are expired, 16K rows of 32-byte keys
// (device::TOKEN_LENGTH) make a 512 KiB delete batch before RocksDB overhead.
const ROWS_PER_TICK: usize = 16 * 1024;

/// Sweep one page. The worker-local cursor is an inclusive lower bound;
/// an empty cursor starts at the beginning of the map.
#[implement(super::Service)]
pub(crate) async fn sweep_expired_openid_tokens(&self, cursor: &mut Vec<u8>) {
	self.sweep_openid_page(cursor, utils::millis_since_unix_epoch(), ROWS_PER_TICK)
		.await;
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn sweep_openid_page(&self, cursor: &mut Vec<u8>, now_ms: u64, limit: usize) {
	let db = &self.services.db;
	let server = &self.services.server;
	if db.is_read_only() || server.is_stopping() {
		return;
	}

	let map = &self.db.openidtoken_expiresatuserid;
	let mut rows = pin!(map.raw_stream_from(cursor.as_slice()));
	let mut txn = db.txn();
	let mut next = Vec::new();
	for _ in 0..limit {
		if server.is_stopping() {
			return;
		}
		let Some(row) = rows.next().await else {
			next.clear(); // EOF: restart on the next tick.
			break;
		};
		let Ok((key, value)) = row else {
			warn!("Failed to scan OpenID token rows");
			return;
		};

		next.clear();
		next.extend_from_slice(key);
		next.push(0); // Seek strictly after this key, even if it remains in the map.
		if value
			.first_chunk::<8>()
			.is_some_and(|expiry| u64::from_be_bytes(*expiry) < now_ms)
		{
			txn.del_raw(map, key);
		}
	}

	if server.is_stopping() {
		return;
	}
	if txn.try_execute().is_err() {
		warn!("Failed to commit expired OpenID token deletes");
		return;
	}
	// Preserve the old position on scan or commit failure so no rows are skipped.
	*cursor = next;
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use tuwunel_core::{Result, config::Figment};
	use tuwunel_database::Map;

	use super::ROWS_PER_TICK;
	use crate::test_utils::{Warnings, fixture};

	const NOW: u64 = 10_000;

	#[tokio::test]
	async fn deletes_only_strictly_expired_rows() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let users = &fixture.services.users;
		let map = &users.db.openidtoken_expiresatuserid;
		let rows = [
			("expired-unbound", row(NOW.saturating_sub(1), false), true),
			("expired-bound", row(NOW.saturating_sub(1), true), true),
			("boundary-unbound", row(NOW, false), false),
			("boundary-bound", row(NOW, true), false),
			("future-unbound", row(NOW.saturating_add(1), false), false),
			("future-bound", row(NOW.saturating_add(1), true), false),
			("short-empty", vec![], false),
			("short-seven", vec![0; 7], false),
		];
		for (key, value, _) in &rows {
			map.insert(*key, value);
		}

		users
			.sweep_openid_page(&mut Vec::new(), NOW, ROWS_PER_TICK)
			.await;
		for (key, value, expired) in &rows {
			assert_row(map, key, (!expired).then_some(value.as_slice())).await;
		}
		Ok(())
	}

	#[tokio::test]
	async fn bounded_pages_resume_and_restart_after_eof() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let users = &fixture.services.users;
		let map = &users.db.openidtoken_expiresatuserid;
		let expired = ["b0", "b1", "b2", "b3", "b4"];
		let expired_row = row(NOW.saturating_sub(1), false);
		for key in expired {
			map.insert(key, &expired_row);
		}
		for (key, expiry) in [("a0", NOW), ("a1", u64::MAX), ("a2", u64::MAX)] {
			map.insert(key, row(expiry, false));
		}
		let mut cursor = Vec::new();
		let limit = 3;
		let later = NOW.saturating_add(1);

		users
			.sweep_openid_page(&mut cursor, NOW, limit)
			.await;
		assert_row(map, "b0", Some(&expired_row)).await;

		users
			.sweep_openid_page(&mut cursor, NOW, limit)
			.await;
		for (index, key) in expired.iter().enumerate() {
			assert_row(map, key, (index >= limit).then_some(expired_row.as_slice())).await;
		}

		users
			.sweep_openid_page(&mut cursor, later, limit)
			.await;
		for key in &expired[limit..] {
			assert_row(map, key, None).await;
		}
		assert!(map.get("a0").await.is_ok(), "reaching EOF must not wrap in the same tick");

		users
			.sweep_openid_page(&mut cursor, later, limit)
			.await;
		assert_row(map, "a0", None).await;
		Ok(())
	}

	#[tokio::test]
	async fn read_only_sweep_skips_checkpoint() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let key = "synthetic-expired-token";
		let value = row(NOW.saturating_sub(1), true);
		let users = &fixture.services.users;
		users
			.db
			.openidtoken_expiresatuserid
			.insert(key, &value);

		let checkpoint = fixture.read_only_checkpoint().await?;
		assert!(checkpoint.services.db.is_read_only(), "checkpoint must be read-only");
		let users = &checkpoint.services.users;
		let mut cursor = b"before".to_vec();
		let warnings = Warnings::capture();
		users
			.sweep_openid_page(&mut cursor, NOW, ROWS_PER_TICK)
			.await;
		assert_eq!(warnings.count(), 0, "a read-only sweep must not attempt a write");
		assert!(cursor == b"before", "keep the cursor");
		assert_row(&users.db.openidtoken_expiresatuserid, key, Some(&value)).await;
		Ok(())
	}

	fn row(expiry: u64, bound: bool) -> Vec<u8> {
		let payload = if bound {
			b"@bob:example.com\xFFhttps://rp.example.com".as_slice()
		} else {
			b"@alice:example.com".as_slice()
		};
		[expiry.to_be_bytes().as_slice(), payload].concat()
	}

	async fn assert_row(map: &Arc<Map>, key: &str, expected: Option<&[u8]>) {
		match (map.get(key).await, expected) {
			| (Ok(value), Some(expected)) => assert!(&*value == expected, "row was modified"),
			| (Err(error), None) => assert!(error.is_not_found(), "unexpected database error"),
			| _ => panic!("unexpected token row presence"),
		}
	}
}
