use minicbor_serde::{from_slice, to_vec};
use serde_json::json;

use super::{Platform, PostLink, UrlPreviewData, Value, decode_json, parse_post, render_post};

const IMAGE: &str = "mxc://relay.example/primary";
const CDN: &str = "https://cdn.example";

fn url(raw: &str) -> url::Url { url::Url::parse(raw).expect("parse fixture URL") }

#[test]
fn bluesky_preview_matches_only_post_urls() {
	for (raw, actor, key) in [
		("https://BSKY.APP/profile/alex.example/post/r_1?x=y", "alex.example", "r_1"),
		("https://www.bsky.app/profile/did:plc:ab1/post/r-2", "did:plc:ab1", "r-2"),
		(
			"https://bsky.app/profile/did:web:example.org:alex/post/r.3",
			"did:web:example.org:alex",
			"r.3",
		),
	] {
		assert!(
			matches!(PostLink::parse(&url(raw), false), Some(PostLink::Bluesky(a, k)) if (a, k) == (actor, key))
		);
	}

	for raw in [
		"https://bsky.app.example/profile/alex.example/post/r1",
		"ftp://bsky.app/profile/alex.example/post/r1",
		"https://bsky.app/profile/alex.example/post/",
		"https://bsky.app/profile/alex.example/post/r1/other",
		"https://bsky.app/profile/alex.example/post/r1/",
		"https://bsky.app/profile/alex%2Fexample/post/r1",
		"https://bsky.app/profile/alex.example/post/r%3Fz",
		"https://bsky.app/profile/alex.example/post/r:key",
		"https://bsky.app/profile/did:plc/post/r1",
		"https://bsky.app/profile/did:plc:/post/r1",
	] {
		assert!(PostLink::parse(&url(raw), true).is_none(), "{raw}");
	}
	let long = url(&format!("https://bsky.app/profile/alex.example/post/{}", "r".repeat(513)));
	assert!(PostLink::parse(&long, false).is_none());
}

#[test]
fn x_preview_requires_opt_in_and_a_valid_status_url() {
	for (raw, name, id) in [
		("https://X.COM/name_1/status/12", "name_1", "12"),
		("https://www.x.com/alex/status/12/photo/2", "alex", "12"),
		("https://mobile.x.com/i/web/status/3/video/1?s=20", "i", "3"),
		("https://twitter.com/alex/statuses/4", "alex", "4"),
		("https://www.twitter.com/i/status/5", "i", "5"),
		("https://mobile.twitter.com/alex/status/6", "alex", "6"),
	] {
		let url = url(raw);
		assert!(PostLink::parse(&url, false).is_none(), "{raw}");
		assert!(
			matches!(PostLink::parse(&url, true), Some(PostLink::X(n, i)) if (n, i) == (name, id))
		);
	}

	for raw in [
		"https://x.com.example/alex/status/12",
		"https://x.com/al-ex/status/12",
		"https://x.com/alex/status/",
		"https://x.com/alex/status/+12",
		"https://x.com/alex/status/12345678901234567890123456",
		"https://x.com/abcdefghijklmnopqrstuvwxyz_1234/status/1",
		"https://x.com//status/12",
		"https://x.com/alex/status/12/video/a",
		"https://x.com/alex/status/12/photo/1/other",
		"https://x.com/alex/web/status/12",
	] {
		assert!(PostLink::parse(&url(raw), true).is_none(), "{raw}");
	}
}

fn bsky_document(embed: &Value) -> Value {
	json!({"posts": [{
		"author": {"handle": "alex.example", "avatar": format!("{CDN}/alex"), "verification": {"verifiedStatus": "valid"}},
		"record": {"text": "A Bluesky post", "createdAt": "2026-03-29T01:02:03.123+02:00"},
		"embed": embed,
	}]})
}

fn x_document(media: &Value) -> Value {
	json!({"code": 200, "tweet": {
		"author": {"name": "Alex", "screen_name": "@alex", "avatar_url": format!("{CDN}/alex"), "verification": {"verified": false}},
		"text": "An X post", "created_timestamp": 0, "media": media,
	}})
}

