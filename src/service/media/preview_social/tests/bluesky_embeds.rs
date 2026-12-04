use serde_json::{Value, json};

use super::{
	CDN, IMAGE, Platform, PostUnavailable, bluesky_cases::quoted_image, bsky_document,
	parse_post, rendered,
};

fn gallery() -> Value {
	let mut items = vec![json!({"$type": "app.bsky.embed.gallery#unknown"})];
	items.extend((0..5).map(|i| {
		json!({
			"$type": "app.bsky.embed.gallery#viewImage",
			"fullsize": if i == 1 { String::new() } else { format!("{CDN}/full{i}") },
			"thumbnail": format!("{CDN}/thumb{i}"), "alt": format!("Gallery photo {i}"),
			"aspectRatio": {"width": 4, "height": 3},
		})
	}));
	json!({"$type": "app.bsky.embed.gallery#view", "items": items})
}

#[test]
fn bluesky_gallery_preview_maps_only_four_images_standalone_and_with_quote() {
	let gallery = gallery();
	let with_quote = json!({"$type": "app.bsky.embed.recordWithMedia#view", "media": gallery, "record": quoted_image()});
	for (embed, quoted) in [(gallery, false), (with_quote, true)] {
		let data = rendered(&bsky_document(&embed), Platform::Bluesky);
		let post = data.mindroom_preview.expect("gallery preview");
		assert_eq!(data.image.as_deref(), Some(IMAGE));
		assert_eq!(data.image_alt.as_deref(), Some("Gallery photo 0"));
		assert_eq!(post.media.len(), 4);
		assert_eq!(post.media[0].url, IMAGE);
		assert_eq!(post.media[1].url, "mxc://relay.example/thumb1");
		assert_eq!((post.media[0].width, post.media[0].height), (Some(4), Some(3)));
		assert_eq!(post.quote.is_some(), quoted);
	}
}

#[test]
fn bluesky_gallery_quote_uses_thumbnail_and_falls_back_to_did_for_quote_url() {
	let mut embed = quoted_image();
	embed["record"]["embeds"] = json!([gallery()]);
	embed["record"]["uri"] = json!("at://did:plc:quote/app.bsky.feed.post/gallery");
	for handle in [Value::Null, json!("handle.invalid")] {
		embed["record"]["author"]["handle"] = handle;
		let data = rendered(&bsky_document(&embed), Platform::Bluesky);
		let post = data.mindroom_preview.expect("parent preview");
		let quote = post.quote.expect("public gallery quote");
		assert_eq!(
			quote.url.as_deref(),
			Some("https://bsky.app/profile/did:plc:quote/post/gallery")
		);
		assert_eq!(quote.media_thumbnail.as_deref(), Some("mxc://relay.example/thumb0"));
		assert!(post.media.is_empty());
	}
}

#[test]
fn bluesky_external_embeds_preserve_public_destinations_in_preview_text() {
	const LINK: &str = "https://example.org/article";
	let external = json!({"$type": "app.bsky.embed.external#view", "external": {"uri": LINK}});
	let with_quote = json!({"$type": "app.bsky.embed.recordWithMedia#view", "media": external, "record": quoted_image()});
	for embed in [external, with_quote] {
		let mut doc = bsky_document(&embed);
		for (text, expected) in [
			("Read this", format!("Read this\n{LINK}")),
			("", LINK.to_owned()),
			(LINK, LINK.to_owned()),
		] {
			doc["posts"][0]["record"]["text"] = json!(text);
			let data = rendered(&doc, Platform::Bluesky);
			assert_eq!(data.description.as_deref(), Some(expected.as_str()));
			assert_eq!(
				data.mindroom_preview
					.expect("external preview")
					.text,
				expected
			);
		}
	}

	let mut doc = bsky_document(
		&json!({"$type": "app.bsky.embed.external#view", "external": {"uri": LINK}}),
	);
	doc["posts"][0]["record"]["text"] = json!("🐱".repeat(4000));
	let text = rendered(&doc, Platform::Bluesky)
		.mindroom_preview
		.expect("bounded text")
		.text;
	assert_eq!(text.chars().count(), 4000);
	assert!(text.ends_with(LINK));

	doc["posts"][0]["record"]["text"] = json!("Read this");
	doc["posts"][0]["embed"]["external"]["uri"] = json!("javascript:alert(1)");
	assert_eq!(
		rendered(&doc, Platform::Bluesky)
			.description
			.as_deref(),
		Some("Read this")
	);
	doc["posts"][0]["record"]["text"] = json!("");
	doc["posts"][0]["embed"]["external"]["uri"] = json!(format!("{LINK}/{}", "a".repeat(4000)));
	assert!(
		matches!(parse_post(&doc, Platform::Bluesky), Err(PostUnavailable::Missing)),
		"an unrepresentable destination must not yield an empty structured preview"
	);

	doc["posts"][0]["record"]["text"] = json!("Read this");
	doc["posts"][0]["embed"]["external"]["uri"] = json!(LINK);
	doc["posts"][0]["labels"] = json!([{"val": "sensitive"}]);
	assert_eq!(
		rendered(&doc, Platform::Bluesky)
			.description
			.as_deref(),
		Some("Read this")
	);
}
