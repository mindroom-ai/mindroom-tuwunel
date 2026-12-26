//! The MindRoom edit purge composes with upstream's `bundle_edit_relations`
//! (MSC3925).
//!
//! The purge deletes eligible superseded `m.replace` edits, retaining the
//! newest eligible edit per (room, target, sender). State events and invalid
//! or unverifiable replacements are preserved. Upstream bundles the newest
//! surviving edit onto the original at `unsigned.m.relations.m.replace`, from the
//! `relatesto_typed` typed index. The purge does NOT maintain that index (nor
//! `tofrom_relation`), so it leaves dangling rows for the edits it deletes.
//! These tests prove the two features compose:
//!
//!   1. after a real purge cycle deletes the superseded edit, a history
//!      endpoint still bundles the surviving edit; and
//!   2. a dangling *newest* typed-index row (its PDU purged) is skipped so the
//!      bundler falls through to the newest surviving edit — never serving
//!      stale pre-edit content, never erroring.
//!
//! The pre-purge assertions also pin the fork default `bundle_edit_relations =
//! true`: if that default were reverted these tests would fail with no bundle.
//!
//! The same purge removes superseded edits from the room search index.
//! It also deletes the MindRoom long-text sidecar media of the
//! superseded in-progress streaming previews it removes, through the real
//! media service, while the surviving preview's sidecar is kept.

