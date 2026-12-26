#![cfg(test)]

use serde_json::{Value, json};
use tuwunel_core::{Result, err};
use tuwunel_matrix::{PduCount, PduId, RawPduId};
use tuwunel_service::{Services, rooms::search::PROBE_FACTOR};

use self::{
	client::{Client, field, register},
	fixture::boot,
};

mod client;
mod fixture;

#[path = "client/put.rs"]
mod put;

#[path = "client/event.rs"]
mod event;

#[path = "client/redact.rs"]
mod redact;

const TOKEN: &str = "search-multi-word-user-access-token";

/// The room's messages, oldest first.
///
/// The last holds only `alpha`, so its list is longer than the later words'
/// in the searches for all three.
const MESSAGES: [&str; 10] = [
	"alpha beta gamma",
	"alpha only",
	"beta gamma",
	"Gamma, BETA and alpha!",
	"alpha beta",
	"go far to go fast",
	"alpha gamma beta delta",
	"go home",
	"gamma",
	"alpha",
];

/// Each search term with the indices of the messages it finds, newest first.
const SEARCHES: [(&str, &[usize]); 8] = [
	("alpha beta gamma", &[6, 3, 0]),
	("gamma ALPHA", &[6, 3, 0]),
	("go fast to go", &[5]),
	("alpha alpha", &[9, 6, 4, 3, 1, 0]),
	("gamma", &[8, 6, 3, 2, 0]),
	("Beta, BETA beta", &[6, 4, 3, 2, 0]),
	("alpha zeta", &[]),
	("?! ...", &[]),
];

/// Messages in the room of skewed lists, each holding `common`, `every` and
/// the filler words.
const SKEWED: usize = 40;

/// Words every skewed message holds, as many as the search reads in lockstep,
/// so that a term's further words are opened only on their turn.
const FILLERS: usize = 16;

/// Postings of `common` and `most` indexed directly in the room of skewed
/// lists, for ids of no event, so that their lists are longer than the
/// search's probe factor times two hits. Sending that many messages would be
/// slow. A term of only `common` and `most` would count these ids; every term
/// here also holds a word only real messages have.
const SEEDED: usize = 2 * PROBE_FACTOR + 1;

/// The count of the first seeded id, above every event's, so that a scan of
/// `common` or `most` reads the seeded ids before any message.
const SEEDED_FROM: u64 = 1 << 40;

/// Whether the message at an index is a hit.
type Holds = fn(usize) -> bool;

/// Each search term in the room of skewed lists with the indices of the
/// messages it finds, newest first, given which of them hold a word.
///
/// With the `SEEDED` postings, `solo` and `pair` are rarer than `common` and
/// `most` by more than the search's probe factor, so their hits are looked up
/// by key instead of read. Message 26 lacks `most` but holds `mostly`, so a
/// lookup of `most` must miss it. Otherwise the longer list is not long
/// enough and is read whole: `middle`'s against `solo` or `pair`, and
/// `common`'s against `middle` or `every`.
const SKEWED_SEARCHES: [(&str, Holds); 12] = [
	("solo common", |i| i == 26),
	("common solo", |i| i == 26),
	("pair common", |i| matches!(i, 5 | 26)),
	("common pair middle", |i| i == 5),
	("middle common", |i| i % 4 == 1),
	("common middle", |i| i % 4 == 1),
	("every common COMMON", |_| true),
	("solo absent", |_| false),
	("absent common", |_| false),
	("pair most", |i| i == 5),
	("most solo", |_| false),
	("solo middle", |_| false),
];

/// A multi-word search finds the messages holding every word, newest first.
///
/// Each search is paged at several limits. A repeated word counts once, a
/// single word finds every message holding it, and a word no message holds,
/// or a term without words, leaves no hits. The same holds where a word is
/// far rarer than another, whose hits are then looked up by key.
#[test]
fn multi_word_search_finds_messages_with_every_word() -> Result {
	boot("search-multi-word", [], exercise)
}

/// Checks CJK substrings, whole-run highlights, and topic deindexing in their own room.
async fn search_cjk(client: &Client<'_>) -> Result {
	let room = client
		.create_room(&json!({"preset": "private_chat"}))
		.await?;
	let mixed = client
		.send_text(&room, "mixed", "修复bug了")
		.await?;
	let contiguous = client
		.send_text(&room, "contiguous", "修复了")
		.await?;
	let scattered = client
		.send_text(&room, "scattered", "修复并复了")
		.await?;
	let long = client
		.send_text(&room, "long", "今天我们一起研究如何改进中文全文搜索体验")
		.await?;
	let kana = client
		.send_text(&room, "kana", "サーバー起動")
		.await?;
	let supplementary = client
		.send_text(&room, "supplementary", "字\u{20000}\u{2EBF0}\u{31350}字")
		.await?;
	for (term, expected) in [
		("bug", &mixed),
		("修复BUG", &mixed),
		("中文全文", &long),
		("文", &long),
		("サーバー", &kana),
		("\u{2EBF0}\u{31350}", &supplementary),
	] {
		assert_eq!(search(client, term, 1, 1).await?, [expected.as_str()], "{term:?}");
	}
	assert_eq!(search(client, "修复", 2, 3).await?, [
		scattered.as_str(),
		contiguous.as_str(),
		mixed.as_str()
	]);
	// The newest candidate only has scattered bigrams; it must not consume the page limit.
	assert_eq!(search(client, "修复了", 1, 2).await?, [contiguous.as_str()]);
	let events = search_page(client, "!修复BUG、サーバー", 1, None).await?;
	assert_eq!(events["highlights"], json!(["修复", "bug", "サーバー"]));

	let topic = client
		.put_event(
			&format!("rooms/{room}/state/m.room.topic"),
			&json!({
				"topic": "legacy fallback", "m.topic": { "m.text": [{ "body": "今週の議題" }] }
			}),
		)
		.await?;
	assert_eq!(search(client, "週の議", 1, 1).await?, [topic.as_str()]);
	assert_eq!(search(client, "fallback", 1, 0).await?, Vec::<String>::new());
	client
		.redact(&room, &topic, "redact-topic")
		.await?;
	// Count is computed from postings, so it must drop even before the redaction filter.
	assert_eq!(search(client, "週の議", 1, 0).await?, Vec::<String>::new());
	Ok(())
}

