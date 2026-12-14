#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{
	Result,
	ruma::{EventId, RoomId},
};
use tuwunel_matrix::RawPduId;
use tuwunel_service::Services;

#[path = "support/filtered_state.rs"]
mod fixture;
mod support;

use fixture::{Client, router, types_query};
use support::Harness;

const ENCRYPTION: &str = "m.room.encryption";
const HISTORY: &str = "m.room.history_visibility";
const MEMBER: &str = "m.room.member";
const SELECTED: &str = "com.example.selected";
const SKIPPED: &str = "com.example.skipped";
const KEY: &str = "slot";
const QUIET: &str = "logging.global_default=false";

#[test]
fn filtered_state_rejects_stale_history_visibility_mapping() -> Result {
	let harness = Harness::new("filtered-state-stale-visibility", [QUIET.into()])?;
	harness.with_services(async |services| {
		let (router, _guard) = router(&services);
		let owner = Client::new(&router, &services, "owner").await?;
		let outsider = Client::new(&router, &services, "outsider").await?;
		let room = owner.create_room(false).await?;
		let older = owner
			.put_state(&room, HISTORY, "", json!({"history_visibility": "world_readable"}))
			.await;
		let current = owner
			.put_state(&room, HISTORY, "", json!({"history_visibility": "joined"}))
			.await;
		let query = types_query(&["m.room.create"]);
		let (status, body) = outsider.get_state(&room, &query).await;
		assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

		let current_id = EventId::parse(
			current["event_id"]
				.as_str()
				.expect("current event ID"),
		)?;
		let short = services
			.short
			.get_shorteventid(&current_id)
			.await?;
		let reverse = Row::read(&services, "shorteventid_eventid", short.to_be_bytes()).await?;
		let older_id = older["event_id"]
			.as_str()
			.expect("older event ID");
		reverse
			.check(&services, (&outsider, &room), &[Some(older_id.as_bytes())], &[(&query, None)])
			.await;
		Ok(())
	})
}

#[test]
fn filtered_state_rejects_mismatched_short_event_id() -> Result {
	Harness::new("filtered-state-short-event-id", [QUIET.into()])?.with_services(
		async |services| {
			let (router, _guard) = router(&services);
			let owner = Client::new(&router, &services, "owner").await?;
			let room = owner.create_room(false).await?;
			let event = owner
				.put_state(&room, SELECTED, KEY, json!({"value": 1}))
				.await;
			let query = types_query(&[SELECTED]);
			let (status, body) = owner.get_state(&room, &query).await;
			assert_eq!(status, StatusCode::OK, "{body}");
			assert_eq!(body[0]["event_id"], event["event_id"]);

			let id = EventId::parse(event["event_id"].as_str().expect("event ID"))?;
			let short = services.short.get_shorteventid(&id).await?;
			let forward = Row::read(&services, "eventid_shorteventid", id.as_bytes()).await?;
			forward
				.check(&services, (&owner, &room), &[Some(&(short ^ 1).to_be_bytes())], &[(
					&query, None,
				)])
				.await;
			Ok(())
		},
	)
}

#[test]
fn filtered_unencrypted_state_rejects_non_object_unsigned() -> Result {
	let harness = Harness::new("filtered-state-unencrypted-unsigned", [QUIET.into()])?;
	harness.with_services(async |services| {
		let (router, _guard) = router(&services);
		let owner = Client::new(&router, &services, "owner").await?;
		let room = owner.create_room(false).await?;
		let event = owner
			.put_state(&room, SELECTED, KEY, json!({"value": 1}))
			.await;
		let query = types_query(&[SELECTED]);
		let (status, body) = owner.get_state(&room, &query).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(body[0]["event_id"], event["event_id"]);

		let id = EventId::parse(event["event_id"].as_str().expect("event ID"))?;
		let position = Row::read(&services, "eventid_pduid", id.as_bytes()).await?;
		let pdu = Row::read(&services, "pduid_pdu", &position.original).await?;
		let mut changed: Value = serde_json::from_slice(&pdu.original)?;
		changed["unsigned"] = json!("not an object");
		pdu.check(&services, (&owner, &room), &[Some(&serde_json::to_vec(&changed)?)], &[(
			&query, None,
		)])
		.await;
		Ok(())
	})
}

