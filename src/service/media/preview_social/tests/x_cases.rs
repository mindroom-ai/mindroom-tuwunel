use minicbor_serde::{from_slice, to_vec};
use serde_json::{Value, json};

use super::{CDN, IMAGE, Platform, PostLink, UrlPreviewData, rendered, url, x_document};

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

	for url in [
		"javascript:alert(1)",
		"https://example.org/quote",
		"https://x.com.example.org/quote",
	] {
		doc["tweet"]["quote"]["url"] = json!(url);
		let sanitized = rendered(&doc, Platform::X)
			.mindroom_preview
			.expect("post");
		assert!(sanitized.quote.expect("kept quote").url.is_none(), "{url}");
	}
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
