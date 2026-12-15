//! Root receipts need a visible witness, even if the stored preview is unusable.

use std::sync::Arc;

use axum::Extension;
use serde_json::json;
use tokio::sync::Notify;
use tuwunel_core::Result;
use tuwunel_matrix::Event;

use super::{
	EXT, READ_TYPES,
	fixture::{Client, router},
	frame_slots, message, post, redact, slot, stored_receipts,
	support::Harness,
	syncs,
};

#[test]
fn root_receipts_require_a_reply_visible_to_the_requester() -> Result {
	Harness::new("sync-receipt-target-root", ["logging.enable=false".into()])?.with_services(
		async |services| {
			let (router, _guard) = router(&services);
			let router = router.layer(Extension(Arc::new(Notify::new())));
			let reader = Client::new(&router, &services, "reader").await?;
			let author = Client::new(&router, &services, "author").await?;
			let room = author.create_room(false).await?;
			let hidden = message(&author, &room, "hidden-thread-root", None).await?;
			let visible = message(&author, &room, "visible-thread-root", None).await?;
			message(&author, &room, "shared-reply", Some(("m.thread", &visible))).await?;

			// Both roots have shared history, but their newest replies are invisible
			// to the reader. Only the second root has an earlier visible reply.
			author
				.put_state(
					&room,
					"m.room.history_visibility",
					"",
					json!({"history_visibility": "joined"}),
				)
				.await;
			for (root, txn) in [(&hidden, "hidden-only"), (&visible, "hidden-latest")] {
				let reply = message(&author, &room, txn, Some(("m.thread", root))).await?;
				let pdu = services
					.timeline
					.get_non_outlier_pdu(root)
					.await?;
				assert_eq!(pdu.thread_latest_event()?.map(|(id, _)| id), Some(reply));
			}
			author
				.action(&room, "invite", json!({"user_id": reader.user}))
				.await;
			reader.action(&room, "join", json!({})).await;
			for root in [&hidden, &visible] {
				for kind in READ_TYPES {
					post(&reader, &room, kind, root, json!({"thread_id": root})).await;
				}
			}

			let pdu = services
				.timeline
				.get_non_outlier_pdu(&visible)
				.await?;
			let expected =
				json!({"origin_server_ts": pdu.origin_server_ts(), "thread_id": visible});
			let stored = frame_slots(&stored_receipts(&services, &room, &reader.user).await?);
			for (version, frame) in ["v3", "v5"]
				.into_iter()
				.zip(syncs(&reader, &room).await)
			{
				let receipts = frame_slots(&frame);
				for root in [&hidden, &visible] {
					assert_eq!(
						receipts[root.as_str()],
						stored[root.as_str()],
						"{version} {root}"
					);
				}
				for kind in READ_TYPES {
					let data = slot(&frame, &hidden, kind, &reader.user);
					assert!(
						data.get(EXT).is_none(),
						"{version} {kind} with only a hidden reply: {data}"
					);
					let data = slot(&frame, &visible, kind, &reader.user);
					assert_eq!(
						data[EXT], expected,
						"{version} {kind} with an earlier visible reply"
					);
				}
			}

			// The hidden-only thread requires the fallback, even though the root
			// is outside the sync timeline. A truncated relation key must not
			// turn its optional hint into a sync failure.
			let id = services.timeline.get_pdu_id(&hidden).await?;
			services.db["tofrom_relation"].insert(&id.pdu_count().to_be_bytes(), []);
			for frame in syncs(&reader, &room).await {
				for kind in READ_TYPES {
					assert_eq!(
						slot(&frame, &hidden, kind, &reader.user),
						&stored[hidden.as_str()][kind][reader.user.as_str()]
					);
				}
			}
			Ok(())
		},
	)
}

#[test]
fn root_receipts_find_a_reply_when_redaction_omits_the_preview() -> Result {
	Harness::new("sync-receipt-target-root-redaction", [
		"logging.enable=false".into(),
		"rooms.redaction.thread_latest_reply_search_limit=1".into(),
	])?
	.with_services(async |services| {
		let (router, _guard) = router(&services);
		let router = router.layer(Extension(Arc::new(Notify::new())));
		let reader = Client::new(&router, &services, "reader").await?;
		let author = Client::new(&router, &services, "author").await?;
		let room = author.create_room(false).await?;
		author
			.action(&room, "invite", json!({"user_id": reader.user}))
			.await;
		reader.action(&room, "join", json!({})).await;

		let root = message(&author, &room, "root", None).await?;
		message(&author, &room, "surviving-reply", Some(("m.thread", &root))).await?;
		let latest = message(&author, &room, "latest-reply", Some(("m.thread", &root))).await?;
		redact(&author, &room, &latest).await;

		let pdu = services
			.timeline
			.get_non_outlier_pdu(&root)
			.await?;
		assert_eq!(pdu.thread_count()?, Some(1));
		assert!(pdu.thread_latest_event()?.is_none());
		for kind in READ_TYPES {
			post(&reader, &room, kind, &root, json!({"thread_id": root})).await;
		}

		let expected = json!({"origin_server_ts": pdu.origin_server_ts(), "thread_id": root});
		for (version, frame) in ["v3", "v5"]
			.into_iter()
			.zip(syncs(&reader, &room).await)
		{
			for kind in READ_TYPES {
				let data = slot(&frame, &root, kind, &reader.user);
				assert_eq!(data[EXT], expected, "{version} {kind}");
			}
		}
		Ok(())
	})
}
