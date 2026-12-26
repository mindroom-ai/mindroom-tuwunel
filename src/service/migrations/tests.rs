use std::time::Duration;

use futures::{Stream, TryStreamExt};
use ruma::{
	MilliSecondsSinceUnixEpoch, event_id, owned_user_id, room_id, server_name, uint, user_id,
};
use serde_json::{Value, json};
use tuwunel_core::{Result, config::Figment, itertools::Itertools, result::NotFound};
use tuwunel_database::{Json, serialize_key};
use tuwunel_matrix::pdu::PduCount;

use super::{
	MARKERS, MINDROOM_REBUILD_THREAD_TITLES, MINDROOM_REINDEX_CJK_TOKENS,
	REBUILD_LIVE_THREAD_ACTIVITY, REBUILD_THREAD_SUMMARIES, RERUNS, Stamp, fresh, local_user_id,
	marker_present, migrate, migrate_profile_keys::repair as repair_profile_value,
	mindroom_reindex_cjk_tokens::reindex_cjk_tokens, moderation::copy as copy_moderation, rerun,
	rerun_markers, tally::Outcome,
};
use crate::{
	Services,
	integrity::{
		Report, checks,
		moderation::{Source, scan as moderation},
		useridprofilekey_value::Finding,
	},
	rooms::{search::make_tokenid, threads::TITLE_COUNTS},
	test_utils::{fixture, pdu_id, pdu_json, with_state_key},
	users::Moderation,
};

mod adoption;

#[tokio::test]
async fn cjk_reindex_updates_only_live_cjk_rows_and_is_idempotent() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};
	let services = &fixture.services;
	let global = &services.db["global"];
	let tokens = &services.db["tokenids"];
	let pdus = &services.db["pduid_pdu"];
	let key = |count, word| make_tokenid(1, word, &pdu_id(count));
	let marker = MINDROOM_REINDEX_CJK_TOKENS;
	fresh(services).await?;
	assert!(marker_present(services, marker).await?);
	global.remove(marker);

	let live = search_message("修复BUG了");
	let mut redacted = live.clone();
	redacted["unsigned"] = json!({ "redacted_because": {} });
	pdus.raw_put(pdu_id(1), Json(live));
	pdus.raw_put(pdu_id(2), Json(redacted));
	pdus.insert(
		pdu_id(3).as_bytes(),
		serde_json::to_string(&search_message("ESCAPED"))?
			.replace("ESCAPED", r"\u4eca\u5929\u597d"),
	);
	pdus.raw_put(pdu_id(4), Json(search_message("PLAIN 한국어")));
	// A single topic crosses the batch boundary; the old tokenizer dropped it.
	let long: String = ('\u{3400}'..='\u{3C01}').collect();
	let topic = pdu_json(
		event_id!("$topic:localhost"),
		room_id!("!search:localhost"),
		user_id!("@alice:localhost"),
		"m.room.topic",
		&json!({ "topic": long }),
	);
	pdus.raw_put(pdu_id(5), Json(with_state_key(topic, "")));
	pdus.insert(b"bad-key", "损坏");
	for count in [1, 2] {
		tokens.insert(&key(count, "修复bug了"), []);
	}
	tokens.insert(&key(3, "今天好"), []);
	tokens.insert(&key(4, "plain"), b"untouched");

	for _ in 0..2 {
		// Replay the pass from the beginning, as after a crash before the stamp.
		global.remove(marker);
		migrate(services, false).await?;
		assert!(marker_present(services, marker).await?);
		for (count, old, words) in [
			(1, "修复bug了", &["修", "复", "修复", "bug", "了"][..]),
			(3, "今天好", &["今", "天", "好", "今天", "天好"][..]),
		] {
			assert!(
				tokens
					.exists(&key(count, old))
					.await
					.is_not_found()
			);
			for word in words {
				tokens.exists(&key(count, word)).await?;
			}
		}
		tokens.exists(&key(2, "修复bug了")).await?;
		assert!(
			tokens
				.exists(&key(2, "修复"))
				.await
				.is_not_found()
		);
		assert_eq!(&*tokens.get(&key(4, "plain")).await?, b"untouched");
		assert!(
			tokens
				.exists(&key(4, "한국어"))
				.await
				.is_not_found()
		);
		tokens.exists(&key(5, "\u{3400}\u{3401}")).await?;
		tokens.exists(&key(5, "\u{3C00}\u{3C01}")).await?;
	}

	tokens.remove(&key(1, "修复"));
	migrate(services, false).await?;
	assert!(
		tokens
			.exists(&key(1, "修复"))
			.await
			.is_not_found(),
		"the marker prevents a third pass"
	);
	Ok(())
}

