#![cfg(test)]

use std::collections::BTreeMap;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tuwunel_core::{Result, ruma::RoomId};

#[path = "support/filtered_state.rs"]
mod fixture;
mod support;

use fixture::{
	BASE, CREATE, Client, ENCRYPTION, FORK_TYPES, HISTORY, MEMBER, TAGS, TOMBSTONE, enc, request,
	router, state_uri, types_query,
};
use support::{Harness, openid::send};

const UNICODE: &str = "com.example.猫é🚀.state";
type Slots = BTreeMap<(String, String), Value>;

#[test]
fn filtered_state_preserves_room_access_and_full_event_json() -> Result {
	Harness::new("filtered-state", [])?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let owner = Client::new(&router, &services, "owner").await?;
		let member = Client::new(&router, &services, "member").await?;
		let departed = Client::new(&router, &services, "departed").await?;
		let invitee = Client::new(&router, &services, "invitee").await?;
		let banned = Client::new(&router, &services, "banned").await?;
		let knocker = Client::new(&router, &services, "knocker").await?;
		let outsider = Client::new(&router, &services, "outsider").await?;
		let (status, versions) =
			send(&router, request("GET", "/_matrix/client/versions", None, None)).await;
		assert_eq!(status, StatusCode::OK);
		let flag = "io.mindroom.strict_filtered_state.v1";
		assert_eq!(versions["unstable_features"][flag], true, "{flag}");

		for encrypted in [false, true] {
			let displayname = if encrypted {
				"Edited encrypted profile"
			} else {
				"Edited profile"
			};
			let room = owner.create_room(encrypted).await?;
			owner
				.put_state(&room, HISTORY, "", json!({"history_visibility": "joined"}))
				.await;
			for client in [&member, &departed, &invitee] {
				owner
					.action(&room, "invite", json!({"user_id": client.user}))
					.await;
			}
			for client in [&member, &departed] {
				client.action(&room, "join", json!({})).await;
			}
			owner
				.action(&room, "ban", json!({"user_id": banned.user}))
				.await;
			owner
				.put_state(&room, "m.room.join_rules", "", json!({"join_rule": "knock"}))
				.await;
			knocker
				.ok("POST", &format!("{BASE}/knock/{}", enc(room.as_str())), Some(json!({})))
				.await;
			owner
				.put_state(&room, UNICODE, "unicode", json!({"marker": "match"}))
				.await;
			owner
				.put_state(&room, TAGS, "$tag", json!({"tags": ["not selected"]}))
				.await;
			let old_tombstone = owner
				.put_state(
					&room,
					TOMBSTONE,
					"",
					json!({
						"body": "Before departure", "replacement_room": "!before:localhost",
					}),
				)
				.await;
			departed.action(&room, "leave", json!({})).await;
			member
				.ok(
					"PUT",
					&format!("{BASE}/profile/{}/displayname", enc(member.user.as_str())),
					Some(json!({"displayname": displayname})),
				)
				.await;
			owner
				.put_state(
					&room,
					TOMBSTONE,
					"",
					json!({
						"body": "After departure", "replacement_room": "!after:localhost",
					}),
				)
				.await;

			let selected = fork_parity(&member, &room).await;
			for (client, membership) in [
				(&owner, "join"),
				(&member, "join"),
				(&departed, "leave"),
				(&invitee, "invite"),
				(&banned, "ban"),
				(&knocker, "knock"),
			] {
				let event = &selected[&(MEMBER.into(), client.user.to_string())];
				assert_eq!(event["content"]["membership"], membership);
				assert!(event["origin_server_ts"].is_u64(), "{event}");
			}
			let profile = &selected[&(MEMBER.into(), member.user.to_string())];
			assert_eq!(profile["content"]["displayname"], displayname);
			assert!(profile["unsigned"]["replaces_state"].is_string(), "{profile}");
			let tombstone = &selected[&(TOMBSTONE.into(), String::new())];
			assert_eq!(tombstone["unsigned"]["replaces_state"], old_tombstone["event_id"]);
			if encrypted {
				assert_eq!(tombstone["unsigned"]["membership"], "join");
			} else {
				assert!(tombstone["unsigned"].get("membership").is_none(), "{tombstone}");
			}
			assert_eq!(selected.contains_key(&(ENCRYPTION.into(), String::new())), encrypted);
			assert!(selected.contains_key(&(CREATE.into(), String::new())));
			assert!(selected.contains_key(&(HISTORY.into(), String::new())));

			assert_departure(&departed, &room, &old_tombstone, displayname).await;
			assert_joined_and_invited_access(&owner, &invitee, &outsider, &room).await;
			owner
				.put_state(&room, HISTORY, "", json!({"history_visibility": "world_readable"}))
				.await;
			let world = fork_parity(&outsider, &room).await;
			assert_eq!(
				world[&(HISTORY.into(), String::new())]["content"]["history_visibility"],
				"world_readable"
			);
			assert_ne!(
				world[&(TOMBSTONE.into(), String::new())]["event_id"],
				old_tombstone["event_id"]
			);
			if !encrypted {
				validate_queries(&owner, &room).await;
				assert_departure_after_encryption(
					&owner,
					&departed,
					&room,
					&old_tombstone,
					displayname,
				)
				.await;
			}
		}
		Ok(())
	})
}

