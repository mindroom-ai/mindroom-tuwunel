#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, RoomId},
};
use tuwunel_service::Services;

#[path = "support/filtered_state.rs"]
mod fixture;
mod support;

use fixture::{Client, router, types_query};
use support::Harness;

const ENCRYPTION: &str = "m.room.encryption";
const SELECTED: &str = "com.example.selected";
const SKIPPED: &str = "com.example.skipped";
const KEY: &str = "slot";

#[test]
fn filtered_state_fails_closed_only_within_its_integrity_scope() -> Result {
	Harness::new("filtered-state-faults", [])?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let owner = Client::new(&router, &services, "owner").await?;
		check_visibility_faults(&services, &owner).await?;
		let room = owner.create_room(true).await?;
		let selected = owner
			.put_state(&room, SELECTED, KEY, json!({"value": 1}))
			.await;
		owner
			.put_state(&room, SKIPPED, KEY, json!({"value": 2}))
			.await;
		let event_id = EventId::parse(selected["event_id"].as_str().expect("event ID"))?;
		let selected = types_query(&[SELECTED]);
		let skipped = types_query(&[SKIPPED]);
		let empty = types_query(&[]);
		let (status, baseline) = owner.get_state(&room, &skipped).await;
		assert_eq!(status, StatusCode::OK, "{baseline}");
		assert_eq!(baseline.as_array().expect("state array").len(), 1);
		assert_eq!(baseline[0]["unsigned"]["membership"], "join");
		let (status, selected_baseline) = owner.get_state(&room, &selected).await;
		assert_eq!(status, StatusCode::OK, "{selected_baseline}");
		assert_eq!(
			selected_baseline
				.as_array()
				.expect("state array")
				.len(),
			1
		);

		let statehash = services
			.state
			.get_room_shortstatehash(&room)
			.await?;
		let snapshot =
			Row::read(&services, "shortstatehash_statediff", statehash.to_be_bytes()).await?;
		let request = (&owner, room.as_ref());
		clear_state_cache(&services);
		snapshot
			.check(
				&services,
				request,
				&[Some(b"bad"), None, Some(&statehash.to_be_bytes())],
				&[(&empty, None), (&selected, None)],
			)
			.await;

		let encryption = types_query(&[ENCRYPTION]);
		let (status, body) = owner.get_state(&room, &encryption).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		let encryption_id = body[0]["event_id"].as_str().expect("encryption event ID");
		let encryption_id = EventId::parse(encryption_id)?;
		let encryption_position =
			Row::read(&services, "eventid_pduid", encryption_id.as_bytes()).await?;
		encryption_position.write(&services, Some(b"bad"));
		assert_read(request, &encryption, None, "selected encryption position").await;
		assert_read(request, &empty, Some(&json!([])), "unselected encryption position").await;
		let (status, body) = owner.get_state(&room, &skipped).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(body[0]["event_id"], baseline[0]["event_id"]);
		assert!(body[0]["unsigned"].get("membership").is_none(), "{body}");
		encryption_position.write(&services, Some(&encryption_position.original));

		let state_key = services
			.short
			.get_shortstatekey(&SELECTED.into(), KEY)
			.await?;
		let reverse_key =
			Row::read(&services, "shortstatekey_statekey", state_key.to_be_bytes()).await?;
		reverse_key
			.check(
				&services,
				request,
				&[
					None,
					Some(b"missing separator"),
					Some(b"type\xffkey\xfftrailing"),
					Some(b"\xfe\xffkey"),
					Some(b"type\xff\xfe"),
				],
				&[(&selected, None), (&skipped, None)],
			)
			.await;
		// A validly encoded but conflicting reverse slot also breaks classification.
		let other_key = services
			.short
			.get_shortstatekey(&SKIPPED.into(), KEY)
			.await?;
		let other =
			Row::read(&services, "shortstatekey_statekey", other_key.to_be_bytes()).await?;
		other
			.check(&services, request, &[Some(&reverse_key.original)], &[(&skipped, None)])
			.await;

		let shorteventid = services.short.get_shorteventid(&event_id).await?;
		let reverse_event =
			Row::read(&services, "shorteventid_eventid", shorteventid.to_be_bytes()).await?;
		let scoped = [(&*selected, None), (&*skipped, Some(&baseline))];
		reverse_event
			.check(
				&services,
				request,
				&[None, Some(b"$bad\xff"), Some(b"not-an-event-id")],
				&scoped,
			)
			.await;

		let position = Row::read(&services, "eventid_pduid", event_id.as_bytes()).await?;
		let pdu = Row::read(&services, "pduid_pdu", &position.original).await?;
		position
			.check(&services, request, &[Some(b"bad")], &scoped)
			.await;
		services.db["eventid_outlierpdu"].insert(event_id.as_bytes(), &pdu.original);
		// An outlier may not mask either damage to the position or a missing accepted row.
		position
			.check(&services, request, &[Some(b"bad")], &scoped)
			.await;
		let mut trailing = pdu.original.clone();
		trailing.extend_from_slice(b"{}");
		pdu.check(&services, request, &[None, Some(b"not JSON"), Some(&trailing)], &scoped)
			.await;
		for (field, wrong) in [
			("event_id", json!("$wrong:localhost")),
			("room_id", json!("!wrong:localhost")),
			("type", json!(SKIPPED)),
			("state_key", json!("wrong")),
			("state_key", Value::Null),
		] {
			let mut changed: Value = serde_json::from_slice(&pdu.original)?;
			changed[field] = wrong;
			pdu.check(&services, request, &[Some(&serde_json::to_vec(&changed)?)], &scoped)
				.await;
		}

		// With no position, outlier storage is the authoritative copy.
		position.write(&services, None);
		pdu.write(&services, None);
		assert_read(request, &selected, Some(&selected_baseline), "outlier-only state").await;
		let outlier = Row::read(&services, "eventid_outlierpdu", event_id.as_bytes()).await?;
		outlier
			.check(&services, request, &[None, Some(&trailing)], &scoped)
			.await;
		position.write(&services, Some(&position.original));
		pdu.write(&services, Some(&pdu.original));
		outlier.write(&services, None);
		Ok(())
	})
}