mod support;

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use axum::{Router, body::Body};
	use serde_json::{Value as JsonValue, json};
	use tower::ServiceExt;
	use tuwunel_core::{
		Result,
		http::{Request, StatusCode, header},
		result::NotFound,
		ruma::{Mxc, user_id},
	};
	use tuwunel_service::Services;

	use super::support::Harness;

	const ALICE_TOKEN: &str = "mindroom-test-access-token-alice-0123456789";
	const BOB_TOKEN: &str = "mindroom-test-access-token-bob-0123456789ab";

	/// One harness per process (the tracing subscriber is global).
	#[test]
	fn edit_purge_composes_with_edit_bundling() -> Result {
		let harness = Harness::new("mindroom_edit_purge_bundle_compose", [
			"mindroom_edit_purge_enabled=true".to_owned(),
			// Make every superseded edit immediately eligible for purge.
			"mindroom_edit_purge_min_age_secs=0".to_owned(),
		])?;

		harness.with_services(async |services| {
			let (router, room_id) = setup_room(&services).await?;

			purge_preserves_state_and_cross_room_boundaries(&services, &router, &room_id).await?;
			real_purge_still_bundles_survivor(&services, &router, &room_id).await?;
			streaming_preview_sidecars_follow_purge(&services, &router, &room_id).await?;
			dangling_newest_falls_through(&services, &router, &room_id).await?;

			Ok(())
		})
	}

	/// Replacement-shaped state or foreign-room content must never supersede a
	/// valid edit. Exercise the real router, state mappings, purge and bundler.
	async fn purge_preserves_state_and_cross_room_boundaries(
		services: &Arc<Services>,
		router: &Router,
		room_a: &str,
	) -> Result {
		let state_target =
			send_text(router, room_a, ALICE_TOKEN, "state-target", "state target").await;
		let mut state_ids = Vec::new();
		for key in ["first", "second"] {
			let uri = format!(
				"/_matrix/client/v3/rooms/{}/state/org.mindroom.purge_probe/{key}",
				enc(room_a)
			);
			let content = json!({"value": key, "m.relates_to": {"rel_type": "m.replace", "event_id": state_target}});
			let sent = request(router, "PUT", &uri, ALICE_TOKEN, Some(content)).await;
			state_ids.push(
				sent["event_id"]
					.as_str()
					.expect("state event ID")
					.to_owned(),
			);
			assert_eq!(request(router, "GET", &uri, ALICE_TOKEN, None).await["value"], key);
		}
		let original = send_text(router, room_a, ALICE_TOKEN, "cross-original", "original").await;
		let survivor =
			send_edit(router, room_a, ALICE_TOKEN, "cross-survivor", &original, "valid edit")
				.await;
		let created = request(
			router,
			"POST",
			"/_matrix/client/v3/createRoom",
			ALICE_TOKEN,
			Some(json!({"preset": "private_chat"})),
		)
		.await;
		let room_b = created["room_id"]
			.as_str()
			.expect("second room ID");
		let foreign =
			send_edit(router, room_b, ALICE_TOKEN, "cross-foreign", &original, "foreign edit")
				.await;
		assert!(get_pdu_id(services, &survivor).await.is_some());
		let before = messages_chunk(router, &enc(room_a), ALICE_TOKEN).await;
		assert_edit_bundle(
			replace_bundle(find_event(&before, &original)),
			&survivor,
			"valid edit",
		);

		// A normal same-room group proves the purge really ran, not merely that
		// the safety checks disabled all deletion.
		let control = send_text(router, room_a, ALICE_TOKEN, "boundary-control", "control").await;
		let obsolete =
			send_edit(router, room_a, ALICE_TOKEN, "boundary-old", &control, "old").await;
		let latest =
			send_edit(router, room_a, ALICE_TOKEN, "boundary-new", &control, "new").await;
		services.edit_purge.purge_cycle().await?;
		assert!(get_pdu_id(services, &obsolete).await.is_none());
		assert!(get_pdu_id(services, &latest).await.is_some());

		let mut state_readable = Vec::new();
		for (key, event_id) in ["first", "second"].into_iter().zip(&state_ids) {
			let uri = format!(
				"/_matrix/client/v3/rooms/{}/state/org.mindroom.purge_probe/{key}",
				enc(room_a)
			);
			let (status, content) = response(router, "GET", &uri, ALICE_TOKEN, None).await;
			state_readable.push(
				status == StatusCode::OK
					&& content["value"] == key
					&& get_pdu_id(services, event_id).await.is_some(),
			);
		}
		let survivor_present = get_pdu_id(services, &survivor).await.is_some();
		assert_eq!(
			(state_readable, survivor_present),
			(vec![true, true], true),
			"purge must preserve current state and the other room's surviving edit"
		);
		assert!(get_pdu_id(services, &foreign).await.is_some());
		let after = messages_chunk(router, &enc(room_a), ALICE_TOKEN).await;
		assert_edit_bundle(
			replace_bundle(find_event(&after, &original)),
			&survivor,
			"valid edit",
		);
		assert_edit_bundle(replace_bundle(find_event(&after, &control)), &latest, "new");
		services.edit_purge.purge_cycle().await?;
		for event in state_ids.iter().chain([&survivor, &foreign]) {
			assert!(
				get_pdu_id(services, event).await.is_some(),
				"protected event survives another scan"
			);
		}
		Ok(())
	}

	/// A real purge cycle deletes the superseded edit and keeps the newest; the
	/// original still bundles the surviving edit afterwards, and the dangling
	/// typed-index row the purge leaves for the deleted edit does not matter
	/// (it is older than the survivor, so newest-first never reaches it).
	async fn real_purge_still_bundles_survivor(
		services: &Arc<Services>,
		router: &Router,
		room_id: &str,
	) -> Result {
		let original = send_text(router, room_id, ALICE_TOKEN, "compose-m1", "thinking…").await;
		let edit1 = send_message(
			router,
			room_id,
			ALICE_TOKEN,
			"compose-e1",
			json!({
				"msgtype": "m.text",
				"body": "* obsoletepreview sharedneedle",
				"m.new_content": {"msgtype": "m.text", "body": "nestedonly"},
				"m.relates_to": {"rel_type": "m.replace", "event_id": original},
			}),
		)
		.await;
		let edit2 = send_edit(
			router,
			room_id,
			ALICE_TOKEN,
			"compose-e2",
			&original,
			"finalpreview sharedneedle",
		)
		.await;
		let old_id = get_pdu_id(services, &edit1)
			.await
			.expect("superseded edit PDU ID");
		let new_id = get_pdu_id(services, &edit2)
			.await
			.expect("surviving edit PDU ID");
		let shortroomid = services
			.short
			.get_shortroomid(room_id.try_into()?)
			.await?;
		let tokenids_present = || -> Result<Vec<bool>> {
			[
				("obsoletepreview", &old_id),
				("sharedneedle", &old_id),
				("sharedneedle", &new_id),
				("finalpreview", &new_id),
			]
			.into_iter()
			.map(|(word, id)| {
				let key =
					[shortroomid.to_be_bytes().as_slice(), word.as_bytes(), &[0xFF], id].concat();
				Ok(services.db["tokenids"]
					.get_blocking(&key)
					.present()?
					.is_some())
			})
			.collect()
		};
		for (word, count) in [("obsoletepreview", 1), ("nestedonly", 0), ("sharedneedle", 2)] {
			assert_eq!(search(router, room_id, word).await.0, count, "before purge: {word}");
		}
		assert_eq!(tokenids_present()?, [true; 4]);

		// Before the purge: the original bundles the newest edit.
		let chunk = messages_chunk(router, &enc(room_id), ALICE_TOKEN).await;
		assert_edit_bundle(
			replace_bundle(find_event(&chunk, &original)),
			&edit2,
			"finalpreview sharedneedle",
		);

		// The repeat cycle must leave the same PDU rows, postings and results.
		for _ in 0..2 {
			services.edit_purge.purge_cycle().await?;
			let pdus = &services.db["pduid_pdu"];
			assert!(pdus.get_blocking(&old_id).present()?.is_none());
			assert!(pdus.get_blocking(&new_id).present()?.is_some());

			let obsolete = search(router, room_id, "obsoletepreview").await;
			let shared = search(router, room_id, "sharedneedle").await;
			let final_preview = search(router, room_id, "finalpreview").await;
			assert_eq!(
				(
					(obsolete.0, obsolete.1.len()),
					(shared.0, shared.1.len()),
					(final_preview.0, final_preview.1.len()),
					tokenids_present()?
				),
				((0, 0), (1, 1), (1, 1), vec![false, false, true, true]),
				"after purge: (count, results) for obsoletepreview, sharedneedle, finalpreview, \
				 then raw postings"
			);
			assert_eq!(shared.1, [edit2.as_str()]);
			assert_eq!(final_preview.1, [edit2.as_str()]);
		}

		// After the purge: the original still bundles the surviving edit via the
		// typed index. This is the whole point — the purge does not need to
		// maintain relatesto_typed for history to stay correct.
		let chunk = messages_chunk(router, &enc(room_id), ALICE_TOKEN).await;
		assert_edit_bundle(
			replace_bundle(find_event(&chunk, &original)),
			&edit2,
			"finalpreview sharedneedle",
		);

		Ok(())
	}

	/// In-progress streaming previews keep the stream's own msgtype while
	/// attaching a long-text sidecar, as `url` (unencrypted room shape) or
	/// `file.url` (encrypted-room shape). A real purge deletes the superseded
	/// previews and their locally uploaded sidecars, keeps the sidecar the
	/// surviving preview references, and the original still bundles it.
	async fn streaming_preview_sidecars_follow_purge(
		services: &Arc<Services>,
		router: &Router,
		room_id: &str,
	) -> Result {
		let alice = user_id!("@alice:localhost");
		let sidecars = [
			"mxc://localhost/streamingSidecarUrl",
			"mxc://localhost/streamingSidecarFile",
			"mxc://localhost/streamingSidecarLatest",
		];
		for sidecar in sidecars {
			let mxc = Mxc::try_from(sidecar).expect("valid MXC");
			services
				.media
				.create(&mxc, Some(alice), None, Some("application/json"), b"{}")
				.await?;
			assert!(
				services
					.media
					.mxc_is_owned_by_user(&mxc, alice)
					.await
			);
		}
		let [url_mxc, file_mxc, latest_mxc] = sidecars;

		let original = send_message(
			router,
			room_id,
			ALICE_TOKEN,
			"stream-m1",
			json!({"msgtype": "m.notice", "body": "thinking…"}),
		)
		.await;
		let url_preview = send_streaming_preview(
			router,
			room_id,
			"stream-e1",
			&original,
			"first chunk",
			json!({"url": url_mxc}),
		)
		.await;
		let file_preview = send_streaming_preview(
			router,
			room_id,
			"stream-e2",
			&original,
			"second chunk",
			json!({"file": {"url": file_mxc, "v": "v2"}}),
		)
		.await;
		let latest_preview = send_streaming_preview(
			router,
			room_id,
			"stream-e3",
			&original,
			"third chunk",
			json!({"url": latest_mxc}),
		)
		.await;

		services.edit_purge.purge_cycle().await?;

		assert!(get_pdu_id(services, &url_preview).await.is_none());
		assert!(
			get_pdu_id(services, &file_preview)
				.await
				.is_none()
		);
		assert!(
			get_pdu_id(services, &latest_preview)
				.await
				.is_some()
		);
		for (sidecar, retained) in [(url_mxc, false), (file_mxc, false), (latest_mxc, true)] {
			let mxc = Mxc::try_from(sidecar).expect("valid MXC");
			assert_eq!(
				services.media.get_metadata(&mxc).await.is_some(),
				retained,
				"sidecar {sidecar} retained"
			);
		}

		let chunk = messages_chunk(router, &enc(room_id), ALICE_TOKEN).await;
		assert_edit_bundle(
			replace_bundle(find_event(&chunk, &original)),
			&latest_preview,
			"third chunk",
		);

		Ok(())
	}

	/// If the *newest* typed-index row is dangling (its PDU deleted the way the
	/// purge deletes events), the bundler skips it and falls through to the
	/// newest surviving edit instead of erroring or serving nothing.
	async fn dangling_newest_falls_through(
		services: &Arc<Services>,
		router: &Router,
		room_id: &str,
	) -> Result {
		let original = send_text(router, room_id, ALICE_TOKEN, "compose-m2", "thinking…").await;
		let edit1 =
			send_edit(router, room_id, ALICE_TOKEN, "compose-f1", &original, "draft one").await;
		let edit2 =
			send_edit(router, room_id, ALICE_TOKEN, "compose-f2", &original, "draft two").await;

		// Delete only the newest edit's PDU rows, as the purge's `delete_event`
		// does, leaving its typed-index row dangling as the newest candidate.
		// (Nothing is sent after this: edit2 is the room's forward extremity and
		// removing its PDU would break prev_event resolution of any later send.)
		purge_event_rows(services, &edit2).await?;

		let chunk = messages_chunk(router, &enc(room_id), ALICE_TOKEN).await;
		// The dangling newest (edit2) is skipped; edit1 is the surviving edit.
		assert_edit_bundle(replace_bundle(find_event(&chunk, &original)), &edit1, "draft one");

		Ok(())
	}

	async fn setup_room(services: &Arc<Services>) -> Result<(Router, String)> {
		let alice = user_id!("@alice:localhost");
		let bob = user_id!("@bob:localhost");
		for (user, token) in [(alice, ALICE_TOKEN), (bob, BOB_TOKEN)] {
			services
				.users
				.create(user, Some("password"), None)
				.await?;
			services
				.users
				.create_device(user, None, (Some(token), None), None, None, None)
				.await?;
		}

		let (state, _guard) = tuwunel_api::router::state::create(services.clone());
		let router = super::support::api_router(&services.server).with_state(state);

		let body = request(
			&router,
			"POST",
			"/_matrix/client/v3/createRoom",
			ALICE_TOKEN,
			Some(json!({"preset": "public_chat"})),
		)
		.await;
		let room_id = body["room_id"]
			.as_str()
			.expect("createRoom returns room_id")
			.to_owned();

		request(
			&router,
			"POST",
			&format!("/_matrix/client/v3/rooms/{}/join", enc(&room_id)),
			BOB_TOKEN,
			Some(json!({})),
		)
		.await;

		Ok((router, room_id))
	}

	/// Resolve an event's PduId, or `None` if its PDU rows are gone.
	async fn get_pdu_id(services: &Arc<Services>, event_id: &str) -> Option<Vec<u8>> {
		services
			.timeline
			.get_pdu_id(event_id.try_into().expect("valid event id"))
			.await
			.ok()
			.map(|id| id.as_bytes().to_vec())
	}

	/// Delete an event's PDU rows the way the purge's `delete_event` does,
	/// leaving its typed-index (`relatesto_typed`) and `tofrom_relation` rows
	/// dangling. The bundler resolves a candidate row to a PDU via
	/// `pduid_pdu`, so removing that row is what makes the row dangle.
	async fn purge_event_rows(services: &Arc<Services>, event_id: &str) -> Result {
		let pdu_id = services
			.timeline
			.get_pdu_id(event_id.try_into().expect("valid event id"))
			.await?;
		services.db["pduid_pdu"].remove(pdu_id.as_bytes());
		services.db["eventid_pduid"].remove(event_id.as_bytes());

		Ok(())
	}

	async fn search(router: &Router, room_id: &str, word: &str) -> (u64, Vec<String>) {
		let response = request(
			router,
			"POST",
			"/_matrix/client/v3/search",
			ALICE_TOKEN,
			Some(json!({"search_categories": {"room_events": {
				"search_term": word, "filter": {"rooms": [room_id]},
			}}})),
		)
		.await;
		let events = &response["search_categories"]["room_events"];
		let count = events["count"].as_u64().expect("search count");
		let ids = events["results"]
			.as_array()
			.expect("search results")
			.iter()
			.map(|hit| {
				hit["result"]["event_id"]
					.as_str()
					.expect("result event ID")
					.to_owned()
			})
			.collect();
		(count, ids)
	}

	async fn messages_chunk(router: &Router, room: &str, token: &str) -> Vec<JsonValue> {
		let messages = request(
			router,
			"GET",
			&format!("/_matrix/client/v3/rooms/{room}/messages?dir=b&limit=100"),
			token,
			None,
		)
		.await;

		messages["chunk"]
			.as_array()
			.expect("messages chunk")
			.clone()
	}

	/// Upstream serializes the bundled edit as a sync-shaped message-like event
	/// (`AnySyncMessageLikeEvent`): it carries `event_id`, `sender`, `type`,
	/// `origin_server_ts`, and the `m.new_content` edit payload, but not
	/// `room_id` (the parent event already carries the room context).
	fn assert_edit_bundle(bundle: &JsonValue, edit_id: &str, new_body: &str) {
		assert_eq!(
			bundle["event_id"], *edit_id,
			"bundle must be the surviving same-sender edit: {bundle}"
		);
		assert_eq!(bundle["sender"], "@alice:localhost", "bundle sender: {bundle}");
		assert_eq!(bundle["type"], "m.room.message", "bundle type: {bundle}");
		assert!(
			bundle["origin_server_ts"].is_u64(),
			"bundle must carry origin_server_ts (MindRoom Chat requires it): {bundle}"
		);
		assert_eq!(
			bundle["content"]["m.new_content"]["body"], *new_body,
			"bundle content must carry the edited m.new_content: {bundle}"
		);
		assert_eq!(
			bundle["content"]["m.relates_to"]["rel_type"], "m.replace",
			"bundle content must retain m.relates_to: {bundle}"
		);
	}

	fn replace_bundle(event: &JsonValue) -> &JsonValue {
		let bundle = &event["unsigned"]["m.relations"]["m.replace"];
		assert!(bundle.is_object(), "event must carry an m.replace bundle: {event}");
		bundle
	}

	fn find_event<'a>(chunk: &'a [JsonValue], event_id: &str) -> &'a JsonValue {
		chunk
			.iter()
			.find(|event| event["event_id"] == *event_id)
			.unwrap_or_else(|| panic!("event {event_id} not found in chunk"))
	}

	async fn send_text(
		router: &Router,
		room: &str,
		token: &str,
		txn_id: &str,
		body: &str,
	) -> String {
		send_message(router, room, token, txn_id, json!({"msgtype": "m.text", "body": body}))
			.await
	}

	async fn send_message(
		router: &Router,
		room: &str,
		token: &str,
		txn_id: &str,
		content: JsonValue,
	) -> String {
		let body = request(
			router,
			"PUT",
			&format!("/_matrix/client/v3/rooms/{room}/send/m.room.message/{txn_id}"),
			token,
			Some(content),
		)
		.await;

		body["event_id"]
			.as_str()
			.expect("send returns event_id")
			.to_owned()
	}

	async fn send_edit(
		router: &Router,
		room: &str,
		token: &str,
		txn_id: &str,
		target: &str,
		new_body: &str,
	) -> String {
		send_message(
			router,
			room,
			token,
			txn_id,
			json!({
				"msgtype": "m.text",
				"body": format!("* {new_body}"),
				"m.new_content": {"msgtype": "m.text", "body": new_body},
				"m.relates_to": {"rel_type": "m.replace", "event_id": target},
			}),
		)
		.await
	}

	/// Send an in-progress streaming preview edit the way the MindRoom runtime
	/// does: the stream's msgtype on both levels, with the sidecar fields and
	/// the long-text marker inside `m.new_content`.
	async fn send_streaming_preview(
		router: &Router,
		room: &str,
		txn_id: &str,
		target: &str,
		preview: &str,
		sidecar: JsonValue,
	) -> String {
		let mut new_content = json!({
			"msgtype": "m.notice",
			"body": preview,
			"io.mindroom.long_text": {
				"version": 2,
				"encoding": "matrix_event_content_json",
				"is_complete_content": true,
			},
		});
		for (key, value) in sidecar.as_object().expect("sidecar fields") {
			new_content[key.as_str()] = value.clone();
		}

		send_message(
			router,
			room,
			ALICE_TOKEN,
			txn_id,
			json!({
				"msgtype": "m.notice",
				"body": format!("* {preview}"),
				"m.new_content": new_content,
				"m.relates_to": {"rel_type": "m.replace", "event_id": target},
			}),
		)
		.await
	}

	async fn request(
		router: &Router,
		method: &str,
		uri: &str,
		token: &str,
		body: Option<JsonValue>,
	) -> JsonValue {
		let (status, body) = response(router, method, uri, token, body).await;
		assert_eq!(status, StatusCode::OK, "{method} {uri} should succeed: {body}");
		body
	}

	async fn response(
		router: &Router,
		method: &str,
		uri: &str,
		token: &str,
		body: Option<JsonValue>,
	) -> (StatusCode, JsonValue) {
		let request = Request::builder()
			.method(method)
			.uri(uri)
			.header(header::AUTHORIZATION, format!("Bearer {token}"))
			.header(header::CONTENT_TYPE, "application/json")
			.header("X-Forwarded-For", "127.0.0.1")
			.body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
			.expect("valid request");

		let response = router
			.clone()
			.oneshot(request)
			.await
			.expect("router response");

		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
			.await
			.expect("readable response body");
		(status, serde_json::from_slice(&bytes).expect("JSON response body"))
	}

	/// Percent-encode a room/event ID for use as a URI path segment.
	fn enc(id: &str) -> String {
		id.bytes()
			.map(|byte| match byte {
				| b'$' => "%24".to_owned(),
				| b'!' => "%21".to_owned(),
				| b':' => "%3A".to_owned(),
				| b'+' => "%2B".to_owned(),
				| b'/' => "%2F".to_owned(),
				| b'=' => "%3D".to_owned(),
				| b'?' => "%3F".to_owned(),
				| b'#' => "%23".to_owned(),
				| other => char::from(other).to_string(),
			})
			.collect()
	}
}
