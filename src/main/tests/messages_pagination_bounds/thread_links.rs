use serde_json::value::to_raw_value;
use tuwunel_core::ruma::UserId;
use tuwunel_matrix::{event::Sticky, pdu::PduBuilder};
use tuwunel_service::rooms::timeline::THREAD_LINK_TYPE;

use super::{
	ACCESS_TOKEN, Client, PduCount, PduId, RawPduId, Result, RoomId, Services, assert_page,
	fixture, json, move_to_backfilled_position, page, register, send,
};

const FILTER: &str = r#"{"types":["io.mindroom.thread.link"]}"#;
const EXCLUDED: &str =
	r#"{"types":["io.mindroom.thread.link"],"not_types":["io.mindroom.thread.link"]}"#;
const FALLBACK: &str = r#"{"types":["io.mindroom.thread.link","m.room.encrypted"]}"#;

pub(super) async fn exercise(services: &Services, base: &str) -> Result {
	assert!(services.timeline.thread_link_index_ready());
	large_room(services, base).await?;
	visibility_and_ignore(services, base).await
}

async fn large_room(services: &Services, base: &str) -> Result {
	let (client, room) = fixture(services, base).await?;
	assert_page(&page(&client, &room, &[("dir", "b"), ("filter", FILTER)]).await?, &[], None);
	let old = send(&client, &room, THREAD_LINK_TYPE, "old").await?;
	let new = send(&client, &room, THREAD_LINK_TYPE, "new").await?;
	let normal =
		page(&client, &room, &[("dir", "b"), ("filter", FILTER), ("limit", "1")]).await?;
	assert_page(&normal, &[new.0.as_str()], Some(&new.1));

	client
		.put(&format!("rooms/{room}/redact/{}/redact-new", new.0), &json!({}))
		.await?;
	let create = services.timeline.first_pdu_in_room(&room).await?;
	move_to_backfilled_position(services, &room, &create.event_id, -40).await?;
	move_to_backfilled_position(services, &room, &old.0, -30).await?;

	// Re-keying models remote history without needing a federation peer. Rebuild
	// from stored PDUs as an upgrade or the admin command would.
	let timeline = services.db.get("pduid_pdu")?;
	let shortroomid = services.short.get_shortroomid(&room).await?;
	let mut txn = services.db.txn();
	for count in 20_000..25_000 {
		let id = RawPduId::from(PduId {
			shortroomid,
			count: PduCount::Normal(count),
		});
		let noise = json!({
			"event_id": format!("$noise-{count}"), "room_id": room,
			"sender": format!("@pagination:{}", services.globals.server_name()),
			"type": "m.room.message", "origin_server_ts": 1, "depth": 1,
			"hashes": {"sha256": "hash"}, "auth_events": [], "prev_events": [],
			"content": {"msgtype": "m.text", "body": "streaming edit"},
		});
		txn.insert_raw(timeline, id, serde_json::to_vec(&noise)?);
	}
	txn.execute();
	services
		.timeline
		.rebuild_thread_link_index()
		.await?;
	services.clear_cache().await;

	let expected = [new.0.as_str(), old.0.as_str()];
	for filter in [FILTER, FALLBACK] {
		let all = page(&client, &room, &[("dir", "b"), ("filter", filter)]).await?;
		assert_page(&all, &expected, None);
		assert_eq!(all["chunk"][0]["type"], THREAD_LINK_TYPE);
		assert_eq!(all["chunk"][0]["content"], json!({}));
		let next = page(&client, &room, &[
			("dir", "b"),
			("filter", filter),
			("from", &new.1),
			("limit", "1"),
		])
		.await?;
		assert_page(&next, &[old.0.as_str()], Some("-30"));
	}

	// In debug builds the full scan would panic decoding this non-link row.
	// Sparse reads must not touch it, even while exhausting the result set.
	let bad = RawPduId::from(PduId {
		shortroomid,
		count: PduCount::Normal(25_000),
	});
	timeline.insert(&bad, b"malformed non-link row");
	let sparse = page(&client, &room, &[("dir", "b"), ("filter", FILTER)]).await?;
	assert_page(&sparse, &expected, None);
	timeline.remove(&bad);

	// Without creation, even an empty filtered tail must retain the local edge.
	timeline.remove(
		&services
			.timeline
			.get_pdu_id(&create.event_id)
			.await?,
	);
	services.clear_cache().await;
	let empty = page(&client, &room, &[("dir", "b"), ("filter", EXCLUDED)]).await?;
	assert_page(&empty, &[], Some("-30"));
	for filter in [FILTER, FALLBACK] {
		let local = page(&client, &room, &[("dir", "b"), ("filter", filter)]).await?;
		assert_page(&local, &expected, Some("-30"));
		for from in ["-30", "-31"] {
			let at_edge =
				page(&client, &room, &[("dir", "b"), ("filter", filter), ("from", from)]).await?;
			assert_page(&at_edge, &[], None);
		}
	}
	Ok(())
}