fn rendered(doc: &Value, platform: Platform) -> UrlPreviewData {
	let original = url(match platform {
		| Platform::Bluesky => "https://bsky.app/profile/alex.example/post/r1?original=1",
		| Platform::X => "https://x.com/alex/status/1?original=1",
	});
	let post = parse_post(doc, platform).expect("valid post");
	assert!(post.checked_urls().all(|url| url.is_ok()));
	let measured = if post.primary().is_some() {
		UrlPreviewData {
			image: Some(IMAGE.to_owned()),
			image_width: Some(160),
			image_height: Some(90),
			image_size: Some(255),
			..Default::default()
		}
	} else {
		UrlPreviewData::default()
	};
	render_post(&original, platform, post, measured, |raw| {
		format!("mxc://relay.example{}", url(raw).path())
	})
}

#[test]
fn bluesky_preview_maps_photos_and_reuses_the_measured_image() {
	for count in 1..=5 {
		let images: Vec<_> = (0..count)
			.map(|i| {
				json!({
					"fullsize": if i == 1 { String::new() } else { format!("{CDN}/full{i}") },
					"thumb": format!("{CDN}/thumb{i}"), "alt": format!("Photo {i}"),
					"aspectRatio": {"width": 4, "height": 3},
				})
			})
			.collect();
		let data = rendered(
			&bsky_document(&json!({"$type": "app.bsky.embed.images#view", "images": images})),
			Platform::Bluesky,
		);
		let post = data.mindroom_preview.expect("structured preview");
		assert_eq!(data.title.as_deref(), Some("alex.example (@alex.example)"));
		assert_eq!(data.description.as_deref(), Some("A Bluesky post"));
		assert_eq!(data.site_name.as_deref(), Some("Bluesky"));
		assert_eq!(data.image.as_deref(), Some(IMAGE));
		assert_eq!(
			(data.image_width, data.image_height, data.image_size),
			(Some(160), Some(90), Some(255))
		);
		assert_eq!(data.image_alt.as_deref(), Some("Photo 0"));
		assert_eq!(data.og_type.as_deref(), Some("article"));
		assert_eq!(
			data.og_url.as_deref(),
			Some("https://bsky.app/profile/alex.example/post/r1?original=1")
		);
		assert_eq!(data.twitter_card.as_deref(), Some("summary_large_image"));
		assert_eq!(post.author.avatar.as_deref(), Some("mxc://relay.example/alex"));
		assert_eq!(post.author.verified, Some(true));
		assert_eq!(post.created_at.as_deref(), Some("2026-03-28T23:02:03.123Z"));
		assert_eq!(post.media.len(), count.min(4));
		assert_eq!(post.media[0].url, IMAGE);
		assert_eq!(post.media[0].kind, "image");
		assert_eq!((post.media[0].width, post.media[0].height), (Some(4), Some(3)));
		if count > 1 {
			assert_eq!(post.media[1].url, "mxc://relay.example/thumb1");
		}
	}
}

#[test]
fn bluesky_preview_keeps_hls_poster_and_one_quote() {
	let record = json!({"$type": "app.bsky.embed.record#view", "record": {
		"$type": "app.bsky.embed.record#viewRecord",
		"uri": "at://did:plc:beatrice/app.bsky.feed.post/r2",
		"author": {"handle": "beatrice.example", "displayName": "Beatrice"},
		"value": {"text": "Quoted", "createdAt": "2026-03-29T04:00:00Z"},
		"embeds": [
			{"$type": "app.bsky.embed.record#view", "record": {"$type": "app.bsky.embed.record#viewRecord"}},
			{"$type": "app.bsky.embed.images#view", "images": [{"fullsize": format!("{CDN}/quote-full"), "thumb": format!("{CDN}/quote-thumb")}]},
		],
	}});
	let video = json!({"$type": "app.bsky.embed.video#view", "playlist": format!("{CDN}/video.m3u8"), "thumbnail": format!("{CDN}/poster"), "alt": "A video", "aspectRatio": {"width": 16, "height": 9}});
	let with_media =
		json!({"$type": "app.bsky.embed.recordWithMedia#view", "record": record, "media": video});
	for embed in [record, with_media] {
		let data = rendered(&bsky_document(&embed), Platform::Bluesky);
		let post = data.mindroom_preview.expect("structured preview");
		let quote = post.quote.expect("quote");
		assert_eq!(quote.author.handle, "@beatrice.example");
		assert_eq!(quote.text, "Quoted");
		assert_eq!(quote.created_at.as_deref(), Some("2026-03-29T04:00:00Z"));
		assert_eq!(
			quote.url.as_deref(),
			Some("https://bsky.app/profile/beatrice.example/post/r2")
		);
		assert_eq!(quote.media_thumbnail.as_deref(), Some("mxc://relay.example/quote-thumb"));
		assert!(data.video.is_none());
		if embed["$type"] == "app.bsky.embed.recordWithMedia#view" {
			assert_eq!(post.media[0].kind, "image");
			assert_eq!(post.media[0].url, IMAGE);
			assert_eq!(data.image_alt.as_deref(), Some("A video"));
		} else {
			assert!(post.media.is_empty());
			assert_eq!(data.twitter_card.as_deref(), Some("summary"));
		}
	}
}

