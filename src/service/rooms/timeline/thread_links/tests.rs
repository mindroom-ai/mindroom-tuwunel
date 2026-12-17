use std::sync::atomic::Ordering;

use futures::{TryStreamExt, stream};
use ruma::{CanonicalJsonObject, RoomId, UserId, event_id, room_id, user_id};
use serde_json::{from_value, json, to_value, to_vec};
use tuwunel_core::{Result, config::Figment, err, result::NotFound};
use tuwunel_matrix::{PduCount, PduId, RawPduId};

use super::{THREAD_LINK_PDUIDS, THREAD_LINK_TYPE};
use crate::{
	Services,
	integrity::short_ids::rooms::census,
	migrations::{MINDROOM_REBUILD_THREAD_LINKS, fresh, marker_present, migrate, migrations},
	test_utils::{fixture, pdu_id, pdu_json},
};

fn identities() -> (&'static RoomId, &'static UserId) {
	(room_id!("!links:localhost"), user_id!("@sender:localhost"))
}

#[tokio::test]
async fn timeline_writes_and_deletes_maintain_the_sparse_keys() -> Result {
	let Some(fixture) = fixture(Figment::new()).await? else { return Ok(()) };
	let services = &fixture.services;
	let (room, sender) = identities();
	let timeline = &services.timeline;
	let normal = pdu_id(3);
	let old: RawPduId = PduId {
		shortroomid: 1,
		count: PduCount::Backfilled(-4),
	}
	.into();
	let link = event_id!("$link:localhost");
	let backfill = event_id!("$old:localhost");
	let link_json = pdu_json(link, room, sender, THREAD_LINK_TYPE, &json!({}));
	let old_json = pdu_json(backfill, room, sender, THREAD_LINK_TYPE, &json!({}));
	let envelope = pdu_json(
		event_id!("$enc:localhost"),
		room,
		sender,
		"m.room.encrypted",
		&json!({
			"io.mindroom.suppress_push": true,
			"m.relates_to": {"rel_type": "m.reference", "event_id": link},
		}),
	);
	let encrypted = pdu_id(4);
	services.db["roomid_shortroomid"].insert(room, 1_u64.to_be_bytes());
	for (key, event) in [(normal, link_json), (encrypted, envelope)] {
		let pdu = from_value(event.clone())?;
		timeline.append_pdu_json(&key, &pdu, &from_value(event)?);
	}
	timeline.prepend_backfill_pdu(&old, room, backfill, 1, &from_value(old_json)?);
	assert_eq!(keys(services).await?, [old, normal]);
	assert!(
		timeline
			.thread_links_rev(sender, room, PduCount::max())
			.is_none()
	);

	timeline.mark_thread_link_index_ready();
	for (from, expected) in [
		(PduCount::max(), vec![normal.pdu_count(), old.pdu_count()]),
		(normal.pdu_count(), vec![old.pdu_count()]),
		(old.pdu_count(), vec![]),
	] {
		let got: Vec<_> = timeline
			.thread_links_rev(sender, room, from)
			.unwrap()
			.map_ok(|(count, _)| count)
			.try_collect()
			.await?;
		assert_eq!(got, expected);
	}

	assert_eq!(
		timeline
			.purge_history(room, normal.pdu_count(), true)
			.await?,
		1
	);
	assert_eq!(keys(services).await?, [normal]);
	timeline.delete_pdus(room).await?;
	assert_eq!(keys(services).await?, []);

	// A room purge also removes residue with no primary row, without touching
	// the next room's prefix.
	let neighbor = RawPduId::from(PduId {
		shortroomid: 2,
		count: normal.pdu_count(),
	});
	let links = &services.db[THREAD_LINK_PDUIDS];
	links.insert(&normal, []);
	links.insert(&neighbor, []);
	let lock = services.state.mutex.lock(room).await;
	services
		.delete
		.delete_room(room, false, lock)
		.await?;
	assert_eq!(keys(services).await?, [neighbor]);
	Ok(())
}