async fn assert_joined_and_invited_access(
	owner: &Client<'_>,
	invitee: &Client<'_>,
	outsider: &Client<'_>,
	room: &RoomId,
) {
	for types in [&FORK_TYPES[..], &[]] {
		let (status, body) = outsider
			.get_state(room, &types_query(types))
			.await;
		assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
		assert_eq!(body["errcode"], "M_FORBIDDEN");
	}
	owner
		.put_state(room, HISTORY, "", json!({"history_visibility": "invited"}))
		.await;
	fork_parity(invitee, room).await;
	for query in [String::new(), types_query(&FORK_TYPES)] {
		let (status, body) = outsider.get_state(room, &query).await;
		assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
		assert_eq!(body["errcode"], "M_FORBIDDEN");
	}
}

async fn assert_departure(
	client: &Client<'_>,
	room: &RoomId,
	before: &Value,
	displayname: &str,
) -> Slots {
	let history = fork_parity(client, room).await;
	assert_eq!(history[&(TOMBSTONE.into(), String::new())]["event_id"], before["event_id"]);
	assert_eq!(
		history[&(HISTORY.into(), String::new())]["content"]["history_visibility"],
		"joined"
	);
	assert_ne!(
		history[&(MEMBER.into(), "@member:localhost".into())]["content"]["displayname"],
		displayname
	);
	history
}

async fn assert_departure_after_encryption(
	owner: &Client<'_>,
	departed: &Client<'_>,
	room: &RoomId,
	old_tombstone: &Value,
	displayname: &str,
) {
	// The selected historical snapshot predates encryption, but the request
	// still uses the current room's encryption flag to format it.
	owner
		.put_state(room, ENCRYPTION, "", json!({"algorithm": "m.megolm.v1.aes-sha2"}))
		.await;
	let history = assert_departure(departed, room, old_tombstone, displayname).await;
	assert!(!history.contains_key(&(ENCRYPTION.into(), String::new())));
	assert_eq!(history[&(TOMBSTONE.into(), String::new())]["unsigned"]["membership"], "join");
}

async fn validate_queries(owner: &Client<'_>, room: &RoomId) {
	let uri = state_uri(room, "io.mindroom.types=%GG");
	for (token, errcode) in
		[(None, "M_MISSING_TOKEN"), (Some("unknown-fixture"), "M_UNKNOWN_TOKEN")]
	{
		let (status, body) = send(owner.router, request("GET", &uri, token, None)).await;
		assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
		assert_eq!(body["errcode"], errcode);
	}

	for query in [
		"io.mindroom.types",
		"io.mindroom.types=",
		"io.mindroom.types=%",
		"io.mindroom.types=%0",
		"io.mindroom.types=%GG",
		"io.mindroom.types=%5B%22%FF%22%5D",
		"io.mindroom.types=[]&io%2Emindroom.types=[]",
		"io.mindroom.types=%5B",
		"io.mindroom.types=null",
		"io.mindroom.types=%7B%7D",
		"io.mindroom.types=%22m.room.create%22",
		"io.mindroom.types=%5B1%5D",
		"io.mindroom.types=%5B%22m.room.create%22%2Cnull%5D",
	] {
		let (status, body) = owner.get_state(room, query).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
		assert_eq!(body["errcode"], "M_INVALID_PARAM", "{query}: {body}");
	}
	let query = "&&io%2Emindroom.types=+%5B%5D&other=%FF&io.mindroom.type%GGs=[]&";
	let body = owner.get_state_ok(room, query).await;
	assert_eq!(body, json!([]));
	let all = parity(owner, room, &["***"], |_| true).await;
	let no_filter = owner
		.get_state_ok(room, "foo%=1&other=%GG&io.mindroom.type%FFs=[]")
		.await;
	assert_eq!(slots(&no_filter), all);
	parity(owner, room, &["com.**猫**.st*e", "*member", HISTORY, HISTORY], |kind| {
		[UNICODE, MEMBER, HISTORY].contains(&kind)
	})
	.await;
	parity(owner, room, &["com.example.猫.**", "*member*leave", "missing"], |_| false).await;
}

async fn fork_parity(client: &Client<'_>, room: &RoomId) -> Slots {
	parity(client, room, &FORK_TYPES, |kind| FORK_TYPES.contains(&kind)).await
}

async fn parity(
	client: &Client<'_>,
	room: &RoomId,
	filter: &[&str],
	matches: impl Fn(&str) -> bool,
) -> Slots {
	let full = client.get_state_ok(room, "").await;
	let mut expected = slots(&full);
	expected.retain(|(kind, _), _| matches(kind));
	let filtered = client
		.get_state_ok(room, &types_query(filter))
		.await;
	let actual = slots(&filtered);
	assert_eq!(actual, expected, "{filter:?}");
	actual
}

fn slots(response: &Value) -> Slots {
	let mut slots = Slots::new();
	for event in response.as_array().expect("state array") {
		let slot = (
			event["type"].as_str().expect("event type").into(),
			event["state_key"]
				.as_str()
				.expect("state key")
				.into(),
		);
		assert!(slots.insert(slot, event.clone()).is_none(), "duplicate slot: {event}");
	}
	slots
}