async fn check_visibility_faults(services: &Services, owner: &Client<'_>) -> Result {
	let outsider = Client::new(owner.router, services, "outsider").await?;
	let departed = Client::new(owner.router, services, "departed").await?;
	let room = owner.create_room(false).await?;
	owner
		.action(&room, "invite", json!({"user_id": departed.user}))
		.await;
	departed.action(&room, "join", json!({})).await;
	let before_leave = services
		.state
		.get_room_shortstatehash(&room)
		.await?;
	departed.action(&room, "leave", json!({})).await;
	owner
		.put_state(
			&room,
			"m.room.history_visibility",
			"",
			json!({"history_visibility": "world_readable"}),
		)
		.await;

	let empty = types_query(&[]);
	let selected = types_query(&["m.room.create"]);
	let empty_state = json!([]);
	assert_read((&outsider, &room), &empty, Some(&empty_state), "world-readable").await;
	assert_read((&departed, &room), &empty, Some(&empty_state), "departure").await;

	let current = services
		.state
		.get_room_shortstatehash(&room)
		.await?;
	let snapshot =
		Row::read(services, "shortstatehash_statediff", current.to_be_bytes()).await?;
	let cycle = current.to_be_bytes();
	for replacement in [Some(b"bad".as_slice()), None, Some(cycle.as_slice())] {
		snapshot.write(services, replacement);
		for client in [&outsider, &departed] {
			clear_state_cache(services);
			assert_read((client, &room), &empty, None, "current visibility snapshot").await;
			assert_read((client, &room), &selected, None, "current visibility snapshot").await;
		}
	}
	snapshot.write(services, Some(&snapshot.original));

	let predecessor =
		Row::read(services, "shortstatehash_statediff", before_leave.to_be_bytes()).await?;
	clear_state_cache(services);
	predecessor
		.check(services, (&departed, &room), &[Some(b"bad"), None], &[(&empty, None)])
		.await;
	assert_read((&departed, &room), &empty, Some(&empty_state), "restored departure").await;
	Ok(())
}

fn clear_state_cache(services: &Services) {
	services
		.state_compressor
		.stateinfo_cache
		.lock()
		.expect("state cache lock")
		.clear();
}

struct Row {
	column: &'static str,
	key: Vec<u8>,
	original: Vec<u8>,
}

impl Row {
	async fn read(
		services: &Services,
		column: &'static str,
		key: impl AsRef<[u8]>,
	) -> Result<Self> {
		let key = key.as_ref().to_vec();
		let original = services.db[column].get(&key).await?.to_vec();
		Ok(Self { column, key, original })
	}

	fn write(&self, services: &Services, value: Option<&[u8]>) {
		if let Some(value) = value {
			services.db[self.column].insert(&self.key, value);
		} else {
			services.db[self.column].remove(&self.key);
		}
	}

	async fn check(
		&self,
		services: &Services,
		request: (&Client<'_>, &RoomId),
		replacements: &[Option<&[u8]>],
		cases: &[(&str, Option<&Value>)],
	) {
		for &replacement in replacements {
			self.write(services, replacement);
			for &(query, response) in cases {
				assert_read(request, query, response, self.column).await;
			}
		}
		self.write(services, Some(&self.original));
	}
}

async fn assert_read(
	(client, room): (&Client<'_>, &RoomId),
	query: &str,
	expected: Option<&Value>,
	fault: &str,
) {
	let (status, body) = client.get_state(room, query).await;
	if let Some(expected) = expected {
		assert_eq!(status, StatusCode::OK, "{fault}, {query}: {body}");
		assert_eq!(&body, expected, "{fault}, {query}");
	} else {
		assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{fault}, {query}: {body}");
		assert_eq!(body["errcode"], "M_UNKNOWN", "{fault}, {query}");
	}
}
