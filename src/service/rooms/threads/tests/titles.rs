use std::io::{Error as IoError, ErrorKind as IoErrorKind};

use futures::{TryStreamExt, stream};
use ruma::{EventId, event_id, room_id, user_id};
use serde_json::{Value, from_value, json, to_vec};
use tuwunel_core::{Error, Result, config::Figment, utils::result::NotFound};
use tuwunel_database::{Json, SEP};
use tuwunel_matrix::{Event, Pdu, PduCount, PduId, RawPduId, pdu::DELAY_ID};

use crate::{
	Services,
	migrations::MINDROOM_REBUILD_THREAD_TITLES,
	test_utils::{fixture, pdu_id, pdu_json},
};

const TITLES: &str = "threadrootid_titlecounts";

#[tokio::test]
async fn titles_use_normal_counts_not_append_order() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let root = event_id!("$root:example.com");
	store(services, pdu_id(1), &pdu(root, &json!({}))?);
	let newest = event_id!("$newest:example.com");
	let earlier = event_id!("$earlier:example.com");
	let backfilled = PduId {
		shortroomid: 1,
		count: PduCount::Backfilled(-2),
	}
	.into();

	for (id, event_id) in [
		(pdu_id(256), newest),
		(pdu_id(255), earlier),
		(backfilled, event_id!("$backfill:example.com")),
	] {
		let mut event = pdu(event_id, &title(root))?;
		event.unsigned = Some(ruma::serde::Raw::from_json_string(
			json!({"transaction_id": "private", DELAY_ID: "private"}).to_string(),
		)?);
		store(services, id, &event);
		services
			.threads
			.add_to_thread(root, id, &event)
			.await?;
	}

	assert_eq!(keys(services).await?, [key(pdu_id(1), 255), key(pdu_id(1), 256)]);
	let titles: Vec<_> = services
		.threads
		.thread_titles(pdu_id(1), 2)
		.map_ok(|(count, pdu)| {
			let unsigned = pdu.get_unsigned_as_value();
			assert!(unsigned.get("transaction_id").is_none());
			assert!(unsigned.get(DELAY_ID).is_none());
			(count, pdu.event_id)
		})
		.try_collect()
		.await?;
	assert_eq!(titles, [
		(PduCount::Normal(256), newest.to_owned()),
		(PduCount::Normal(255), earlier.to_owned())
	]);
	Ok(())
}

#[tokio::test]
async fn only_live_non_state_plaintext_title_notices_are_indexed() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let root = event_id!("$root:example.com");
	store(services, pdu_id(1), &pdu(root, &json!({}))?);
	let title_id = event_id!("$title:example.com");
	let plain = pdu(title_id, &title(root))?;
	let mut escaped = plain.clone();
	escaped.content = ruma::serde::Raw::from_json_string(
		serde_json::to_string(&title(root))?
			.replace("io.mindroom.thread_summary", r"\u0069o.mindroom.thread_summary"),
	)?;
	let mut state = plain.clone();
	state.state_key = Some("".into());
	let mut encrypted = plain.clone();
	encrypted.kind = ruma::events::TimelineEventType::RoomEncrypted;
	let mut redacted = plain;
	redacted.unsigned =
		Some(ruma::serde::Raw::from_json_string(r#"{"redacted_because":{}}"#.into())?);
	let mut text = title(root);
	text["msgtype"] = json!("m.text");
	let mut notice = title(root);
	notice["io.mindroom.thread_summary"] = json!(false);

	for (count, event) in [
		(2, &escaped),
		(3, &state),
		(4, &encrypted),
		(5, &redacted),
		(6, &pdu(title_id, &text)?),
		(7, &pdu(title_id, &notice)?),
	] {
		services
			.threads
			.add_to_thread(root, pdu_id(count), event)
			.await?;
	}
	assert_eq!(keys(services).await?, [key(pdu_id(1), 2)]);
	Ok(())
}

#[tokio::test]
async fn redactions_remove_titles_even_without_a_summary_rewrite() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let root = event_id!("$root:example.com");
	let reply = event_id!("$reply:example.com");
	let stale = key(pdu_id(1), 3);
	let _lock = services
		.state
		.mutex
		.lock(room_id!("!thread:example.com"))
		.await;
	for (count, remaining) in
		[(None, vec![stale.clone()]), (Some(0), vec![stale.clone()]), (Some(1), vec![])]
	{
		let mut pdu = pdu(root, &json!({}))?;
		pdu.unsigned = count.map(|count| ruma::serde::Raw::from_json_string(json!({
			"m.relations":{"m.thread":{"count":count,"latest_event":{"event_id":"$different:example.com"}}},
		}).to_string())).transpose()?;
		store(services, pdu_id(1), &pdu);
		services.db[TITLES].insert(&key(pdu_id(1), 2), []);
		services.db[TITLES].insert(&stale, []);
		if count.is_none() {
			services.db["pduid_pdu"].remove(&pdu_id(1));
		}
		if count == Some(1) {
			let damaged = [pdu_id(1).as_bytes(), b"damaged"].concat();
			services.db[TITLES].insert(&damaged, []);
		}
		let redaction = services
			.threads
			.redacted_reply_root(root, &pdu_id(2), reply)
			.await
			.expect("indexed title removal");
		let mut txn = services.db.txn();
		services
			.threads
			.stage_redacted_root(&mut txn, &redaction);
		txn.execute();
		assert_eq!(keys(services).await?, remaining);
	}
	Ok(())
}