#[test]
fn filtered_encrypted_state_rejects_duplicate_before_state_members() -> Result {
	Harness::new("filtered-state-duplicate-before-members", [QUIET.into()])?.with_services(
		async |services| {
			let (router, _guard) = router(&services);
			let owner = Client::new(&router, &services, "owner").await?;
			let reader = Client::new(&router, &services, "reader").await?;
			let room = owner.create_room(true).await?;
			owner
				.action(&room, "invite", json!({"user_id": reader.user}))
				.await;
			let slot = services
				.short
				.get_shortstatekey(&MEMBER.into(), reader.user.as_str())
				.await?;
			let members = types_query(&[MEMBER]);
			let mut entries = Vec::new();
			for membership in ["invite", "join"] {
				if membership == "join" {
					reader.action(&room, "join", json!({})).await;
				}
				let (status, body) = owner.get_state(&room, &members).await;
				assert_eq!(status, StatusCode::OK, "{body}");
				let pdu = body
					.as_array()
					.expect("members")
					.iter()
					.find(|pdu| pdu["state_key"].as_str() == Some(reader.user.as_str()))
					.expect("reader membership");
				assert_eq!(pdu["content"]["membership"], membership);
				let event = EventId::parse(pdu["event_id"].as_str().expect("membership ID"))?;
				let short = services.short.get_shorteventid(&event).await?;
				entries.push([slot.to_be_bytes().as_slice(), &short.to_be_bytes()].concat());
			}
			let selected = owner
				.put_state(&room, SELECTED, KEY, json!({"value": 1}))
				.await;
			let event = EventId::parse(
				selected["event_id"]
					.as_str()
					.expect("selected ID"),
			)?;
			let short = services.short.get_shorteventid(&event).await?;
			let before =
				Row::read(&services, "shorteventid_shortstatehash", short.to_be_bytes()).await?;
			let query = types_query(&[SELECTED]);
			let (status, baseline) = reader.get_state(&room, &query).await;
			assert_eq!(status, StatusCode::OK, "{baseline}");
			assert_eq!(baseline[0]["unsigned"]["membership"], "join");
			let isolated = u64::MAX.to_be_bytes();
			let layers = &services.db["shortstatehash_statediff"];
			layers.insert(&isolated, [&[0; 8], entries[0].as_slice(), &entries[1]].concat());
			before
				.check(&services, (&reader, &room), &[Some(&isolated)], &[(&query, None)])
				.await;

			// A later layer can repair the duplicate by removing the invite.
			let repaired = (u64::MAX - 1).to_be_bytes();
			layers.insert(&repaired, [isolated.as_slice(), &[0; 8], &entries[0]].concat());
			before
				.check(&services, (&reader, &room), &[Some(&repaired)], &[(
					&query,
					Some(&baseline),
				)])
				.await;
			Ok(())
		},
	)
}

#[test]
fn filtered_clamped_departure_checks_timeline_references() -> Result {
	Harness::new("filtered-state-clamped-timeline", [QUIET.into()])?.with_services(
		async |services| {
			let (router, _guard) = router(&services);
			let owner = Client::new(&router, &services, "owner").await?;
			let departed = Client::new(&router, &services, "departed").await?;
			let room = owner.create_room(false).await?;
			owner
				.action(&room, "invite", json!({"user_id": departed.user}))
				.await;
			departed.action(&room, "join", json!({})).await;
			let earlier = owner
				.put_state(&room, SKIPPED, KEY, json!({"value": 1}))
				.await;
			let target = owner
				.put_state(&room, SELECTED, KEY, json!({"value": 2}))
				.await;
			departed.action(&room, "leave", json!({})).await;

			let earlier = EventId::parse(earlier["event_id"].as_str().expect("earlier ID"))?;
			let target = EventId::parse(target["event_id"].as_str().expect("target ID"))?;
			let earlier_pos = Row::read(&services, "eventid_pduid", earlier.as_bytes()).await?;
			let target_pos = Row::read(&services, "eventid_pduid", target.as_bytes()).await?;
			let earlier_pdu = Row::read(&services, "pduid_pdu", &earlier_pos.original).await?;
			let earlier_forward =
				Row::read(&services, "eventid_shorteventid", earlier.as_bytes()).await?;
			let forward = Row::read(&services, "eventid_shorteventid", target.as_bytes()).await?;
			let query = types_query(&[]);
			let request = (&departed, room.as_ref());
			let counts = &services.db["roomuserid_leftcount"];
			for bound in [&target_pos, &earlier_pos] {
				let count = RawPduId::try_from_bytes(&bound.original)
					.expect("timeline position")
					.pdu_count();
				counts.put((&*room, &*departed.user), count.into_unsigned());
				if bound.key == earlier_pos.key {
					// No row at this bound: use the target row's before-state instead.
					earlier_pdu.write(&services, None);
				}
				assert_read(request, &query, Some(&json!([])), "clamped timeline").await;
				forward
					.check(&services, request, &[None, Some(&earlier_forward.original)], &[(
						&query, None,
					)])
					.await;
				target_pos
					.check(
						&services,
						request,
						&[None, Some(b"bad"), Some(&earlier_pos.original)],
						&[(&query, None)],
					)
					.await;
			}
			Ok(())
		},
	)
}

