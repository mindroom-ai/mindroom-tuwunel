use chrono::DateTime;
use serde_json::Value;
use url::Url;

use super::adapter::{
	Author, MAX_MEDIA, Media, Post, Quote, Text, array, direct_video, field, handle, http_url,
	media_item, valid_token,
};

fn x_status<'a>(path: &[&'a str]) -> Option<(&'a str, &'a str)> {
	let path = match path {
		| [prefix @ .., "photo" | "video", index] if digits(index) => prefix,
		| path => path,
	};
	match path {
		| ["i", "web", "status", id] => Some(("i", id)),
		| [name, "status" | "statuses", id] => Some((name, id)),
		| _ => None,
	}
}

fn digits(value: &str) -> bool { !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) }

fn x_media(media: &Value) -> impl Iterator<Item = Media<'_>> {
	let all = &media["all"];
	let entries = if array(all).next().is_some() {
		[(all, None), (&Value::Null, None)]
	} else {
		[(&media["photos"], Some("photo")), (&media["videos"], Some("video"))]
	};
	entries
		.into_iter()
		.flat_map(|(group, kind)| array(group).map(move |item| (item, kind)))
		.filter_map(|(item, kind)| {
			let (image, video) = match item["type"].as_str().or(kind)? {
				| "photo" => (field(item, "url"), None),
				| "video" | "gif" => (
					field(item, "thumbnail_url"),
					field(item, "url").and_then(|url| direct_video(url, field(item, "format"))),
				),
				| _ => return None,
			};
			media_item(image, video, item, field(item, "altText"))
		})
}

pub(super) fn post_path<'a>(path: &[&'a str]) -> Option<(&'a str, &'a str)> {
	let (name, id) = x_status(path)?;
	(valid_token(name, 30, b"_") && id.len() <= 25 && digits(id)).then_some((name, id))
}

pub(super) fn endpoint(name: &str, id: &str) -> Result<Url, url::ParseError> {
	if name.eq_ignore_ascii_case("i") {
		Url::parse(&format!("https://api.fxtwitter.com/status/{id}"))
	} else {
		Url::parse(&format!("https://api.fxtwitter.com/{name}/status/{id}"))
	}
}

pub(super) fn parse(doc: &Value) -> Option<Post<'_>> {
	if doc["code"].as_u64() != Some(200) {
		return None;
	}
	let tweet = &doc["tweet"];
	let quote = &tweet["quote"];
	Some(Post {
		text: post_text(tweet)?,
		media: x_media(&tweet["media"]).take(MAX_MEDIA).collect(),
		quote: post_text(quote).map(|text| Quote {
			text,
			url: field(quote, "url")
				.and_then(http_url)
				.filter(|url| matches!(url.host_str(), Some("x.com" | "twitter.com"))),
			image: x_media(&quote["media"])
				.take(MAX_MEDIA)
				.find_map(|item| item.image),
		}),
	})
}

fn post_text(tweet: &Value) -> Option<Text<'_>> {
	let author = &tweet["author"];
	let handle = handle(author, "screen_name")?;
	let date = tweet["created_timestamp"]
		.as_i64()
		.and_then(|epoch| DateTime::from_timestamp(epoch, 0))
		.or_else(|| {
			let date = field(tweet, "created_at")?;
			DateTime::parse_from_rfc3339(date)
				.or_else(|_| DateTime::parse_from_str(date, "%a %b %d %T %z %Y"))
				.or_else(|_| DateTime::parse_from_rfc2822(date))
				.ok()
				.map(|date| date.to_utc())
		});
	Text::new(
		Author {
			name: field(author, "name").unwrap_or(handle),
			handle,
			avatar: field(author, "avatar_url"),
			verified: author["verification"]["verified"].as_bool(),
		},
		tweet,
		date,
	)
}
