use serde_json::json;

use super::{
	CDN, IMAGE, Platform, PostLink, PostUnavailable, bsky_document, parse_post, rendered, url,
};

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

pub(super) fn quoted_image() -> serde_json::Value {
	json!({"$type": "app.bsky.embed.record#view", "record": {
		"$type": "app.bsky.embed.record#viewRecord",
		"author": {"handle": "quote.example", "avatar": format!("{CDN}/quote-avatar")},
		"value": {"text": "Quoted"},
		"embeds": [{"$type": "app.bsky.embed.images#view", "images": [{"thumb": format!("{CDN}/quote-image")}]}],
	}})
}

#[test]
fn bluesky_preview_rejects_hidden_posts_and_omits_hidden_quotes() {
	for label in ["!no-unauthenticated", "!hide", "!takedown", "!warn"] {
		for owner in ["author", "post"] {
			let labels = json!([{"val": label}]);
			let mut top_level = bsky_document(&quoted_image());
			let post = &mut top_level["posts"][0];
			if owner == "author" {
				post["author"]["labels"] = labels.clone();
			} else {
				post["labels"] = labels.clone();
			}
			assert!(
				matches!(
					parse_post(&top_level, Platform::Bluesky),
					Err(PostUnavailable::Suppressed)
				),
				"{owner}: {label}"
			);

			let mut embed = quoted_image();
			let quote = &mut embed["record"];
			if owner == "author" {
				quote["author"]["labels"] = labels;
			} else {
				quote["labels"] = labels;
			}
			let result = rendered(&bsky_document(&embed), Platform::Bluesky);
			assert!(
				result
					.mindroom_preview
					.expect("public parent")
					.quote
					.is_none(),
				"{owner}: {label}"
			);
		}
	}
}

#[test]
fn bluesky_preview_never_relays_sensitive_media() {
	for label in [
		"porn",
		"sexual",
		"sexual-figurative",
		"nudity",
		"graphic-media",
		"gore",
		"self-harm",
		"sensitive",
	] {
		let mut doc = bsky_document(
			&json!({"$type": "app.bsky.embed.images#view", "images": [{"fullsize": format!("{CDN}/sensitive")}]}),
		);
		let post = &mut doc["posts"][0];
		let val = json!([{"val": label}]);
		match label {
			| "porn" =>
				post["record"]["labels"] =
					json!({"$type": "com.atproto.label.defs#selfLabels", "values": val}),
			| "nudity" => post["embed"]["labels"] = val,
			| _ => post["labels"] = val,
		}
		let parsed = parse_post(&doc, Platform::Bluesky).expect("sensitive text is public");
		assert_eq!(parsed.checked_urls().count(), 0, "{label}");
		let rendered = rendered(&doc, Platform::Bluesky);
		assert!(rendered.image.is_none(), "{label}");
		assert!(
			rendered
				.mindroom_preview
				.expect("text preview")
				.media
				.is_empty(),
			"{label}"
		);
	}
}

#[test]
fn bluesky_preview_omits_quotes_on_sensitive_posts_and_sensitive_quotes() {
	let mut embed = quoted_image();
	embed["labels"] = json!([{"val": "sensitive"}]);
	let parent = bsky_document(&embed);
	let parsed = parse_post(&parent, Platform::Bluesky).expect("public parent text");
	assert_eq!(parsed.checked_urls().count(), 0, "an embed warning suppresses all relay URLs");
	let data = rendered(&parent, Platform::Bluesky);
	assert!(data.image.is_none());
	let post = data.mindroom_preview.expect("public parent");
	assert_eq!(post.text, "A Bluesky post");
	assert!(post.media.is_empty());
	assert!(post.quote.is_none(), "an embed warning must also hide quote text");

	for label in ["graphic-media", "sexual-figurative", "self-harm", "sensitive"] {
		let mut embed = quoted_image();
		embed["record"]["value"]["labels"]["values"] = json!([{"val": label}]);
		let parent = bsky_document(&embed);
		let parsed = parse_post(&parent, Platform::Bluesky).expect("public parent");
		assert_eq!(
			parsed.checked_urls().count(),
			1,
			"{label}: only the parent avatar may be relayed"
		);
		let data = rendered(&parent, Platform::Bluesky);
		let post = data.mindroom_preview.expect("public parent");
		assert_eq!(post.text, "A Bluesky post");
		assert!(post.quote.is_none(), "{label}: sensitive quotes must be omitted entirely");
	}
}

#[test]
fn bluesky_text_only_preview_reuses_avatar_for_og_image() {
	let data = rendered(&bsky_document(&serde_json::Value::Null), Platform::Bluesky);
	let post = data.mindroom_preview.expect("text post");
	assert_eq!(data.image.as_deref(), Some(IMAGE));
	assert_eq!(post.author.avatar.as_deref(), data.image.as_deref());
	assert_eq!(
		(data.image_width, data.image_height, data.image_size),
		(Some(160), Some(90), Some(255))
	);
	assert!(post.media.is_empty());
}