async fn visibility_and_ignore(services: &Services, base: &str) -> Result {
	let alice = Client { services, base, token: ACCESS_TOKEN };
	let room = alice.create_room(&json!({
		"preset": "private_chat",
		"initial_state": [{"type": "m.room.history_visibility", "state_key": "", "content": {"history_visibility": "joined"}}],
	})).await?;
	let hidden = send(&alice, &room, THREAD_LINK_TYPE, "before-join").await?;
	let token = "thread-link-index-viewer-test-device";
	let bob_id = register(services, "linkviewer", token).await?;
	let bob = Client { services, base, token };
	alice.admit(&room, &bob, &bob_id).await?;
	let link = send(&alice, &room, THREAD_LINK_TYPE, "after-join").await?;
	let sticky = sticky_link(services, &room).await?;

	let get = async |filter: &str| page(&bob, &room, &[("dir", "b"), ("filter", filter)]).await;
	for filter in [FILTER, FALLBACK] {
		assert_page(&get(filter).await?, &[sticky.as_str(), link.0.as_str()], None);
	}
	let alice_id = format!("@pagination:{}", services.globals.server_name());
	bob.put(
		&format!("user/{bob_id}/account_data/m.ignored_user_list"),
		&json!({"ignored_users": {alice_id: {}}}),
	)
	.await?;
	for filter in [FILTER, FALLBACK] {
		// Sticky events honor ignores regardless of type; plain markers retain
		// ordinary custom-event ignore behavior.
		assert_page(&get(filter).await?, &[link.0.as_str()], None);
	}
	let sender_filter = json!({"types": [THREAD_LINK_TYPE], "senders": [bob_id]}).to_string();
	for filter in [EXCLUDED, &sender_filter] {
		assert_page(&get(filter).await?, &[], None);
	}
	let forward =
		page(&alice, &room, &[("dir", "f"), ("filter", FILTER), ("limit", "1")]).await?;
	assert_page(&forward, &[hidden.0.as_str()], Some(&hidden.1));
	let bounded =
		page(&alice, &room, &[("dir", "b"), ("filter", FILTER), ("to", &link.1)]).await?;
	let sticky_count = services
		.timeline
		.get_pdu_count(&sticky)
		.await?
		.to_string();
	assert_page(&bounded, &[sticky.as_str()], Some(&sticky_count));
	Ok(())
}

async fn sticky_link(services: &Services, room: &RoomId) -> Result<super::OwnedEventId> {
	let alice = UserId::parse(format!("@pagination:{}", services.globals.server_name()))?;
	let lock = services.state.mutex.lock(room).await;
	services
		.timeline
		.build_and_append_pdu(
			PduBuilder {
				event_type: THREAD_LINK_TYPE.into(),
				content: to_raw_value(&json!({"msc4354_sticky_key": "test"}))?.into(),
				sticky: Some(Sticky { duration_ms: 60_000 }),
				..PduBuilder::default()
			},
			&alice,
			room,
			&lock,
		)
		.await
}
