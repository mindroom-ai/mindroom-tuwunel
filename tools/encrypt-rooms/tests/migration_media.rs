mod common;

use anyhow::Result;
use common::{Fixture, alice, exports, other, room};
use ruma::{OwnedMxcUri, room_id};
use serde_json::{Value, json};
use tuwunel_encrypt_rooms::{MigrationOptions, crypto::MEGOLM, migrate};

#[tokio::test]
async fn removes_media_in_scrubbed_sidecars_unless_retained_elsewhere() -> Result<()> {
	async fn sidecar(f: &Fixture, name: &str, content: Value) -> Result<Value> {
		let url = f
			.media(name, &serde_json::to_vec(&content)?)
			.await?;
		Ok(json!({"msgtype":"m.notice", "body":"sidecar preview", "url":url,
			"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}}))
	}

	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let image = f
		.media("unique", b"only in a redaction original")
		.await?;
	let shared = f
		.media("shared", b"also in a retained sidecar")
		.await?;
	let nested =
		sidecar(&f, "nested", json!({"url":image, "info":{"thumbnail_url":shared}})).await?;
	let original = sidecar(&f, "original", json!({"nested":nested})).await?;
	let id = f
		.append(room(), alice(), "m.room.message", None, original.clone())
		.await?;
	let mut row = f.stored(&id).await?;
	s.db["eventid_originalpdu"].insert(&id, serde_json::to_vec(&row)?);
	row["content"] = json!({});
	f.patch(&id, &row).await?;

	let retained = sidecar(&f, "retained", json!({"url":shared})).await?;
	f.append(other(), alice(), "m.room.message", None, retained)
		.await?;
	let orphan_image = f
		.media("orphan_image", b"only in a scrubbed outlier")
		.await?;
	let orphan = sidecar(&f, "orphan", json!({"url":orphan_image})).await?;
	row["event_id"] = json!("$orphan");
	row["content"] = orphan.clone();
	s.db["eventid_outlierpdu"].insert("$orphan", serde_json::to_vec(&row)?);

	let mut opts = MigrationOptions {
		delete_unreferenced_media: true,
		compact: false,
		..MigrationOptions::default()
	};
	let rooms = [room().to_owned()];
	let dry_run = migrate(s, &rooms, &opts).await?;
	assert!(dry_run.media.deleted.is_empty());
	assert!(dry_run.media.eligible.contains(&image));
	assert_eq!(dry_run.media.retained, std::slice::from_ref(&shared));
	opts.apply = true;
	let report = migrate(s, &rooms, &opts).await?;
	for url in [
		&image,
		nested["url"].as_str().unwrap(),
		original["url"].as_str().unwrap(),
		&orphan_image,
		orphan["url"].as_str().unwrap(),
	] {
		assert!(
			report
				.media
				.deleted
				.iter()
				.any(|deleted| deleted == url),
			"not deleted: {url}"
		);
		assert!(
			s.media
				.get_stored(&OwnedMxcUri::from(url).parts()?)
				.await
				.is_err()
		);
	}
	assert_eq!(report.media.retained, std::slice::from_ref(&shared));
	assert_eq!(
		s.media
			.get_stored(&OwnedMxcUri::from(shared).parts()?)
			.await?
			.content,
		b"also in a retained sidecar"
	);
	Ok(())
}

#[tokio::test]
async fn pending_delayed_sidecar_protects_media_in_another_room() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.room(other(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let bytes = b"shared attachment";
	let image = f.media("scheduled_image", bytes).await?;
	let image_content = json!({"msgtype":"m.image", "body":"image", "url":image});
	f.append(room(), alice(), "m.room.message", None, image_content.clone())
		.await?;
	let sidecar = f
		.media("scheduled_sidecar", &serde_json::to_vec(&image_content)?)
		.await?;
	let content = json!({"msgtype":"m.notice", "body":"sidecar preview", "url":sidecar,
		"io.mindroom.long_text":{"version":2,"encoding":"matrix_event_content_json"}});
	let delay = f.schedule_message(other(), &content)?;

	let dir = f.dir.path().join("exports");
	let report = migrate(s, &[room().to_owned()], &MigrationOptions {
		apply: true,
		delete_unreferenced_media: true,
		compact: false,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(report.media.retained, std::slice::from_ref(&image));
	let sent = s
		.delayed_events
		.send(&delay, Some(alice()))
		.await?;
	assert_eq!(f.stored(&sent).await?["content"], content);
	assert_eq!(
		s.media
			.get_stored(&OwnedMxcUri::from(image).parts()?)
			.await?
			.content,
		bytes
	);
	Ok(())
}

#[tokio::test]
async fn non_pdu_references_keep_plaintext_media() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let avatar = f.media("avatar", b"avatar image").await?;
	let preview = f.media("preview", b"preview image").await?;
	for url in [&avatar, &preview] {
		f.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.image", "body":"image", "url":url}),
		)
		.await?;
	}
	s.db["userid_avatarurl"].insert(alice(), avatar.as_bytes());
	// A non-JSON value with invalid UTF-8 must still protect the embedded MXC.
	let binary = [&[0xFF_u8, 0], preview.as_bytes(), &[0xFE]].concat();
	s.db["url_preview"].insert("https://example.com/preview", binary);

	let dir = f.dir.path().join("exports");
	let report = migrate(s, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
		delete_unreferenced_media: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(report.preflight.rooms[0].events.encrypted_events, 2);
	assert!(report.media.eligible.is_empty() && report.media.deleted.is_empty());
	assert_eq!(report.media.retained, [avatar.clone(), preview.clone()]);
	for (url, bytes) in [(avatar, b"avatar image".as_slice()), (preview, b"preview image")] {
		let mxc = OwnedMxcUri::from(url);
		assert_eq!(s.media.get_stored(&mxc.parts()?).await?.content, bytes);
	}
	Ok(())
}

#[tokio::test]
async fn membership_state_references_keep_plaintext_media() -> Result<()> {
	let f = Fixture::new().await?;
	let s = &f.services;
	f.room(room(), false).await?;
	f.encryption(room(), MEGOLM).await?;
	let bytes = b"attachment shared with room state";
	let mut attachments = Vec::new();
	for (column, name, state_room) in [
		("userroomid_invitestate", "invite", room_id!("!invite:example.com")),
		("userroomid_knockedstate", "knock", room_id!("!knock:example.com")),
		("userroomid_leftstate", "left", room_id!("!left:example.com")),
	] {
		let url = f.media(name, bytes).await?;
		f.append(
			room(),
			alice(),
			"m.room.message",
			None,
			json!({"msgtype":"m.image", "body":"image", "url":url}),
		)
		.await?;
		let mut avatar = json!({
			"type": "m.room.avatar", "state_key": "", "sender": alice(),
			"content": {"url": url},
		});
		if column == "userroomid_leftstate" {
			avatar["event_id"] = json!("$avatar");
			avatar["origin_server_ts"] = json!(1);
		}
		s.db[column].put_raw((alice(), state_room), serde_json::to_vec(&[avatar])?);
		attachments.push((column, url));
	}

	let dir = f.dir.path().join("exports");
	let report = migrate(s, &[room().to_owned()], &MigrationOptions {
		apply: true,
		compact: false,
		delete_unreferenced_media: true,
		delivery: exports(&dir),
		..MigrationOptions::default()
	})
	.await?;
	assert_eq!(report.preflight.rooms[0].events.encrypted_events, attachments.len());
	for (column, url) in attachments {
		assert!(report.media.retained.contains(&url), "{column} did not protect {url}");
		assert!(!report.media.deleted.contains(&url), "deleted {url} referenced by {column}");
		let mxc = OwnedMxcUri::from(url);
		assert_eq!(s.media.get_stored(&mxc.parts()?).await?.content, bytes);
	}
	Ok(())
}