#[test]
fn bluesky_preview_relays_direct_mp4_but_never_hls() {
	let video = |playlist| {
		bsky_document(&json!({
			"$type": "app.bsky.embed.video#view", "playlist": playlist,
			"thumbnail": format!("{CDN}/poster"),
		}))
	};
	let direct = video("https://cdn.example/clip.MP4?download=1");
	let preview = rendered(&direct, Platform::Bluesky);
	let post = preview
		.mindroom_preview
		.expect("structured preview");
	assert_eq!(preview.video.as_deref(), Some("mxc://relay.example/clip.MP4"));
	assert_eq!(post.media[0].kind, "video");
	assert_eq!(post.media[0].thumbnail.as_deref(), Some(IMAGE));

	let hls = video("https://cdn.example/playlist.m3u8");
	let preview = rendered(&hls, Platform::Bluesky);
	let post = preview
		.mindroom_preview
		.expect("structured preview");
	assert!(preview.video.is_none());
	assert_eq!(post.media[0].kind, "image");
	assert_eq!(post.media[0].url, IMAGE);
}

#[test]
fn social_preview_rejects_bad_documents_and_selected_non_http_media() {
	let error = decode_json(b"{not json").expect_err("malformed JSON must be rejected");
	assert!(
		error
			.to_string()
			.contains("Invalid social API JSON")
	);
	assert!(parse_post(&json!({"posts": []}), Platform::Bluesky).is_none());
	assert!(parse_post(&json!({"code": 404}), Platform::X).is_none());
	assert!(parse_post(&json!({"code": 200, "tweet": null}), Platform::X).is_none());

	let bad = bsky_document(&json!({"$type": "app.bsky.embed.images#view", "images": [
		{"fullsize": format!("{CDN}/safe")}, {"fullsize": "file:///bad"},
	]}));
	let parsed = parse_post(&bad, Platform::Bluesky).expect("has a post");
	assert!(parsed.checked_urls().any(|url| url.is_err()));
	let bad = x_document(&json!({"all": [{"type": "photo", "url": "ftp://cdn.example/photo"}]}));
	let parsed = parse_post(&bad, Platform::X).expect("has a post");
	assert!(parsed.checked_urls().any(|url| url.is_err()));
}

#[test]
fn x_preview_maps_up_to_four_photos_and_clamps_unicode_text() {
	for count in 1..=5 {
		let photos: Vec<_> = (0..count).map(|i| json!({
			"type": "photo", "url": format!("{CDN}/photo{i}"), "width": 640, "height": 480, "altText": "Example photo",
		})).collect();
		let mut doc = x_document(
			&json!({"all": photos, "photos": [{"url": "https://cdn.example/ignored"}]}),
		);
		doc["tweet"]["text"] = json!(format!("{}🦋! truncated", "a".repeat(3999)));
		let data = rendered(&doc, Platform::X);
		let post = data.mindroom_preview.expect("structured preview");
		assert_eq!(post.text.chars().count(), 4000);
		assert!(post.text.ends_with('🦋'));
		assert_eq!(data.description.as_deref(), Some(post.text.as_str()));
		assert_eq!(data.site_name.as_deref(), Some("X"));
		assert_eq!(data.title.as_deref(), Some("Alex (@alex)"));
		assert_eq!(data.image_alt.as_deref(), Some("Example photo"));
		assert_eq!(post.created_at.as_deref(), Some("1970-01-01T00:00:00Z"));
		assert_eq!(post.author.verified, Some(false));
		assert_eq!(post.media.len(), count.min(4));
		assert_eq!(post.media[0].url, IMAGE);
		if count > 1 {
			assert_eq!(post.media[1].url, "mxc://relay.example/photo1");
		}
	}
}