#[tokio::test]
async fn cjk_reindex_does_not_write_or_stamp_a_read_only_database() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else {
		return Ok(());
	};
	let id = pdu_id(1);
	let legacy = make_tokenid(1, "修复了", &id);
	let db = &fixture.services.db;
	db["pduid_pdu"].raw_put(id, Json(search_message("修复了")));
	db["tokenids"].insert(&legacy, []);
	let read_only = fixture.read_only_checkpoint().await?;
	let services = &read_only.services;
	assert!(services.db.is_read_only());
	reindex_cjk_tokens(services).await?;
	assert!(!marker_present(services, MINDROOM_REINDEX_CJK_TOKENS).await?);
	let tokens = &services.db["tokenids"];
	tokens.exists(&legacy).await?;
	assert!(
		tokens
			.exists(&make_tokenid(1, "修复", &id))
			.await
			.is_not_found()
	);
	Ok(())
}

fn search_message(body: &str) -> Value {
	pdu_json(
		event_id!("$search:localhost"),
		room_id!("!search:localhost"),
		user_id!("@alice:localhost"),
		"m.room.message",
		&json!({ "msgtype": "m.text", "body": body }),
	)
}

#[test]
fn localpart_becomes_a_local_user_id() {
	let user_id = local_user_id("alice", server_name!("example.org"))
		.expect("a plain localpart composes a user id");

	assert_eq!(user_id.as_str(), "@alice:example.org");
}

#[test]
fn localpart_past_the_inline_budget_survives() {
	let localpart = "a".repeat(64);
	let user_id = local_user_id(&localpart, server_name!("example.org"))
		.expect("a spilled buffer still composes a user id");

	assert_eq!(user_id.localpart(), localpart);
}

#[test]
fn unusable_localpart_is_skipped() {
	assert!(local_user_id("alice\0bob", server_name!("example.org")).is_none());
}

#[tokio::test]
async fn profile_value_repair_reads_the_row_again() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let values = &services.db["useridprofilekey_value"];
	let key = serialize_key((user_id!("@alice:localhost"), "field"))?;
	let stale = Finding::Bare { key: key.clone(), text: "stale".into() };

	// The value was fixed after the scan reported it bare.
	fresh(services).await?;
	values.raw_put(&key, Json("current"));

	assert_eq!(repair_profile_value(values, &stale).await?, Outcome::Stale);
	assert_eq!(&*values.get(&key).await?, br#""current""#);

	// The row was removed after the scan reported it.
	values.remove(&key);

	assert_eq!(repair_profile_value(values, &stale).await?, Outcome::Stale);
	assert!(values.get(&key).await.is_not_found());

	Ok(())
}

#[tokio::test]
async fn moderation_copy_clears_the_finding() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let suspended = &services.db["userid_suspended"];
	let entry = |suspended: bool| {
		let entry = json!({ "suspended": suspended, "suspended_at": 1, "suspended_by": "@mod:localhost" });

		Json(entry)
	};

	let copy = Moderation {
		when: MilliSecondsSinceUnixEpoch(uint!(1)),
		by: owned_user_id!("@mod:localhost"),
	};

	// No service-level test can create a foreign column, so a native one stands in.
	let foreign = &services.db["userid_blurhash"];
	let source = Source {
		name: "userid_suspension",
		map: foreign.clone(),
		target: "userid_suspended",
	};

	fresh(services).await?;
	foreign.raw_put("@alice:localhost", entry(true));
	foreign.raw_put("@bob:localhost", entry(false));
	foreign.insert("@carol:localhost", "not json");
	foreign.raw_put("@dave:localhost", entry(true));
	foreign.raw_put("@erin:localhost", entry(true));
	suspended.raw_put("@dave:localhost", Json(json!({ "when": 2 })));
	suspended.raw_put("@erin:localhost", Json(&copy));

	assert_eq!(kinds(moderation(services, &source)).await?, [
		"uncopied-entry",
		"uncopied-entry",
		"unparsable-entry"
	]);

	copy_moderation(services, &source).await?;

	let copied = serde_json::to_vec(&copy)?;

	assert_eq!(kinds(moderation(services, &source)).await?, ["unparsable-entry"]);
	assert_eq!(&*suspended.get("@alice:localhost").await?, copied);
	assert_eq!(&*suspended.get("@dave:localhost").await?, copied);
	assert!(
		suspended
			.get("@bob:localhost")
			.await
			.is_not_found()
	);

	Ok(())
}

