//! Both client syncs attach verified receipt targets without changing stored receipts.

#![cfg(test)]

#[path = "support/filtered_state.rs"]
mod fixture;
mod support;

use std::sync::Arc;

use axum::{Extension, http::StatusCode};
use fixture::{BASE, Client, enc, request, router};
use serde_json::{Value, json};
use support::{Harness, openid::send};
use tokio::sync::Notify;
use tuwunel_core::{
	Result,
	ruma::{EventId, OwnedEventId, RoomId, UserId, events::receipt::ReceiptEvent},
	utils::{ReadyExt, TryReadyExt},
};
use tuwunel_matrix::Event;
use tuwunel_service::Services;

const EXT: &str = "io.mindroom.receipt_target.v1";
const READ_TYPES: [&str; 2] = ["m.read", "m.read.private"];

#[test]
fn initial_sync_enriches_only_the_requesters_threaded_receipts() -> Result {
	harness("sync-receipt-target")?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let author = Client::new(&router, &services, "author").await?;
		let room = author.create_room(false).await?;
		join(&reader, &author, &room).await;

		let (status, versions) =
			send(&router, request("GET", "/_matrix/client/versions", None, None)).await;
		assert_eq!(status, StatusCode::OK, "{versions}");
		assert_eq!(versions["unstable_features"][EXT], true);

		let unthreaded = message(&author, &room, "unthreaded", None).await?;
		let main = message(&author, &room, "main", None).await?;
		for kind in READ_TYPES {
			post(&reader, &room, kind, &unthreaded, json!({})).await;
			post(&reader, &room, kind, &main, json!({"thread_id": "main"})).await;
		}

		let mut cases = Vec::new();
		for which in ["reply", "edit", "root"] {
			let root = message(&author, &room, &format!("{which}-root"), None).await?;
			let reply =
				message(&author, &room, &format!("{which}-reply"), Some(("m.thread", &root)))
					.await?;
			let target = match which {
				| "reply" => reply,
				| "edit" =>
					message(&author, &room, "detached-edit", Some(("m.replace", &reply))).await?,
				| _ => root.clone(),
			};
			for kind in READ_TYPES {
				post(&reader, &room, kind, &target, json!({"thread_id": root})).await;
			}
			post(&author, &room, "m.read", &target, json!({"thread_id": root})).await;
			let pdu = services
				.timeline
				.get_non_outlier_pdu(&target)
				.await?;
			cases.push((target, root, pdu.origin_server_ts()));
		}

		let stored = stored_receipts(&services, &room, &reader.user).await?;
		let rows = receipt_rows(&services, &room).await?;
		for frame in syncs(&reader, &room).await {
			assert_eq!(frame_slots(&frame), frame_slots(&stored), "only the hint may differ");
			for (target, root, ts) in &cases {
				for kind in READ_TYPES {
					let data = slot(&frame, target, kind, &reader.user);
					assert_eq!(data["thread_id"], root.as_str());
					if target == root {
						assert!(data.get(EXT).is_none(), "receipt targets the root: {data}");
					} else {
						assert_eq!(data[EXT], json!({"origin_server_ts": ts, "thread_id": root}));
					}
					assert!(data["ts"].is_u64(), "original timestamp missing: {data}");
				}
				let other = slot(&frame, target, "m.read", &author.user);
				assert_eq!(other["thread_id"], root.as_str());
				assert!(other.get(EXT).is_none(), "other user's receipt: {other}");
			}
			for kind in READ_TYPES {
				let data = slot(&frame, &main, kind, &reader.user);
				assert_eq!(data["thread_id"], "main");
				assert!(data.get(EXT).is_none(), "main receipt: {data}");
				let data = slot(&frame, &unthreaded, kind, &reader.user);
				assert!(
					data.is_object()
						&& data.get(EXT).is_none()
						&& data.get("thread_id").is_none(),
					"unthreaded receipt: {data}"
				);
			}
		}
		// Federation reads the same unchanged public rows; neither private store
		// gains any new data when a client sync builds the hint.
		assert_eq!(receipt_rows(&services, &room).await?, rows);
		assert!(!json!(stored).to_string().contains(EXT));
		Ok(())
	})
}

