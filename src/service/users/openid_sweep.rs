use std::{mem::replace, pin::pin};

use futures::StreamExt;
use tuwunel_core::{implement, utils, warn};
use tuwunel_database::Txn;

// Per-tick limits bound work even when all rows are live. Batch thresholds
// control write size and how often a deleting sweep yields to the runtime.
const MAX_EXAMINED_PER_TICK: usize = 32_768;
const MAX_DELETED_PER_TICK: usize = 16_384;
const BATCH_MAX_DELETES: usize = 512;
const BATCH_MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct OpenIdSweepCursor {
	next_key: Option<Vec<u8>>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct OpenIdSweepStats {
	pub examined: usize,
	pub deleted: usize,
	pub skipped_short: usize,
}

#[derive(Clone, Copy)]
struct SweepBudget {
	max_examined: usize,
	max_deleted: usize,
	batch_max_deletes: usize,
	batch_max_bytes: usize,
}

impl SweepBudget {
	const DEFAULT: Self = Self {
		max_examined: MAX_EXAMINED_PER_TICK,
		max_deleted: MAX_DELETED_PER_TICK,
		batch_max_deletes: BATCH_MAX_DELETES,
		batch_max_bytes: BATCH_MAX_BYTES,
	};
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn sweep_expired_openid_tokens(
	&self,
	cursor: &mut OpenIdSweepCursor,
) -> OpenIdSweepStats {
	let now_ms = utils::millis_since_unix_epoch();
	self.sweep_expired_openid_tokens_with(cursor, now_ms, SweepBudget::DEFAULT)
		.await
}

#[implement(super::Service)]
#[tracing::instrument(level = "debug", skip_all)]
async fn sweep_expired_openid_tokens_with(
	&self,
	cursor: &mut OpenIdSweepCursor,
	now_ms: u64,
	budget: SweepBudget,
) -> OpenIdSweepStats {
	let can_scan = |stats: &OpenIdSweepStats, pending: usize| {
		stats.examined < budget.max_examined
			&& stats.deleted.saturating_add(pending) < budget.max_deleted
			&& !self.services.server.is_stopping()
	};
	let mut stats = OpenIdSweepStats::default();
	if self.services.db.is_read_only()
		|| !can_scan(&stats, 0)
		|| budget.batch_max_deletes == 0
		|| budget.batch_max_bytes == 0
	{
		return stats;
	}

	let start = cursor.next_key.clone();
	let map = &self.db.openidtoken_expiresatuserid;
	let batch_max_bytes = budget.batch_max_bytes;
	let mut wrap_end = start.as_deref();
	let mut rows = pin!(map.raw_stream_range(start.as_deref().unwrap_or_default(), None));
	let mut last_seen_key = Vec::new();
	let mut seen_row = false;
	let mut txn = self.services.db.txn();
	let mut batch_first_key = None;
	let flush = async |txn: &mut Txn, first: &mut Option<Vec<u8>>, deleted: &mut usize| {
		if !txn.is_empty() {
			let count = txn.len();
			replace(txn, self.services.db.txn())
				.try_write()
				.map_err(|_| warn!(deleted = *deleted, "Failed to write OpenID token deletes"))?;
			*first = None;
			*deleted = deleted.saturating_add(count);
			tokio::task::yield_now().await;
		}
		Ok::<_, ()>(())
	};
	let completed = async {
		while can_scan(&stats, txn.len()) {
			let Some(row) = rows.next().await else {
				flush(&mut txn, &mut batch_first_key, &mut stats.deleted).await?;
				let Some(end) = wrap_end.take() else { return Ok(true) };
				if !can_scan(&stats, 0) {
					break;
				}
				rows.set(map.raw_stream_range(b"".as_slice(), Some(end)));
				seen_row = false;
				continue;
			};
			let Ok((key, value)) = row else {
				warn!(examined = stats.examined, "Failed to scan OpenID token rows");
				seen_row &= !last_seen_key.is_empty();
				break;
			};
			last_seen_key.clear();
			last_seen_key.extend_from_slice(key);
			seen_row = true;
			stats.examined = stats.examined.saturating_add(1);
			let expiry = value.first_chunk::<8>();
			let short = usize::from(expiry.is_none());
			stats.skipped_short = stats.skipped_short.saturating_add(short);
			if expiry.is_none_or(|prefix| u64::from_be_bytes(*prefix) >= now_ms) {
				continue;
			}
			let bytes = txn.size_in_bytes().saturating_add(key.len());
			if !txn.is_empty() && bytes > batch_max_bytes {
				flush(&mut txn, &mut batch_first_key, &mut stats.deleted).await?;
			}
			batch_first_key.get_or_insert_with(|| key.to_vec());
			txn.del_raw(map, key);
			if txn.len() >= budget.batch_max_deletes || txn.size_in_bytes() >= batch_max_bytes {
				flush(&mut txn, &mut batch_first_key, &mut stats.deleted).await?;
			}
		}
		flush(&mut txn, &mut batch_first_key, &mut stats.deleted).await?;
		Ok(false)
	}
	.await;
	match completed {
		| Err(()) => cursor.next_key = batch_first_key,
		| Ok(true) => cursor.next_key = None,
		| Ok(false) if seen_row => cursor.next_key = Some(next_key_after(last_seen_key)),
		| Ok(false) => {},
	}
	let engine = &self.services.db.engine;
	if stats.deleted > 0 && !engine.corked() && engine.flush().is_err() {
		warn!(deleted = stats.deleted, "Failed to flush OpenID token deletes");
	}
	stats
}

fn next_key_after(mut key: Vec<u8>) -> Vec<u8> {
	key.push(0);
	key
}

#[cfg(test)]
mod tests {
	use std::{future::poll_fn, pin::pin, sync::Arc};

	use tuwunel_core::{Result, config::Figment};
	use tuwunel_database::Map;

	use super::{OpenIdSweepCursor, OpenIdSweepStats, SweepBudget};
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

		let mut cursor = OpenIdSweepCursor::default();
		let warnings = Warnings::capture();
		let stats = users
			.sweep_expired_openid_tokens_with(&mut cursor, NOW, SweepBudget::DEFAULT)
			.await;
		assert_eq!(warnings.count(), 0, "no warnings may expose a token, user, or audience");
		assert_eq!(counts(stats), [8, 2, 2], "only expired rows are deleted");
		assert!(cursor.next_key.is_none(), "a full scan resets the cursor");
		for (key, value, expired) in &rows {
			assert_row(map, key, (!expired).then_some(value.as_slice())).await;
		}
		Ok(())
	}

	#[tokio::test]
	async fn bounded_batches_resume_and_wrap() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let users = &fixture.services.users;
		let map = &users.db.openidtoken_expiresatuserid;
		let expired = ["b0", "b1", "b2", "b3-long-synthetic-token-for-batch-byte-budget", "b4"];
		for key in expired {
			map.insert(key, row(NOW.saturating_sub(1), false));
		}
		for (key, expiry) in [("a0", NOW), ("a1", u64::MAX), ("a2", u64::MAX), ("c0", NOW)] {
			map.insert(key, row(expiry, false));
		}

		let mut cursor = OpenIdSweepCursor::default();
		let budget = SweepBudget {
			max_examined: 3,
			max_deleted: 5,
			batch_max_deletes: 2,
			batch_max_bytes: 40,
		};
		let stats = users
			.sweep_expired_openid_tokens_with(&mut cursor, NOW, budget)
			.await;
		assert_eq!(counts(stats), [3, 0, 0], "scan limit includes live rows");
		assert!(cursor.next_key.as_deref() == Some(b"a2\0".as_slice()), "skip the live prefix");

		let budget = SweepBudget { max_examined: 9, ..budget };
		let mut batches = Vec::new();
		let stats = {
			let sweep = users.sweep_expired_openid_tokens_with(&mut cursor, NOW, budget);
			let mut sweep = pin!(sweep);
			poll_fn(|cx| {
				let polled = sweep.as_mut().poll(cx);
				// Each batch yields after committing. Observe rows, not internal state.
				let remaining = expired
					.iter()
					.filter(|&&key| match map.get_blocking(key) {
						| Ok(_) => true,
						| Err(error) if error.is_not_found() => false,
						| Err(_) => panic!("could not read synthetic token row"),
					})
					.count();
				if remaining != *batches.last().unwrap_or(&expired.len()) {
					batches.push(remaining);
				}
				polled
			})
			.await
		};
		assert_eq!(batches, [3, 2, 1, 0], "operation and byte limits split writes");
		assert_eq!(counts(stats), [5, 5, 0], "stop at the delete limit");
		assert!(cursor.next_key.as_deref() == Some(b"b4\0".as_slice()), "resume past the delete");

		let stats = users
			.sweep_expired_openid_tokens_with(&mut cursor, NOW.saturating_add(1), budget)
			.await;
		assert_eq!(counts(stats), [4, 2, 0], "wrap and reclaim earlier rows");
		assert!(cursor.next_key.is_none(), "a complete wrapped scan resets the cursor");
		assert_row(map, "a0", None).await;
		assert_row(map, "c0", None).await;
		Ok(())
	}

	#[tokio::test]
	async fn read_only_sweep_skips_checkpoint() -> Result {
		let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
		let key = "synthetic-expired-token";
		let value = row(NOW.saturating_sub(1), true);
		fixture
			.services
			.users
			.db
			.openidtoken_expiresatuserid
			.insert(key, &value);

		let checkpoint = fixture.read_only_checkpoint().await?;
		assert!(checkpoint.services.db.is_read_only(), "checkpoint must be read-only");
		let users = &checkpoint.services.users;
		let mut cursor = OpenIdSweepCursor { next_key: Some(b"start".to_vec()) };
		let stats = users
			.sweep_expired_openid_tokens_with(&mut cursor, NOW, SweepBudget::DEFAULT)
			.await;
		assert_eq!(stats, OpenIdSweepStats::default(), "a read-only sweep does no work");
		assert!(cursor.next_key.as_deref() == Some(b"start".as_slice()), "keep the cursor");
		assert_row(&users.db.openidtoken_expiresatuserid, key, Some(&value)).await;
		Ok(())
	}

	fn counts(stats: OpenIdSweepStats) -> [usize; 3] {
		[stats.examined, stats.deleted, stats.skipped_short]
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