/// The kinds of finding a check's stream yields, sorted.
///
/// A walk that fans out yields its findings in no fixed order.
async fn kinds<S, F>(findings: S) -> Result<Vec<&'static str>>
where
	S: Stream<Item = Result<F>>,
	F: Report,
{
	findings
		.map_ok(|finding| finding.kind())
		.try_collect()
		.await
		.map(|kinds: Vec<_>| kinds.into_iter().sorted().collect())
}

#[tokio::test]
async fn thread_reply_recount_runs_once() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let marker = "rebuild_thread_summaries";

	// A new database has no counts to correct.
	fresh(services).await?;

	assert!(marker_present(services, marker).await?);

	// A root still counting three replies redacted earlier.
	set_root_count(services, 3);
	services.db["threadid_userids"].insert(&pdu_id(1), "@alice:localhost");
	services.db["global"].remove(marker);
	migrate(services, false).await?;

	assert_eq!(root_count(services).await?, 0);

	set_root_count(services, 3);
	migrate(services, false).await?;

	assert_eq!(root_count(services).await?, 3);

	Ok(())
}

#[tokio::test]
async fn redacted_thread_latest_scrub_runs_once() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let marker = "rebuild_thread_summaries";

	fresh(services).await?;

	assert!(marker_present(services, marker).await?);

	// The root's bundle still copies its only reply, redacted earlier.
	let gone = json!({
		"type": "m.room.message", "event_id": "$gone:localhost", "room_id": "!thread:localhost",
		"sender": "@alice:localhost", "origin_server_ts": 1, "depth": 1, "hashes": { "sha256": "hash" },
		"prev_events": [], "auth_events": [], "content": {}, "unsigned": { "redacted_because": {} },
	});

	services.db["eventid_pduid"].insert(b"$gone:localhost", pdu_id(2).as_bytes());
	services.db["pduid_pdu"].raw_put(pdu_id(2), Json(&gone));
	services.db["threadid_userids"].insert(&pdu_id(1), "@alice:localhost");
	services.db["global"].remove(marker);

	for (run, latest) in [(1, Value::Null), (2, json!("$gone:localhost"))] {
		set_root_latest(services, &gone);
		migrate(services, false).await?;

		assert_eq!(root_thread(services).await?["latest_event"]["event_id"], latest, "run {run}");
	}

	// A latest reply that can no longer be loaded is scrubbed too.
	services.db["global"].remove(marker);
	set_root_latest(services, &json!({ "event_id": "$purged:localhost" }));
	migrate(services, false).await?;

	assert_eq!(root_thread(services).await?, Value::Null);

	Ok(())
}

#[tokio::test]
async fn emptied_thread_unlisting_runs_once() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let markers = ["rebuild_thread_summaries", REBUILD_LIVE_THREAD_ACTIVITY];

	fresh(services).await?;

	assert!(marker_present(services, REBUILD_LIVE_THREAD_ACTIVITY).await?);

	// A summary the summary pass drops: its only reply is gone.
	set_root_latest(services, &json!({ "event_id": "$purged:localhost" }));

	for marker in markers {
		services.db["global"].remove(marker);
	}

	for (run, listed) in [(1, false), (2, true)] {
		list_root(services);
		migrate(services, false).await?;

		let pointer = services.db["threadrootid_latestcount"]
			.exists(&pdu_id(1))
			.await;

		assert_eq!(pointer.is_ok(), listed, "run {run}");
	}

	Ok(())
}