#[test]
fn x_preview_video_poster_and_single_quote_roundtrip() {
	let mut doc = x_document(&json!({"all": [], "videos": [
		{"type": "gif", "url": format!("{CDN}/video.mp4?download=1"), "thumbnail_url": format!("{CDN}/poster"), "width": 640, "height": 480},
		{"type": "video", "url": format!("{CDN}/video.m3u8"), "thumbnail_url": format!("{CDN}/hls-poster")},
	]}));
	doc["tweet"]["quote"] = json!({
		"author": {"name": "Beatrice", "screen_name": "beatrice"}, "text": "Quoted",
		"created_at": "Wed Mar 29 01:02:03 +0000 2023", "url": "https://x.com/beatrice/status/2",
		"media": {"photos": [{"url": format!("{CDN}/quote-photo")}]},
		"quote": {"author": {"screen_name": "never"}, "text": "Never surfaced"},
	});

	let data = rendered(&doc, Platform::X);
	let json = serde_json::to_value(&data).expect("encode JSON");
	assert_eq!(json["og:video"], "mxc://relay.example/video.mp4");
	assert_eq!(json["og:video:type"], "video/mp4");
	assert_eq!(json["og:video:width"], 640);
	assert_eq!(json["og:video:height"], 480);
	assert_eq!(json["twitter:card"], "summary_large_image");
	let post = &json["io.mindroom.preview"];
	assert_eq!(post["version"], 1);
	assert_eq!(post["kind"], "post");
	assert_eq!(post["platform"], "x");
	assert_eq!(post["media"][0]["kind"], "video");
	assert_eq!(post["media"][0]["url"], json["og:video"]);
	assert_eq!(post["media"][0]["thumbnail"], IMAGE);
	assert_eq!(post["media"][0]["mime_type"], "video/mp4");
	assert_eq!(post["media"][1]["kind"], "image");
	assert_eq!(post["media"][1]["url"], "mxc://relay.example/hls-poster");
	assert_eq!(post["quote"]["url"], "https://x.com/beatrice/status/2");
	assert_eq!(post["quote"]["text"], "Quoted");
	assert_eq!(post["quote"]["created_at"], "2023-03-29T01:02:03Z");
	assert_eq!(post["quote"]["media_thumbnail"], "mxc://relay.example/quote-photo");
	assert!(post["quote"].get("quote").is_none());
	assert!(post["quote"]["author"].get("avatar").is_none());

	let cbor: UrlPreviewData =
		from_slice(&to_vec(&data).expect("encode CBOR")).expect("decode CBOR");
	let from_json: UrlPreviewData = serde_json::from_value(json.clone()).expect("decode JSON");
	for decoded in [cbor, from_json] {
		assert_eq!(serde_json::to_value(decoded).expect("re-encode JSON"), json);
	}

	doc["tweet"]["quote"]["url"] = json!("javascript:alert(1)");
	let sanitized = rendered(&doc, Platform::X)
		.mindroom_preview
		.expect("post");
	assert!(sanitized.quote.expect("kept quote").url.is_none());
}

#[test]
fn text_only_preview_omits_empty_media_and_quote() {
	let doc = x_document(&Value::Null);
	let json = serde_json::to_value(rendered(&doc, Platform::X)).expect("encode JSON");
	assert_eq!(json["twitter:card"], "summary");
	assert!(json.get("og:image").is_none());
	assert!(json["io.mindroom.preview"].get("media").is_none());
	assert!(json["io.mindroom.preview"].get("quote").is_none());
}
