use std::{io, sync::Arc, task::Poll};

use futures::stream;
use ruma::{event_id, events::StateEventType, room_id, user_id};
use serde_json::{from_value, json};
use tuwunel_core::{Error, config::Figment};
use tuwunel_database::Json;

use super::*;
use crate::{
	Services,
	rooms::threads::TITLE_COUNTS,
	test_utils::{compress_state, fixture, pdu_json, save_room_state, with_state_key},
};

#[tokio::test]
async fn title_in_relation_window_beats_stale_index() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let mut root = seed_preview_thread(services).await?;
	let root_id = services
		.timeline
		.get_pdu_id(root.event_id())
		.await?;
	let (_, indexed) = services
		.threads
		.thread_titles(root_id, PREVIEW_ROWS)
		.boxed()
		.next()
		.await
		.expect("old title is indexed")?;
	assert_eq!(indexed.event_id(), event_id!("$old-title:localhost"));

	assert_previews(services, &mut root).await
}

#[tokio::test]
async fn title_previews_on_read_only_pre_upgrade_database() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let mut root = seed_preview_thread(&fixture.services).await?;
	let pre_upgrade = fixture
		.read_only_without_column(TITLE_COUNTS)
		.await?;
	let services = &pre_upgrade.services;
	assert!(services.db.is_read_only());
	assert!(!services.db.engine.has_cf(TITLE_COUNTS));
	let root_id = services
		.timeline
		.get_pdu_id(root.event_id())
		.await?;
	assert!(
		services
			.threads
			.thread_titles(root_id, PREVIEW_ROWS)
			.boxed()
			.next()
			.await
			.is_none()
	);
	crate::integrity::short_ids::rooms::inspect(services).await?;

	assert_previews(services, &mut root).await
}

#[tokio::test]
async fn thread_bundles_skip_undecodable_children() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let rows = u64::try_from(PREVIEW_ROWS).expect("preview row limit fits in u64");
	let (root_id, mut root) = seed_preview_root(services, rows + 3).await?;
	let writer = user_id!("@writer:localhost");
	let reader = user_id!("@reader:localhost");
	let old_title = event_id!("$old-title:localhost");
	let reply = event_id!("$reply:localhost");
	let damaged = event_id!("$damaged:localhost");

	store_preview_child(services, root_id, 3, old_title, writer, Child::Title);
	// Put the valid title outside the native relation window so the preview
	// must also skip the damaged row in the title index.
	for count in 4..4 + rows {
		let event = EventId::parse(format!("$reply-{count}:localhost"))?;
		store_preview_child(services, root_id, count, &event, writer, Child::Reply);
	}
	store_preview_child(services, root_id, rows + 4, reply, writer, Child::Reply);
	let newest = rows + 5;
	store_preview_child(services, root_id, newest, damaged, writer, Child::Title);
	let id = crate::rooms::threads::activity_key(root_id, PduCount::Normal(newest));
	services.db["pduid_pdu"].insert(&id, b"{not JSON}");
	root.unsigned = Some(
		to_raw_value(&json!({"m.relations": {"m.thread": {
			"count": rows + 3, "latest_event": { "event_id": damaged, "sender": writer },
		}}}))?
		.into(),
	);

	services
		.pdu_metadata
		.bundle_thread_for(reader, &mut root)
		.await;
	services
		.pdu_metadata
		.bundle_thread_previews(reader, &mut root)
		.await?;
	let unsigned = root.get_unsigned_as_value();
	let thread = &unsigned["m.relations"]["m.thread"];
	assert_eq!(thread["latest_event"]["event_id"], reply.as_str());
	assert_eq!(thread[REPLY]["event_id"], reply.as_str());
	assert_eq!(thread[TITLE]["event_id"], old_title.as_str());
	Ok(())
}

#[tokio::test]
async fn thread_bundle_walk_stops_on_first_storage_error() {
	let mut polls = 0;
	let failed_cursor = stream::poll_fn(|_| {
		polls += 1;
		assert_eq!(polls, 1, "a failed cursor must not be polled again");
		let error = Error::from(io::Error::new(io::ErrorKind::InvalidData, "bad block"));
		Poll::Ready(Some(Err::<(), _>(error)))
	});
	assert!(
		until_read_error(failed_cursor)
			.boxed()
			.next()
			.await
			.is_none()
	);
}

#[tokio::test]
async fn selective_purge_rejects_a_damaged_retained_root_mapping() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let (root_id, root) = seed_preview_root(services, 1).await?;
	let title = event_id!("$title:remote.example");
	store_preview_child(
		services,
		root_id,
		3,
		title,
		user_id!("@writer:remote.example"),
		Child::Title,
	);
	services.db["eventid_pduid"].insert(root.event_id().as_bytes(), b"bad mapping");

	// Leave the local root in the timeline while attempting to purge its remote title.
	let error = services
		.timeline
		.purge_history(root.room_id(), PduCount::Normal(4), false)
		.await
		.expect_err("a malformed root mapping must abort the purge");
	assert!(error.to_string().contains("timeline position"), "{error}");
	let id = services.timeline.get_pdu_id(title).await?;
	assert_eq!(
		services
			.timeline
			.get_pdu_from_id(&id)
			.await?
			.event_id(),
		title
	);
	let key = [root_id.as_bytes(), &3_u64.to_be_bytes()].concat();
	services.db[TITLE_COUNTS].exists(&key).await?;
	Ok(())
}