#[tokio::test]
async fn adopted_titles_are_indexed_and_room_deletion_is_scoped() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let room = room_id!("!thread:example.com");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await;
	let id = |count| {
		PduId {
			shortroomid,
			count: PduCount::Normal(count),
		}
		.into()
	};
	let root = event_id!("$root:example.com");
	let child = pdu(event_id!("$child:example.com"), &title(root))?;
	let nested_root = pdu(
		root,
		&json!({"m.relates_to":{"rel_type":"m.thread","event_id":"$outer:example.com"}}),
	)?;
	store(services, id(1), &nested_root);
	store(services, id(2), &child);
	services
		.pdu_metadata
		.add_relation(PduCount::Normal(2), PduCount::Normal(1));
	services
		.threads
		.add_to_thread(root, id(2), &child)
		.await?;
	assert_eq!(keys(services).await?, Vec::<Vec<u8>>::new());

	let guard = services.state.mutex.lock(room).await;
	store(services, id(1), &pdu(root, &json!({}))?);
	services.threads.adopt_replies(root).await?;
	drop(guard);
	let adopted = key(id(1), 2);
	assert_eq!(keys(services).await?, std::slice::from_ref(&adopted));

	// The relation count matches the root, but the event names a different root.
	let unrelated =
		pdu(event_id!("$unrelated:example.com"), &title(event_id!("$other:example.com")))?;
	store(services, id(3), &unrelated);
	services
		.pdu_metadata
		.add_relation(PduCount::Normal(3), PduCount::Normal(1));
	let broken_key = [PduCount::Normal(1).to_be_bytes().as_slice(), b"broken"].concat();
	services.db["tofrom_relation"].insert(&broken_key, []);
	services.db["pduid_pdu"].insert(&id(4), br#"{"io.mindroom.thread_summary": }"#);
	services
		.pdu_metadata
		.add_relation(PduCount::Normal(4), PduCount::Normal(1));
	services.db[TITLES].remove(&adopted);
	services.db[TITLES].insert(&key(id(1), 99), []);
	services.threads.rebuild_thread_titles().await?;
	assert_eq!(keys(services).await?, std::slice::from_ref(&adopted));

	let other_room = PduId {
		shortroomid: shortroomid.saturating_add(1),
		count: PduCount::Normal(1),
	}
	.into();
	let keep = key(other_room, 2);
	services.db[TITLES].insert(&keep, []);
	services
		.threads
		.delete_all_rooms_threads(room)
		.await?;
	assert!(
		services.db[TITLES]
			.exists(&adopted)
			.await
			.is_not_found()
	);
	assert_eq!(keys(services).await?, [keep]);
	Ok(())
}

#[tokio::test]
async fn rebuild_reads_leading_records_and_stamps_title_marker() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let root = event_id!("$root:example.com");
	let mut root_pdu = pdu(root, &json!({}))?;
	root_pdu.unsigned = Some(ruma::serde::Raw::from_json_string(
		r#"{"m.relations":{"m.thread":{"count":1}}}"#.into(),
	)?);
	let mut row = to_vec(&root_pdu)?;
	row.push(SEP);
	row.extend_from_slice(b"trailing record");
	services.db["pduid_pdu"].insert(&pdu_id(1), row);
	services.db["threadid_userids"].insert(&pdu_id(1), "@writer:example.com");

	let child = pdu(event_id!("$title:example.com"), &title(root))?;
	let mut row = to_vec(&child)?;
	row.push(SEP);
	services.db["pduid_pdu"].insert(&pdu_id(2), row);
	services
		.pdu_metadata
		.add_relation(PduCount::Normal(2), PduCount::Normal(1));
	services.threads.rebuild_thread_titles().await?;
	assert_eq!(keys(services).await?, [key(pdu_id(1), 2)]);
	services.db["global"]
		.exists(MINDROOM_REBUILD_THREAD_TITLES)
		.await?;
	Ok(())
}