async fn exercise(services: &Services, base: &str) -> Result {
	register(services, "multiwordsearcher", TOKEN).await?;

	let client = Client { services, base, token: TOKEN };
	let room = client
		.create_room(&json!({"preset": "private_chat"}))
		.await?;

	let mut sent = Vec::new();
	for (txn, body) in MESSAGES.iter().enumerate() {
		let event_id = client
			.send_text(&room, &txn.to_string(), body)
			.await?;

		sent.push(event_id.to_string());
	}

	for (term, newest_first) in SEARCHES {
		let expected: Vec<_> = newest_first
			.iter()
			.map(|&i| sent[i].as_str())
			.collect();

		for limit in [1, 2, 10] {
			let found = search(&client, term, limit, expected.len()).await?;
			assert_eq!(found, expected, "search for {term:?} at limit {limit}");
		}
	}

	search_skewed_lists(&client).await?;
	search_cjk(&client).await
}

/// Searches a second room, whose words' lists differ widely in length.
async fn search_skewed_lists(client: &Client<'_>) -> Result {
	let room = client
		.create_room(&json!({"preset": "private_chat"}))
		.await?;

	let mut sent = Vec::new();
	for i in 0..SKEWED {
		let mut body = format!("every common {}", fillers());
		for (word, holds) in [
			("middle", i % 4 == 1),
			("pair", matches!(i, 5 | 26)),
			("solo", i == 26),
			("most", i != 26),
			("mostly", i == 26),
		] {
			if holds {
				body.push(' ');
				body.push_str(word);
			}
		}

		let event_id = client
			.send_text(&room, &format!("skewed-{i}"), &body)
			.await?;

		sent.push(event_id.to_string());
	}

	let shortroomid = client
		.services
		.short
		.get_shortroomid(&room)
		.await?;

	for count in (SEEDED_FROM..).take(SEEDED) {
		let pdu_id: RawPduId = PduId {
			shortroomid,
			count: PduCount::Normal(count),
		}
		.into();

		client
			.services
			.search
			.index_pdu(shortroomid, &pdu_id, "common most");
	}

	// The fillers fill the lockstep, so `pair` and `most` are opened after it.
	let long = format!("{} pair most", fillers());
	let long: (&str, Holds) = (&long, |i| i == 5);
	for (term, holds) in SKEWED_SEARCHES.into_iter().chain([long]) {
		let expected: Vec<_> = (0..SKEWED)
			.rev()
			.filter(|&i| holds(i))
			.map(|i| sent[i].as_str())
			.collect();

		for limit in [1, 3, 10] {
			let found = search(client, term, limit, expected.len()).await?;
			assert_eq!(found, expected, "search for {term:?} at limit {limit}");
		}
	}

	Ok(())
}

fn fillers() -> String {
	(1..=FILLERS)
		.map(|n| format!("filler{n}"))
		.collect::<Vec<_>>()
		.join(" ")
}

/// Reads every hit of one search, `limit` per page, checking each page.
async fn search(
	client: &Client<'_>,
	term: &str,
	limit: usize,
	total: usize,
) -> Result<Vec<String>> {
	let mut hits = Vec::new();
	let mut cursor: Option<String> = None;
	for _ in 0..=total {
		let events = search_page(client, term, limit, cursor.as_deref()).await?;
		assert_eq!(events["count"], json!(total), "count of {term:?}");

		let page = events["results"]
			.as_array()
			.ok_or_else(|| err!("search omitted results"))?;

		assert!(page.len() <= limit, "search for {term:?} exceeded its limit");
		for hit in page {
			hits.push(field(&hit["result"], "event_id")?.to_owned());
		}

		let Some(next) = events["next_batch"].as_str() else {
			return Ok(hits);
		};

		cursor = Some(next.to_owned());
	}

	Err(err!("search for {term:?} did not end"))
}

async fn search_page(
	client: &Client<'_>,
	term: &str,
	limit: usize,
	cursor: Option<&str>,
) -> Result<Value> {
	let body = json!({"search_categories": {"room_events": {
		"search_term": term, "filter": {"limit": limit}
	}}});
	let mut response: Value = client
		.services
		.client
		.clients
		.default
		.post(client.url("search"))
		.bearer_auth(client.token)
		.query(&[("next_batch", cursor)])
		.json(&body)
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;
	Ok(response["search_categories"]["room_events"].take())
}
