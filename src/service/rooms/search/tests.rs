//! Search tokenization and multi-word hit list intersection tests.

#[cfg(target_os = "linux")]
mod timing;

use futures::StreamExt;
use ruma::room_id;
use tuwunel_core::{Result, config::Figment};
use tuwunel_database::SEP;
use tuwunel_matrix::PduCount;

use super::{
	WORD_MAX_LEN,
	cjk::{highlight_terms, index_tokens, query_tokens, segments, verify_runs},
	intersect_hits, make_tokenid, query_words,
};
use crate::{
	rooms::timeline::{PduId, RawPduId},
	test_utils::{fixture, pdu_id},
};

#[test]
fn lowercase_expansion_preserves_the_full_search_key() {
	let body = "İ".repeat(25);
	let word = index_tokens(&body)
		.next()
		.expect("one accepted word");
	let pdu_id = pdu_id(42);
	let key = make_tokenid(1, &word, &pdu_id);
	let expected: Vec<_> = 1_u64
		.to_be_bytes()
		.into_iter()
		.chain("i\u{307}".repeat(25).bytes())
		.chain([SEP])
		.chain(pdu_id.as_bytes().iter().copied())
		.collect();

	assert_eq!(body.len(), WORD_MAX_LEN);
	assert!(word.len() > WORD_MAX_LEN);
	assert_eq!(key.as_slice(), expected);
	assert!(key.spilled());
}

#[tokio::test]
async fn lowercase_expansion_remains_searchable() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let room = room_id!("!search:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await;

	let pdu = pdu_id(42);
	let body = "İ".repeat(25);
	let word = index_tokens(&body)
		.next()
		.expect("one accepted word");

	services
		.search
		.index_pdu(shortroomid, &pdu, &body);

	let found: Vec<_> = services
		.search
		.search_pdu_ids_query_words(shortroomid, &word)
		.collect()
		.await;

	assert_eq!(found, [pdu]);
	services
		.search
		.deindex_pdu(shortroomid, &pdu, &body);

	let remaining = services
		.search
		.search_pdu_ids_query_words(shortroomid, &word)
		.count()
		.await;

	assert_eq!(remaining, 0);

	Ok(())
}

/// The hits are those in every list, newest first, whichever list is shortest.
#[test]
fn hits_are_in_every_list_newest_first() {
	let lists = vec![ids(&[9, 7, 5, 3, 1]), ids(&[7, 3]), ids(&[9, 7, 3, 2])];

	assert_eq!(intersect_hits(lists), ids(&[7, 3]));
	assert_eq!(intersect_hits(vec![ids(&[2, 1]); 2]), ids(&[2, 1]));
	assert_eq!(intersect_hits(vec![ids(&[2, 1])]), ids(&[2, 1]));
	assert_eq!(intersect_hits(vec![ids(&[2]), Vec::new()]), ids(&[]));
	assert_eq!(intersect_hits(Vec::new()), ids(&[]));
}

/// A repeated word, in any case, is read once, where it first appears.
#[test]
fn query_words_are_distinct_in_first_seen_order() {
	let words: Vec<_> = query_words("Go far to go, fast to GO!").collect();

	assert_eq!(words, ["go", "far", "to", "fast"]);
	assert_eq!(query_words("?! ...").count(), 0);
}

#[test]
fn cjk_runs_include_marks_and_keep_script_boundaries() {
	let kana = "サーバーｻｰﾊﾞｰ";
	let han = "人々〇\u{3033}\u{3035}\u{3006}";
	let supplemental = "\u{20000}\u{2EBF0}\u{31350}"; // Extensions B, I, and H.
	let text = format!("!BUG{kana}、{han}{supplemental} 한글 ภาษาไทย");
	let han_run = format!("{han}{supplemental}");
	assert_eq!(segments(&text).collect::<Vec<_>>(), [
		("BUG", false),
		(kana, true),
		(&han_run, true),
		("한글", false),
		("ภาษาไทย", false),
	]);
}

#[test]
fn cjk_query_tokens_are_ordered_and_distinct() {
	let words = |text: &str| query_tokens(text).collect::<Vec<_>>();
	assert_eq!(words("修"), ["修"]);
	assert_eq!(words("修复"), ["修复"]);
	assert_eq!(words("修复了 BUG修复bug，了"), ["修复", "复了", "bug", "了"]);
	assert_eq!(words("哈哈哈哈"), ["哈哈"]);
	assert_eq!(words("サーバー"), ["サー", "ーバ", "バー"]);
	assert_eq!(words("\u{20000}\u{2EBF0}\u{31350}"), [
		"\u{20000}\u{2EBF0}",
		"\u{2EBF0}\u{31350}"
	]);
	assert_eq!(words("ｶﾅ 한글"), ["ｶﾅ", "한글"], "no width normalization or Hangul bigrams");
}

#[test]
fn highlights_and_verification_use_whole_runs() {
	let text = "...修复Bug了、サーバー  中國語!!";
	assert_eq!(highlight_terms(text), ["修复", "bug", "了", "サーバー", "中國語"]);
	assert_eq!(verify_runs(text).collect::<Vec<_>>(), ["サーバー", "中國語"]);
}

#[tokio::test]
async fn cjk_deindex_removes_all_postings_for_only_the_given_id() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};
	let search = &fixture.services.search;
	let [removed, kept] = [pdu_id(42), pdu_id(43)];
	let body = "修复BUG了 修复";
	let words = ["修", "复", "修复", "bug", "了"];
	assert_eq!(index_tokens(body).count(), words.len());
	search.index_pdu(1, &removed, body);
	search.index_pdu(1, &kept, body);
	for word in words {
		assert_eq!(
			search
				.search_pdu_ids_query_words(1, word)
				.collect::<Vec<_>>()
				.await,
			[kept, removed]
		);
	}
	search.deindex_pdu(1, &removed, body);
	for word in words {
		assert_eq!(
			search
				.search_pdu_ids_query_words(1, word)
				.collect::<Vec<_>>()
				.await,
			[kept]
		);
	}
	Ok(())
}

/// A word that lowercasing lengthens past `WORD_MAX_LEN` bytes still gets the
/// full key `index_pdu` writes, for normal and backfilled ids.
#[test]
fn tokenids_fit_words_lowercasing_lengthens() {
	let body = "\u{130}".repeat(WORD_MAX_LEN / 2);
	let word = index_tokens(&body).next().expect("one word");
	assert_eq!(body.len(), WORD_MAX_LEN);
	assert_eq!(word.len(), WORD_MAX_LEN / 2 * 3);

	for count in [PduCount::Normal(9), PduCount::Backfilled(-9)] {
		let pdu_id: RawPduId = PduId { shortroomid: 7, count }.into();
		let expected =
			[&7_u64.to_be_bytes()[..], word.as_bytes(), &[0xFF], pdu_id.as_ref()].concat();

		assert_eq!(make_tokenid(7, &word, &pdu_id).as_slice(), expected);
	}
}

fn ids(counts: &[u64]) -> Vec<RawPduId> { counts.iter().copied().map(id).collect() }

fn id(count: u64) -> RawPduId {
	PduId {
		shortroomid: 7,
		count: PduCount::Normal(count),
	}
	.into()
}
