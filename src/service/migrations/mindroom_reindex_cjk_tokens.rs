//! Update only postings for messages and topics containing CJK text.

use std::{collections::HashSet, mem::replace, pin::pin};

use futures::TryStreamExt;
use tuwunel_core::{Result, info, warn};
use tuwunel_matrix::{Event, Pdu, RawPduId};

use super::{MINDROOM_REINDEX_CJK_TOKENS, run_once};
use crate::{
	Services,
	integrity::{ScanExt, leading_json},
	rooms::search::{index_tokens, is_cjk, make_tokenid, searchable_text},
};

const BATCH_OPS: usize = 4096;

pub(super) async fn reindex_cjk_tokens(services: &Services) -> Result {
	// Do not enter the marker gate on a read-only database: the pass is pending.
	if services.db.is_read_only() {
		return Ok(());
	}

	run_once(services, MINDROOM_REINDEX_CJK_TOKENS, reindex).await
}

async fn reindex(services: &Services) -> Result {
	services.server.check_running()?;
	let db = &services.db;
	let _cork = db.cork_and_sync();
	let map = &db["tokenids"];
	let mut rows = pin!(
		db["pduid_pdu"]
			.raw_scan()
			.scanned(&services.server)
	);
	let mut txn = db.txn();
	let (mut reindexed, mut undecodable) = (0_usize, 0_usize);

	while let Some((key, json)) = rows.try_next().await? {
		// The earliest CJK codepoint needs three UTF-8 bytes, unless escaped.
		if !json.iter().any(|&byte| byte >= 0xE0) && !json.windows(2).any(|w| w == b"\\u") {
			continue;
		}

		let (Some(pdu_id), Ok(pdu)) = (RawPduId::try_from_bytes(key), leading_json::<Pdu>(json))
		else {
			undecodable = undecodable.saturating_add(1);
			warn!(?key, "Could not decode a timeline row during CJK reindex");
			continue;
		};

		if pdu.is_redacted() {
			continue;
		}

		let Some(text) = searchable_text(&pdu).filter(|text| text.chars().any(is_cjk)) else {
			continue;
		};

		let shortroomid = u64::from_be_bytes(pdu_id.shortroomid());
		let old: HashSet<_> = legacy_tokenize(&text).collect();
		let new: HashSet<_> = index_tokens(&text).collect();
		let deletes = old.difference(&new).map(|word| (word, false));
		let inserts = new.iter().map(|word| (word, true));
		for (word, insert) in deletes.chain(inserts) {
			let key = make_tokenid(shortroomid, word, &pdu_id);
			if insert {
				txn.insert_raw(map, key, []);
			} else {
				txn.del_raw(map, key);
			}

			if txn.len() >= BATCH_OPS {
				replace(&mut txn, db.txn()).try_write()?;
				services.server.check_running()?;
			}
		}

		reindexed = reindexed.saturating_add(1);
	}

	services.server.check_running()?;
	txn.try_write()?;
	// Check durability before run_once stamps the marker, even if the last batch was empty.
	db.engine.sync()?;

	info!(%reindexed, %undecodable, "Reindexed CJK search tokens");
	Ok(())
}

/// The old tokenizer, kept here to identify postings no longer used.
fn legacy_tokenize(text: &str) -> impl Iterator<Item = String> + '_ {
	text.split_terminator(|c: char| !c.is_alphanumeric())
		.filter(|word| !word.is_empty() && word.len() <= 50)
		.map(str::to_lowercase)
}