#[tokio::test]
async fn rebuild_clears_titles_before_opening_root_cursor() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let titles = &services.db[TITLES];
	let stale = key(pdu_id(1), 2);
	titles.insert(&stale, []);
	services
		.threads
		.rebuild_thread_titles_from(|| {
			assert!(
				titles.exists_blocking(&stale).is_missing(),
				"title index was not cleared before opening the roots cursor",
			);
			services.db["threadid_userids"].raw_keys()
		})
		.await
}

#[tokio::test]
async fn rebuild_skips_damaged_rows_but_stops_at_first_storage_error() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let roots = &services.db["threadid_userids"];
	let pdus = &services.db["pduid_pdu"];
	roots.insert(b"malformed", []);
	for (count, row) in [
		(1, b"{not JSON}".as_slice()),
		(2, br#"{"unsigned":{"m.relations":{"m.thread":{"count":1}}}}"#.as_slice()),
	] {
		roots.insert(&pdu_id(count), []);
		pdus.insert(&pdu_id(count), row);
	}
	// A malformed ID must not be treated like an omitted ID and index the title.
	roots.insert(&pdu_id(3), []);
	pdus.raw_put(
		pdu_id(3),
		Json(json!({
			"room_id": "!thread:example.com", "event_id": "not-an-event-id",
			"unsigned": {"m.relations": {"m.thread": {"count": 1}}},
		})),
	);
	let child = pdu(event_id!("$title:example.com"), &title(event_id!("$root:example.com")))?;
	store(services, pdu_id(4), &child);
	services
		.pdu_metadata
		.add_relation(PduCount::Normal(4), PduCount::Normal(3));
	services.threads.rebuild_thread_titles().await?;
	assert_eq!(keys(services).await?, Vec::<Vec<u8>>::new());
	let global = &services.db["global"];
	global
		.exists(MINDROOM_REBUILD_THREAD_TITLES)
		.await?;

	// Model a RocksDB cursor that cannot advance after a bad block read.
	let mut reads = 0;
	let failing_roots = stream::poll_fn(|_| {
		reads += 1;
		assert_eq!(reads, 1, "a failed cursor must not be polled again");
		let error = Error::from(IoError::new(IoErrorKind::InvalidData, "bad block"));
		std::task::Poll::Ready(Some(Err(error)))
	});
	let result = services
		.threads
		.rebuild_thread_titles_from(|| failing_roots)
		.await;
	let Err(Error::Io(error)) = result else { panic!("got {result:?}") };
	assert_eq!(error.kind(), IoErrorKind::InvalidData);
	assert!(
		global
			.exists(MINDROOM_REBUILD_THREAD_TITLES)
			.await
			.is_not_found()
	);
	Ok(())
}

fn pdu(id: &EventId, content: &Value) -> Result<Pdu> {
	Ok(from_value(pdu_json(
		id,
		room_id!("!thread:example.com"),
		user_id!("@writer:example.com"),
		"m.room.message",
		content,
	))?)
}

fn title(root: &EventId) -> Value {
	json!({"msgtype":"m.notice", "body":"topic", "io.mindroom.thread_summary":{},
		"m.relates_to":{"rel_type":"m.thread","event_id":root}})
}

fn store(services: &Services, id: RawPduId, pdu: &Pdu) {
	services.db["eventid_pduid"].insert(pdu.event_id.as_bytes(), id.as_bytes());
	services.db["pduid_pdu"].raw_put(id, Json(pdu));
}

fn key(root: RawPduId, count: u64) -> Vec<u8> { [root.as_bytes(), &count.to_be_bytes()].concat() }

async fn keys(services: &Services) -> Result<Vec<Vec<u8>>> {
	services.db[TITLES]
		.raw_keys()
		.map_ok(<[u8]>::to_vec)
		.try_collect()
		.await
}