#[test]
fn filtered_state_fails_closed_only_within_its_integrity_scope() -> Result {
	Harness::new("filtered-state-faults", [QUIET.into()])?.with_services(async |services| {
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

		check_snapshot_faults(&services, &owner, &room, &event_id, &selected, &selected_baseline)
			.await?;
		let request = (&owner, room.as_ref());

		let encryption = types_query(&[ENCRYPTION]);
		let (status, body) = owner.get_state(&room, &encryption).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		let encryption_id = body[0]["event_id"]
			.as_str()
			.expect("encryption event ID");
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
			("unsigned", json!({"custom": 0.5})),
			("content", json!({"custom": 0.5})),
			("unsigned", json!("not an object")),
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

async fn check_snapshot_faults(
	services: &Services,
	owner: &Client<'_>,
	room: &RoomId,
	event_id: &EventId,
	selected: &str,
	selected_baseline: &Value,
) -> Result {
	let empty = types_query(&[]);
	let empty_state = json!([]);
	let statehash = services
		.state
		.get_room_shortstatehash(room)
		.await?;
	let snapshot =
		Row::read(services, "shortstatehash_statediff", statehash.to_be_bytes()).await?;
	let request = (owner, room);
	clear_state_cache(services);
	snapshot
		.check(services, request, &[Some(b"bad"), None, Some(&statehash.to_be_bytes())], &[
			(&empty, None),
			(selected, None),
		])
		.await;

	let current_pointer = Row::read(services, "roomid_shortstatehash", room.as_bytes()).await?;
	current_pointer
		.check(services, request, &[Some(&current_pointer.overlong())], &[
			(&empty, None),
			(selected, None),
		])
		.await;

	let event_pointer = Row::read(services, "eventid_shorteventid", event_id.as_bytes()).await?;
	let before_pointer =
		Row::read(services, "shorteventid_shortstatehash", &event_pointer.original).await?;
	let annotation = [(selected, None), (empty.as_str(), Some(&empty_state))];
	before_pointer
		.check(services, request, &[Some(&before_pointer.overlong())], &annotation)
		.await;
	event_pointer
		.check(services, request, &[Some(&event_pointer.overlong())], &annotation)
		.await;
	// A genuinely missing annotation pointer falls back to leave.
	before_pointer.write(services, None);
	let mut no_annotation = selected_baseline.clone();
	no_annotation[0]["unsigned"]["membership"] = json!("leave");
	assert_read(request, selected, Some(&no_annotation), "missing before-state").await;
	before_pointer.write(services, Some(&before_pointer.original));
	// Use a separate snapshot for annotation faults so current-state validation
	// cannot satisfy these assertions first, even if it shares an ancestor.
	let isolated = u64::MAX.to_be_bytes();
	before_pointer.write(services, Some(&isolated));
	let overlap = overlapping_diff(&isolated, statehash.to_be_bytes());
	let layers = &services.db["shortstatehash_statediff"];
	for damaged in [b"bad".as_slice(), isolated.as_slice(), overlap.as_slice()] {
		layers.insert(&isolated, damaged);
		assert_read(request, &empty, Some(&empty_state), "unneeded before-state").await;
		assert_read(request, selected, None, "damaged before-state").await;
	}
	layers.remove(&isolated);
	before_pointer.write(services, Some(&before_pointer.original));

	let overlap = overlapping_diff(
		&event_pointer.original,
		before_pointer
			.original
			.as_slice()
			.try_into()
			.expect("before-state hash"),
	);
	snapshot
		.check(services, request, &[Some(&overlap)], &[(&empty, None)])
		.await;

	let members_query = types_query(&[MEMBER]);
	let (status, members) = owner.get_state(room, &members_query).await;
	assert_eq!(status, StatusCode::OK, "{members}");
	assert_eq!(members[0]["unsigned"]["membership"], "join");
	let member_id = EventId::parse(
		members[0]["event_id"]
			.as_str()
			.expect("owner member ID"),
	)?;
	let member_short = services
		.short
		.get_shorteventid(&member_id)
		.await?;
	let member_before =
		Row::read(services, "shorteventid_shortstatehash", member_short.to_be_bytes()).await?;
	member_before
		.check(services, request, &[Some(b"bad")], &[(&members_query, Some(&members))])
		.await;
	let member_position = Row::read(services, "eventid_pduid", member_id.as_bytes()).await?;
	let membership = Row::read(services, "pduid_pdu", &member_position.original).await?;
	membership
		.check(services, request, &[None, Some(b"bad")], &annotation)
		.await;
	Ok(())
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
	let history = owner
		.put_state(&room, HISTORY, "", json!({"history_visibility": "world_readable"}))
		.await;
	let (status, members) = owner
		.get_state(&room, &types_query(&[MEMBER]))
		.await;
	assert_eq!(status, StatusCode::OK, "{members}");
	let leave = members
		.as_array()
		.expect("members")
		.iter()
		.find(|pdu| pdu["state_key"].as_str() == Some(departed.user.as_str()))
		.expect("leave event");

	let empty = types_query(&[]);
	let selected = types_query(&["m.room.create"]);
	let empty_state = json!([]);
	assert_read((&outsider, &room), &empty, Some(&empty_state), "world-readable").await;
	assert_read((&departed, &room), &empty, Some(&empty_state), "departure").await;
	for (client, event) in [(&outsider, &history), (&departed, leave)] {
		let event_id = EventId::parse(event["event_id"].as_str().expect("event ID"))?;
		let position = Row::read(services, "eventid_pduid", event_id.as_bytes()).await?;
		let pdu = Row::read(services, "pduid_pdu", &position.original).await?;
		let id = services
			.short
			.get_shorteventid(&event_id)
			.await?
			.to_be_bytes();
		let reverse = Row::read(services, "shorteventid_eventid", id).await?;
		let request = (client, room.as_ref());
		pdu.check(services, request, &[None, Some(b"not JSON")], &[(&empty, None)])
			.await;
		position
			.check(services, request, &[Some(b"bad")], &[(&empty, None)])
			.await;
		reverse
			.check(services, request, &[None, Some(b"bad")], &[(&empty, None)])
			.await;
		if client.user == departed.user {
			let before = Row::read(services, "shorteventid_shortstatehash", id).await?;
			before
				.check(services, request, &[Some(&before.overlong())], &[(&empty, None)])
				.await;

			// Clamp the departure bound below the leave to force the timeline fallback.
			let earlier = RawPduId::try_from_bytes(&position.original)
				.expect("leave position")
				.pdu_count()
				.checked_sub(1)?;
			let counts = &services.db["roomuserid_leftcount"];
			let key = (&*room, &*departed.user);
			let original = counts.qry(&key).await?;
			counts.put(key, earlier.into_unsigned());
			assert_read(request, &empty, Some(&empty_state), "clamped departure").await;
			let short_room = Row::read(services, "roomid_shortroomid", room.as_bytes()).await?;
			short_room
				.check(
					services,
					request,
					&[None, Some(&short_room.overlong()), Some(&[0xFF; 8])],
					&[(&empty, None)],
				)
				.await;
			counts.put_raw(key, &original);
		}
	}

	let current = services
		.state
		.get_room_shortstatehash(&room)
		.await?;
	let snapshot = Row::read(services, "shortstatehash_statediff", current.to_be_bytes()).await?;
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

fn overlapping_diff(id: &[u8], parent: [u8; 8]) -> Vec<u8> {
	let entry = [1_u64.to_be_bytes().as_slice(), id].concat();
	[parent.as_slice(), &entry, &[0; 8], &entry].concat()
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

	fn overlong(&self) -> Vec<u8> {
		assert_eq!(self.original.len(), 8);
		[self.original.as_slice(), &[0]].concat()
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
