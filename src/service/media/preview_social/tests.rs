use serde_json::{Value, json};
use tuwunel_core::config::media::UrlPreview;

use super::{
	adapter::{Platform, PostLink, api_request, decode_json, parse_post},
	bluesky, fxtwitter,
	relay::render_post,
};
use crate::media::{UrlPreviewData, preview::url_allowed};

#[cfg(test)]
mod bluesky_cases;
#[cfg(test)]
mod x_cases;

const IMAGE: &str = "mxc://relay.example/primary";
const CDN: &str = "https://cdn.example";

fn url(raw: &str) -> url::Url { url::Url::parse(raw).expect("parse fixture URL") }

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
	assert!(
		post.checked_urls().all(|url| url.is_ok()),
		"fixture media URLs should all be HTTP(S)"
	);
	let measured = if post.primary(platform).is_some() {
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
fn social_preview_api_hosts_require_operator_permission_before_building_request() {
	let mut config = UrlPreview {
		domain_explicit_allowlist: vec!["bsky.app".into(), "x.com".into()],
		check_root_domain: true,
		..Default::default()
	};
	let endpoints = [
		url(bluesky::BSKY_RESOLVE),
		url(bluesky::BSKY_POSTS),
		fxtwitter::endpoint("alex", "1").expect("X endpoint"),
	];
	for endpoint in &endpoints {
		let fallback = api_request::<(), _>(endpoint, url_allowed(&config, endpoint), || {
			panic!("unlisted endpoint must not be fetched: {endpoint}");
		})
		.ok();
		assert!(fallback.is_none());
	}

	config
		.domain_explicit_allowlist
		.extend(["public.api.bsky.app".into(), "api.fxtwitter.com".into()]);
	config
		.domain_explicit_denylist
		.push("api.fxtwitter.com".into());
	for endpoint in &endpoints[..2] {
		api_request(endpoint, url_allowed(&config, endpoint), || Ok(()))
			.expect("allowlisted Bluesky endpoint");
	}
	let endpoint = &endpoints[2];
	let fallback = api_request::<(), _>(endpoint, url_allowed(&config, endpoint), || {
		panic!("denied endpoint must not be fetched: {endpoint}");
	})
	.ok();
	assert!(fallback.is_none());
}