#[test]
fn invalid_or_hidden_relation_paths_keep_ordinary_receipts() -> Result {
	harness("sync-receipt-target-checks")?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let author = Client::new(&router, &services, "author").await?;
		let room = author.create_room(false).await?;
		let older_root = message(&author, &room, "older-root", None).await?;
		author
			.put_state(
				&room,
				"m.room.history_visibility",
				"",
				json!({"history_visibility": "joined"}),
			)
			.await;
		let pre_join =
			message(&author, &room, "pre-join-reply", Some(("m.thread", &older_root))).await?;
		let hidden = message(&author, &room, "hidden-root", None).await?;
		join(&reader, &author, &room).await;
		let visible_reply =
			message(&author, &room, "visible-reply", Some(("m.thread", &hidden))).await?;
		let visible_edit =
			message(&author, &room, "visible-edit", Some(("m.replace", &pre_join))).await?;
		post(
			&reader,
			&room,
			"m.read.private",
			&visible_edit,
			json!({"thread_id": older_root}),
		)
		.await;

		// The client write path checks the target, not the root's visibility.
		for kind in READ_TYPES {
			post(&reader, &room, kind, &visible_reply, json!({"thread_id": hidden})).await;
		}
		let redacted = message(&author, &room, "redacted-root", None).await?;
		let reply = message(&author, &room, "live-reply", Some(("m.thread", &redacted))).await?;
		for kind in READ_TYPES {
			post(&reader, &room, kind, &reply, json!({"thread_id": redacted})).await;
		}
		redact(&author, &room, &redacted).await;

		let root = message(&author, &room, "root", None).await?;
		let gone = message(&author, &room, "redacted-target", Some(("m.thread", &root))).await?;
		for kind in READ_TYPES {
			post(&reader, &room, kind, &gone, json!({"thread_id": root})).await;
		}
		redact(&author, &room, &gone).await;

		// A detached relation can leave the room then return to a valid root.
		let other_room = author.create_room(false).await?;
		join(&reader, &author, &other_room).await;
		let bridge =
			message(&author, &other_room, "bridge", Some(("m.reference", &reply))).await?;
		let cross_room =
			message(&author, &room, "cross-room", Some(("m.reference", &bridge))).await?;
		assert_eq!(
			services
				.threads
				.get_thread_id_for_event(&cross_room)
				.await
				.as_deref(),
			Some(redacted.as_ref())
		);

		// Seed rows as a federation replay or older writer could, bypassing
		// client-side receipt creation checks. Each declares a distinct thread.
		let unknown = EventId::parse("$unreceived")?;
		let mismatched =
			message(&author, &room, "wrong-thread", Some(("m.thread", &redacted))).await?;
		for (target, declared) in
			[(&pre_join, &older_root), (&mismatched, &gone), (&unknown, &reply)]
		{
			let event: ReceiptEvent = serde_json::from_value(json!({
				"type":"m.receipt", "room_id":room,
				"content":{target.as_str():{"m.read":{reader.user.as_str():{"ts":42,"thread_id":declared}}}}
			}))?;
			assert!(
				services
					.read_receipt
					.readreceipt_update(&reader.user, &room, &event)
					.await
			);
		}
		// Use the real root in the private cross-room case. This supersedes
		// the earlier private marker; the public marker still names the reply.
		post(&reader, &room, "m.read.private", &cross_room, json!({"thread_id": redacted})).await;

		for frame in syncs(&reader, &room).await {
			for (target, kind) in [
				(&visible_reply, "m.read"),
				(&visible_reply, "m.read.private"),
				(&gone, "m.read"),
				(&gone, "m.read.private"),
				(&mismatched, "m.read"),
				(&cross_room, "m.read.private"),
				(&pre_join, "m.read"),
				(&visible_edit, "m.read.private"),
				(&unknown, "m.read"),
			] {
				let data = slot(&frame, target, kind, &reader.user);
				assert!(
					data.is_object() && data.get(EXT).is_none(),
					"{kind} for {target}: {data}"
				);
			}
			let pdu = services
				.timeline
				.get_non_outlier_pdu(&reply)
				.await?;
			assert_eq!(
				slot(&frame, &reply, "m.read", &reader.user)[EXT],
				json!({"origin_server_ts": pdu.origin_server_ts(), "thread_id": redacted})
			);
		}
		Ok(())
	})
}