#[tokio::test]
async fn selective_purge_preserves_local_previews_and_purging_root_clears_titles() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let rows = u64::try_from(PREVIEW_ROWS).expect("preview row limit fits in u64");
	let (root_id, mut root) = seed_preview_root(services, rows + 2).await?;
	let writer = user_id!("@writer:localhost");
	let remote = user_id!("@writer:remote.example");
	let store = |count, child: &EventId, sender, kind| {
		store_preview_child(services, root_id, count, child, sender, kind);
	};
	let old_title = event_id!("$old-title:localhost");
	store(3, old_title, writer, Child::Title);
	for pos in 0..rows {
		let remote_title = EventId::parse(format!("$remote-title-{pos}:remote.example"))?;
		store(4 + pos, &remote_title, remote, Child::Title);
	}
	let reply = event_id!("$reply:localhost");
	store(4 + rows, reply, writer, Child::Reply);

	// Purging a relation child leaves native rows dangling under the surviving root,
	// so the old local title still needs the separate title index.
	let purged = services
		.timeline
		.purge_history(root.room_id(), PduCount::Normal(4 + rows), false)
		.await?;
	assert_eq!(purged, PREVIEW_ROWS);
	services
		.pdu_metadata
		.bundle_thread_previews(user_id!("@reader:localhost"), &mut root)
		.await?;
	let unsigned = root.get_unsigned_as_value();
	let thread = &unsigned["m.relations"]["m.thread"];
	assert_eq!(thread[TITLE]["event_id"], old_title.as_str());
	assert_eq!(thread[REPLY]["event_id"], reply.as_str());

	// Only the root is removed; the title PDU survives but its index key must go.
	assert_eq!(
		services
			.timeline
			.purge_history(root.room_id(), PduCount::Normal(3), true)
			.await?,
		1
	);
	services.timeline.get_pdu_id(old_title).await?;
	assert!(
		services.db[TITLE_COUNTS]
			.raw_keys()
			.boxed()
			.next()
			.await
			.is_none()
	);
	Ok(())
}

async fn seed_preview_thread(services: &Services) -> Result<Pdu> {
	let (root_id, root) = seed_preview_root(services, 3).await?;
	// A downgraded writer added the newer title without indexing it.
	for (count, child, kind) in [
		(3, event_id!("$old-title:localhost"), Child::Title),
		(4, event_id!("$new-title:localhost"), Child::UnindexedTitle),
		(5, event_id!("$reply:localhost"), Child::Reply),
	] {
		store_preview_child(services, root_id, count, child, user_id!("@writer:localhost"), kind);
	}
	Ok(root)
}

async fn seed_preview_root(services: &Services, replies: u64) -> Result<(RawPduId, Pdu)> {
	let root = event_id!("$root:localhost");
	let room = room_id!("!thread:localhost");
	let writer = user_id!("@writer:localhost");
	let history = event_id!("$history:localhost");
	let shortroomid = services
		.short
		.get_or_create_shortroomid(room)
		.await;
	let id = |count| {
		RawPduId::from(PduId {
			shortroomid,
			count: PduCount::Normal(count),
		})
	};
	store_preview_pdu(
		services,
		id(1),
		history,
		with_state_key(
			pdu_json(
				history,
				room,
				writer,
				"m.room.history_visibility",
				&json!({ "history_visibility": "world_readable" }),
			),
			"",
		),
	);
	let state =
		compress_state(services, &StateEventType::RoomHistoryVisibility, "", history).await;
	save_room_state(services, room, Arc::new([state].into())).await?;

	let mut event = pdu_json(root, room, writer, "m.room.message", &json!({}));
	event["unsigned"] = json!({"m.relations": {"m.thread": {"count": replies}}});
	let root_id = id(2);
	store_preview_pdu(services, root_id, root, event.clone());
	Ok((root_id, from_value(event)?))
}

#[derive(Clone, Copy)]
enum Child {
	Reply,
	Title,
	UnindexedTitle,
}

fn store_preview_child(
	services: &Services,
	root: RawPduId,
	count: u64,
	child: &EventId,
	sender: &UserId,
	kind: Child,
) {
	let count = PduCount::Normal(count);
	let id = crate::rooms::threads::activity_key(root, count);
	let mut content = json!({ "msgtype": "m.text", "body": child.as_str(),
		"m.relates_to": { "rel_type": "m.thread", "event_id": "$root:localhost" } });
	if !matches!(kind, Child::Reply) {
		content["msgtype"] = json!("m.notice");
		content["io.mindroom.thread_summary"] = json!(true);
	}
	store_preview_pdu(
		services,
		id,
		child,
		pdu_json(child, room_id!("!thread:localhost"), sender, "m.room.message", &content),
	);
	services
		.pdu_metadata
		.add_relation(count, root.pdu_count());
	if matches!(kind, Child::Title) {
		let key = [root.as_bytes(), &count.to_be_bytes()].concat();
		services.db[TITLE_COUNTS].insert(&key, []);
	}
}

fn store_preview_pdu(services: &Services, id: RawPduId, event: &EventId, pdu: Value) {
	services.db["eventid_pduid"].insert(event.as_bytes(), id.as_bytes());
	services.db["pduid_pdu"].raw_put(id, Json(pdu));
}

async fn assert_previews(services: &Services, root: &mut Pdu) -> Result {
	services
		.pdu_metadata
		.bundle_thread_previews(user_id!("@reader:localhost"), root)
		.await?;
	let unsigned = root.get_unsigned_as_value();
	let thread = &unsigned["m.relations"]["m.thread"];
	assert_eq!(thread[TITLE]["event_id"], "$new-title:localhost");
	assert_eq!(thread[REPLY]["event_id"], "$reply:localhost");
	Ok(())
}