#[tokio::test]
async fn live_rebuild_unstamps_and_falls_back_until_a_successful_retry() -> Result {
	let config = Figment::new().merge(("admin.room.create", false));
	let Some(fixture) = fixture(config).await? else { return Ok(()) };
	let services = &fixture.services;
	let (room, sender) = identities();
	let timeline = &services.timeline;
	let marker = MINDROOM_REBUILD_THREAD_LINKS;
	fresh(services).await?;
	assert!(timeline.thread_link_index_ready());
	assert!(marker_present(services, marker).await?);

	let links = &services.db[THREAD_LINK_PDUIDS];
	let pdus = &services.db["pduid_pdu"];
	let legacy = pdu_id(3);
	let stale = pdu_id(9);
	let link = event_id!("$escaped:localhost");
	let value = pdu_json(link, room, sender, THREAD_LINK_TYPE, &json!({}));
	let bytes = to_value(value)?.to_string().replace(
		r#""type":"io.mindroom.thread.link""#,
		r#""\u0074ype":"io.mindroom.thread.lin\u006b""#,
	);
	assert!(bytes.contains(r"\u006b"));
	services.db["roomid_shortroomid"].insert(room, 1_u64.to_be_bytes());
	links.insert(&stale, []);

	let failed = timeline
		.rebuild_thread_links_from(|| {
			stream::once(async {
				assert!(links.get(&stale).await.is_not_found());
				assert!(!marker_present(services, marker).await?);
				assert!(!timeline.thread_link_index_ready());
				assert!(
					timeline
						.thread_links_rev(sender, room, PduCount::max())
						.is_none()
				);
				// A legacy write made after clearing must be seen on a fresh scan.
				pdus.insert(&legacy, &bytes);
				let found: Vec<_> = timeline
					.pdus_rev(Some(sender), room, None)
					.map_ok(|(_, pdu)| pdu.event_id)
					.try_collect()
					.await?;
				assert_eq!(found, [link.to_owned()]);
				Err(err!(Database("test cursor I/O failure")))
			})
		})
		.await;
	assert!(
		failed
			.unwrap_err()
			.to_string()
			.contains("test cursor I/O failure")
	);
	assert!(!marker_present(services, marker).await?);
	assert!(!timeline.thread_link_index_ready());

	pdus.insert(&pdu_id(4), br#"{"type":"io.mindroom.thread.link","content":}"#);
	pdus.insert(
		&pdu_id(5),
		to_vec(&pdu_json(
			event_id!("$other:localhost"),
			room,
			sender,
			"m.room.message",
			&json!({"body": THREAD_LINK_TYPE}),
		))?,
	);
	migrate(services, false).await?;
	assert!(timeline.thread_link_index_ready());
	assert!(marker_present(services, marker).await?);
	assert_eq!(keys(services).await?, [legacy]);

	links.remove(&legacy);
	migrate(services, false).await?;
	assert!(keys(services).await?.is_empty(), "a stamped startup must not rescan history");
	timeline.rebuild_thread_link_index().await?;
	assert_eq!(keys(services).await?, [legacy]);
	Ok(())
}

#[tokio::test]
async fn startup_without_migrations_uses_the_stamp_only_when_the_column_exists() -> Result {
	let config = Figment::new()
		.merge(("admin.room.create", false))
		.merge(("database_migrations", false));
	let Some(fixture) = fixture(config).await? else { return Ok(()) };
	let services = &fixture.services;
	let (room, sender) = identities();
	let timeline = &services.timeline;
	fresh(services).await?;
	services.db["global"].remove(MINDROOM_REBUILD_THREAD_LINKS);
	timeline
		.thread_link_index_ready
		.store(false, Ordering::Release);
	migrations(services).await?;
	assert!(!timeline.thread_link_index_ready());

	let event = event_id!("$legacy:localhost");
	let json: CanonicalJsonObject =
		from_value(pdu_json(event, room, sender, THREAD_LINK_TYPE, &json!({})))?;
	services.db["roomid_shortroomid"].insert(room, 1_u64.to_be_bytes());
	timeline.append_pdu_json(&pdu_id(1), &from_value(to_value(&json)?)?, &json);
	services.db["global"].insert(MINDROOM_REBUILD_THREAD_LINKS, []);
	migrations(services).await?;
	assert!(timeline.thread_link_index_ready());

	let old = fixture
		.read_only_without_column(THREAD_LINK_PDUIDS)
		.await?;
	let timeline = &old.services.timeline;
	timeline.mark_thread_link_index_ready();
	assert!(!timeline.thread_link_index_ready());
	assert!(
		timeline
			.thread_links_rev(sender, room, PduCount::max())
			.is_none()
	);
	let found: Vec<_> = timeline
		.pdus_rev(Some(sender), room, None)
		.map_ok(|(_, pdu)| pdu.event_id)
		.try_collect()
		.await?;
	assert_eq!(found, [event.to_owned()]);
	assert!(census(&old.services).await?.candidates.is_empty());
	Ok(())
}

async fn keys(services: &Services) -> Result<Vec<RawPduId>> {
	services.db[THREAD_LINK_PDUIDS]
		.raw_stream()
		.map_ok(|(key, value)| {
			assert_eq!(value, b"");
			RawPduId::from(key)
		})
		.try_collect()
		.await
}