#[tokio::test]
async fn interrupted_thread_title_rebuild_retries_once() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else { return Ok(()) };
	let services = &fixture.services;
	let marker = MINDROOM_REBUILD_THREAD_TITLES;
	fresh(services).await?;
	assert!(marker_present(services, marker).await?);

	// Model a pre-upgrade thread: old titles and ordinary relations, but no title index.
	set_root_count(services, 59);
	list_root(services);
	store_legacy_thread_replies(services);
	let titles = &services.db[TITLE_COUNTS];
	let key = [pdu_id(1).as_bytes(), &2_u64.to_be_bytes()].concat();
	let stale_key = [pdu_id(1).as_bytes(), &99_u64.to_be_bytes()].concat();
	titles.insert(&stale_key, []);
	// Keep the rebuild blocked in its indexing phase, then cancel it once the
	// clear has started, as if the admin command stopped before finishing.
	let lock = services
		.state
		.mutex
		.lock(room_id!("!thread:localhost"))
		.await;
	let wait_for_clear = async {
		while titles
			.exists(&stale_key)
			.await
			.present()?
			.is_some()
		{
			tokio::task::yield_now().await;
		}
		Ok::<(), tuwunel_core::Error>(())
	};
	tokio::select! {
		result = services.threads.rebuild_thread_titles() => panic!("rebuild finished while room was locked: {result:?}"),
		cleared = tokio::time::timeout(Duration::from_secs(10), wait_for_clear) => {
			cleared.expect("rebuild did not clear the stale key")?;
		},
	}
	drop(lock);
	assert!(!marker_present(services, marker).await?);
	assert!(titles.exists(&key).await.is_not_found());

	migrate(services, false).await?;
	assert!(marker_present(services, marker).await?);
	assert_eq!(
		titles
			.raw_keys()
			.map_ok(<[u8]>::to_vec)
			.try_collect::<Vec<_>>()
			.await?,
		std::slice::from_ref(&key)
	);

	titles.remove(&key);
	migrate(services, false).await?;
	assert!(titles.exists(&key).await.is_not_found(), "stamped rebuild must not run again");
	Ok(())
}

fn store_legacy_thread_replies(services: &Services) {
	for count in 2..=60 {
		let mut reply = json!({
			"type": "m.room.message", "event_id": format!("$child-{count}:localhost"),
			"room_id": "!thread:localhost", "sender": "@alice:localhost",
			"origin_server_ts": 1, "depth": 1, "hashes": {"sha256": "hash"},
			"prev_events": [], "auth_events": [], "content": {
				"msgtype": "m.notice", "body": "notice",
				"m.relates_to": {"rel_type": "m.thread", "event_id": "$root:localhost"},
			},
		});
		if count <= 3 {
			reply["content"]["io.mindroom.thread_summary"] = json!({});
		}
		if count == 3 {
			reply["unsigned"]["redacted_because"] = json!({});
		}
		services.db["pduid_pdu"].raw_put(pdu_id(count), Json(reply));
		services
			.pdu_metadata
			.add_relation(PduCount::Normal(count), PduCount::Normal(1));
	}
}

#[test]
fn rerun_table_covers_every_check() {
	let listed = RERUNS
		.iter()
		.map(|&(name, _)| name)
		.sorted_unstable();

	let registered = checks().map(|check| check.name).sorted_unstable();

	assert!(listed.eq(registered), "every check needs exactly one entry in the rerun table");
}

#[test]
fn rerun_unstamps_thread_indexes_before_summaries() -> Result {
	// The indexes must be unstamped before the summary rebuild can be scheduled.
	let markers = rerun_markers("thread-summaries")?;

	assert_eq!(markers, [
		MINDROOM_REBUILD_THREAD_TITLES,
		REBUILD_LIVE_THREAD_ACTIVITY,
		REBUILD_THREAD_SUMMARIES,
	]);

	Ok(())
}