#[test]
fn damaged_target_mapping_does_not_break_sync() -> Result {
	harness("sync-receipt-target-damaged")?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let author = Client::new(&router, &services, "author").await?;
		let room = author.create_room(false).await?;
		join(&reader, &author, &room).await;

		let root = message(&author, &room, "root", None).await?;
		let reply = message(&author, &room, "reply", Some(("m.thread", &root))).await?;
		let edit = message(&author, &room, "edit", Some(("m.replace", &reply))).await?;
		let cases = [(&reply, "m.read"), (&edit, "m.read.private")];
		for (target, kind) in cases {
			post(&reader, &room, kind, target, json!({"thread_id": root})).await;
		}
		let stored = stored_receipts(&services, &room, &reader.user).await?;

		// Keep the damaged target and its thread out of the delivered timeline.
		message(&author, &room, "newest", None).await?;
		services.db["eventid_pduid"].insert(reply.as_bytes(), [0xFF_u8]);
		for (version, frame) in ["v3", "v5"]
			.into_iter()
			.zip(syncs(&reader, &room).await)
		{
			for (target, kind) in cases {
				assert_eq!(
					slot(&frame, target, kind, &reader.user),
					slot(&stored, target, kind, &reader.user),
					"{version} {kind} must retain the receipt without a hint"
				);
			}
		}
		Ok(())
	})
}

#[test]
fn v5_receipt_selectors_leave_other_room_payloads_intact() -> Result {
	harness("sync-receipt-target-selection")?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let selected = reader.create_room(false).await?;
		let unselected = reader.create_room(false).await?;
		let record_reply = async |room: &RoomId, txn: &str| -> Result<_> {
			let root = message(&reader, room, &format!("{txn}-root"), None).await?;
			let reply = message(&reader, room, txn, Some(("m.thread", &root))).await?;
			post(&reader, room, "m.read.private", &reply, json!({"thread_id": root})).await;
			Ok((root, reply))
		};
		let (root, reply) = record_reply(&selected, "selected").await?;
		record_reply(&unselected, "unselected").await?;
		let response = sliding_sync(
			&reader,
			json!({
				"room_subscriptions": {
					selected.as_str(): {"timeline_limit":1, "required_state":[]},
					unselected.as_str(): {"timeline_limit":1, "required_state":[]},
				},
				"extensions":{"receipts":{"enabled":true,"lists":[],"rooms":[selected]}},
			}),
		)
		.await;
		assert!(response["rooms"][unselected.as_str()].is_object(), "{response}");
		let receipts = &response["extensions"]["receipts"]["rooms"];
		assert!(receipts.get(unselected.as_str()).is_none(), "{receipts}");
		let hint = &receipts[selected.as_str()]["content"][reply.as_str()]["m.read.private"]
			[reader.user.as_str()][EXT];
		assert_eq!(hint["thread_id"], root.as_str());
		assert!(hint["origin_server_ts"].is_u64(), "{hint}");
		Ok(())
	})
}

#[test]
fn unreadable_ignore_list_only_suppresses_the_hint() -> Result {
	harness("sync-receipt-target-ignore")?.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let room = reader.create_room(false).await?;
		let root = message(&reader, &room, "root", None).await?;
		let reply = message(&reader, &room, "reply", Some(("m.thread", &root))).await?;
		let kind = "m.read.private";
		post(&reader, &room, kind, &reply, json!({"thread_id": root})).await;
		let baseline = syncs(&reader, &room).await;
		for frame in &baseline {
			assert!(slot(frame, &reply, kind, &reader.user)[EXT].is_object());
		}
		let ignored = "m.ignored_user_list";
		let unreadable = json!({"type": ignored, "content": {"ignored_users": 5}});
		services
			.account_data
			.update(None, &reader.user, ignored.into(), &unreadable)
			.await?;
		let key = (None::<&RoomId>, &reader.user, ignored);
		let row = services.db["roomusertype_roomuserdataid"]
			.qry(&key)
			.await?;
		for dangling in [false, true] {
			if dangling {
				services.db["roomuserdataid_accountdata"].remove(&row);
			}
			for (frame, before) in syncs(&reader, &room).await.iter().zip(&baseline) {
				let data = slot(frame, &reply, kind, &reader.user);
				assert!(data.get(EXT).is_none(), "{data}");
				assert_eq!(frame_slots(frame), frame_slots(before));
			}
		}
		Ok(())
	})
}

fn harness(name: &str) -> Result<Harness> { Harness::new(name, ["logging.enable=false".into()]) }

async fn syncs(reader: &Client<'_>, room: &RoomId) -> [Vec<Value>; 2] {
	let filter = enc(r#"{"room":{"timeline":{"limit":1}}}"#);
	let v3 = reader
		.ok("GET", &format!("{BASE}/sync?timeout=0&filter={filter}"), None)
		.await;
	let v5 = sliding_sync(
		reader,
		json!({
			"room_subscriptions":{room.as_str():{"timeline_limit":1,"required_state":[]}},
			"extensions":{"receipts":{"enabled":true,"rooms":[room]}},
		}),
	)
	.await;
	let ephemerals = v3["rooms"]["join"][room.as_str()]["ephemeral"]["events"]
		.as_array()
		.expect("v3 ephemeral events")
		.iter()
		.filter(|event| event["type"] == "m.receipt")
		.cloned()
		.collect();
	let packed = &v5["extensions"]["receipts"]["rooms"][room.as_str()];
	assert_eq!(packed["type"], "m.receipt", "{v5}");
	[ephemerals, vec![packed.clone()]]
}

async fn sliding_sync(reader: &Client<'_>, body: Value) -> Value {
	reader
		.ok(
			"POST",
			"/_matrix/client/unstable/org.matrix.simplified_msc3575/sync?timeout=0",
			Some(body),
		)
		.await
}

async fn join(reader: &Client<'_>, author: &Client<'_>, room: &RoomId) {
	author
		.action(room, "invite", json!({"user_id": reader.user}))
		.await;
	reader.action(room, "join", json!({})).await;
}

async fn message(
	client: &Client<'_>,
	room: &RoomId,
	txn: &str,
	relation: Option<(&str, &EventId)>,
) -> Result<OwnedEventId> {
	let mut content = json!({"msgtype":"m.text", "body":txn});
	if let Some((kind, parent)) = relation {
		content["m.relates_to"] = json!({"rel_type":kind,"event_id":parent});
		if kind == "m.replace" {
			content["m.new_content"] = json!({"msgtype":"m.text","body":"edited"});
		}
	}
	let path = format!("{BASE}/rooms/{}/send/m.room.message/{txn}", enc(room.as_str()));
	let response = client.ok("PUT", &path, Some(content)).await;
	Ok(EventId::parse(
		response["event_id"]
			.as_str()
			.expect("sent event ID"),
	)?)
}

async fn post(client: &Client<'_>, room: &RoomId, kind: &str, target: &EventId, data: Value) {
	let path =
		format!("{BASE}/rooms/{}/receipt/{kind}/{}", enc(room.as_str()), enc(target.as_str()));
	client.ok("POST", &path, Some(data)).await;
}

async fn redact(client: &Client<'_>, room: &RoomId, target: &EventId) {
	let path =
		format!("{BASE}/rooms/{}/redact/{}/delete", enc(room.as_str()), enc(target.as_str()));
	client.ok("PUT", &path, Some(json!({}))).await;
}

fn slot<'a>(events: &'a [Value], target: &EventId, kind: &str, user: &UserId) -> &'a Value {
	events
		.iter()
		.find_map(|event| event["content"][target.as_str()][kind].get(user.as_str()))
		.expect("receipt present in sync")
}

fn frame_slots(events: &[Value]) -> Value {
	let mut slots = json!({});
	for event in events {
		for (target, receipts) in event["content"]
			.as_object()
			.expect("receipt content")
		{
			for (kind, users) in receipts.as_object().expect("receipt kinds") {
				for (user, data) in users.as_object().expect("receipt users") {
					let mut data = data.as_object().expect("receipt data").clone();
					data.remove(EXT);
					slots[target][kind][user] = Value::Object(data);
				}
			}
		}
	}
	slots
}

async fn stored_receipts(
	services: &Services,
	room: &RoomId,
	user: &UserId,
) -> Result<Vec<Value>> {
	let mut events: Vec<_> = services
		.read_receipt
		.readreceipts_since(room, 0, None)
		.ready_fold(Vec::new(), |mut events, (_, _, raw)| {
			events.push(serde_json::from_str(raw.json().get()).expect("stored public receipt"));
			events
		})
		.await;
	let gate = services
		.read_receipt
		.last_privateread_update_fallible(user, room)
		.await?;
	let private = services
		.read_receipt
		.private_read_get_fallible(room, user, gate)
		.await?;
	for raw in private {
		events.push(serde_json::from_str(raw.json().get())?);
	}
	Ok(events)
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

async fn receipt_rows(services: &Services, room: &RoomId) -> Result<[Rows; 3]> {
	let scan = async |map: &str| {
		services.db[map]
			.raw_stream_prefix(room.as_bytes())
			.ready_try_fold(Vec::new(), |mut rows, (key, val)| {
				rows.push((key.to_vec(), val.to_vec()));
				Ok(rows)
			})
			.await
	};
	Ok([
		scan("readreceiptid_readreceipt").await?,
		scan("roomuserid_privateread").await?,
		scan("roomuserid_privatereadsync").await?,
	])
}