#[tokio::test]
async fn rerun_repairs_summaries_and_rebuilds_thread_indexes() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let [titles, activity, summaries] = [
		MINDROOM_REBUILD_THREAD_TITLES,
		REBUILD_LIVE_THREAD_ACTIVITY,
		REBUILD_THREAD_SUMMARIES,
	];

	fresh(services).await?;

	// A summary the summary pass drops, still listed by the activity index.
	set_root_latest(services, &json!({ "event_id": "$purged:localhost" }));
	list_root(services);

	let stamps = rerun_stamps(services, "thread-summaries").await?;

	assert_eq!(stamps, [(titles, true), (activity, true), (summaries, true)]);

	let stamps = rerun_stamps(services, "thread-summaries").await?;

	assert_eq!(stamps, [(titles, false), (activity, false), (summaries, false)]);

	migrate(services, false).await?;

	let pointer = services.db["threadrootid_latestcount"]
		.exists(&pdu_id(1))
		.await;

	assert!(pointer.is_err(), "the next start must unlist the emptied thread");
	assert!(marker_present(services, summaries).await?);
	assert!(marker_present(services, activity).await?);

	// The upgrade skipped a listed root whose stale count was zero, even though
	// its unredacted title was older than the 50-row preview window.
	set_root_count(services, 0);
	list_root(services);
	store_legacy_thread_replies(services);
	services.db["global"].remove(titles);
	migrate(services, false).await?;
	let index = &services.db[TITLE_COUNTS];
	let key = [pdu_id(1).as_bytes(), &2_u64.to_be_bytes()].concat();
	assert!(marker_present(services, titles).await?);
	assert!(index.exists(&key).await.is_not_found());

	let _stamps = rerun(services, "thread-summaries").await?;
	services.threads.rebuild_thread_titles().await?;
	migrate(services, false).await?;
	assert_eq!(root_count(services).await?, 58);
	index.exists(&key).await?;
	assert!(marker_present(services, titles).await?);

	Ok(())
}

async fn rerun_stamps(services: &Services, check: &str) -> Result<Vec<(&'static str, bool)>> {
	rerun(services, check).await.map(|stamps| {
		stamps
			.map(|Stamp { marker, cleared }| (marker, cleared))
			.collect()
	})
}

#[tokio::test]
async fn rerun_refuses_a_check_without_a_safe_step() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else {
		return Ok(());
	};

	let services = &fixture.services;
	let refusals = [
		("short-ids", "the outcome it records"),
		("schema", "it has no repair"),
		("legacy-media-names", "can lose media files"),
		("unrecorded-redactions", "redactions this server refused"),
		("foreign-token-expiry", "adopts a foreign database's state once"),
		("no-such-check", "no integrity check is named"),
	];

	fresh(services).await?;

	for (check, reason) in refusals {
		let error = rerun(services, check)
			.await
			.err()
			.map(|error| error.to_string());

		assert!(
			error
				.as_deref()
				.is_some_and(|error| error.contains(reason)),
			"{check} must be refused for {reason:?}, not {error:?}"
		);
	}

	for marker in MARKERS {
		assert!(marker_present(services, marker).await?, "{marker} must stay stamped");
	}

	Ok(())
}

fn list_root(services: &Services) {
	let latest = PduCount::Normal(2).to_be_bytes();

	services.db["threadid_userids"].insert(&pdu_id(1), "@alice:localhost");
	services.db["threadactivityid_rootid"].insert(&pdu_id(2), pdu_id(1));
	services.db["threadrootid_latestcount"].insert(&pdu_id(1), latest);
}

fn set_root_latest(services: &Services, latest: &Value) {
	let thread = json!({ "m.relations": { "m.thread": { "count": 1, "latest_event": latest } } });
	let root = json!({ "room_id": "!thread:localhost", "unsigned": thread });

	services.db["pduid_pdu"].raw_put(pdu_id(1), Json(root));
}

fn set_root_count(services: &Services, count: u64) {
	let thread = json!({ "m.relations": { "m.thread": { "count": count } } });
	let root = json!({ "room_id": "!thread:localhost", "unsigned": thread });

	services.db["pduid_pdu"].raw_put(pdu_id(1), Json(root));
}

async fn root_count(services: &Services) -> Result<Value> {
	Ok(root_thread(services).await?["count"].clone())
}

async fn root_thread(services: &Services) -> Result<Value> {
	let root = services
		.timeline
		.get_pdu_json_from_id(&pdu_id(1))
		.await?;

	Ok(serde_json::to_value(root)?["unsigned"]["m.relations"]["m.thread"].clone())
}
