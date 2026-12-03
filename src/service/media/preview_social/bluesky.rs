use std::borrow::Cow;

use chrono::DateTime;
use serde_json::Value;
use tuwunel_core::{Result, err};
use url::Url;

use super::adapter::{
	Author, MAX_MEDIA, MAX_TEXT, Media, Post, PostUnavailable, Quote, SOCIAL_API_MAX_SIZE, Text,
	array, clamp_text, direct_video, field, handle, http_url, media_item, valid_token,
};
use crate::media::Service;

const HANDLE_API_MAX_SIZE: usize = 16 * 1024;
pub(super) const BSKY_RESOLVE: &str =
	"https://public.api.bsky.app/xrpc/com.atproto.identity.resolveHandle";
pub(super) const BSKY_POSTS: &str = "https://public.api.bsky.app/xrpc/app.bsky.feed.getPosts";
const IMAGES_VIEW: &str = "app.bsky.embed.images#view";
const GALLERY_VIEW: &str = "app.bsky.embed.gallery#view";
const GALLERY_IMAGE: &str = "app.bsky.embed.gallery#viewImage";
const EXTERNAL_VIEW: &str = "app.bsky.embed.external#view";
const VIDEO_VIEW: &str = "app.bsky.embed.video#view";
const RECORD_VIEW: &str = "app.bsky.embed.record#view";
const RECORD_WITH_MEDIA_VIEW: &str = "app.bsky.embed.recordWithMedia#view";

fn valid_actor(actor: &str) -> bool {
	if let Some(did) = actor.strip_prefix("did:") {
		return did.split_once(':').is_some_and(|(method, id)| {
			!method.is_empty()
				&& method
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
				&& !id.ends_with(':')
				&& valid_token(id, 2048, b"._:-")
		});
	}

	valid_token(actor, 253, b"._-") && !matches!(actor, "." | "..")
}

fn valid_rkey(rkey: &str) -> bool {
	valid_token(rkey, 512, b"._-") && !matches!(rkey, "." | "..")
}

fn quote_target(quote: &Value) -> Option<(&str, &str)> {
	let (actor, rkey) = field(quote, "uri")?
		.strip_prefix("at://")?
		.split_once("/app.bsky.feed.post/")?;
	(valid_actor(actor) && valid_rkey(rkey)).then_some((actor, rkey))
}

fn bsky_quote_url((actor, rkey): (&str, &str), handle: &str) -> Option<Url> {
	let profile = if handle != "handle.invalid" && valid_actor(handle) {
		handle
	} else {
		actor
	};
	http_url(&format!("https://bsky.app/profile/{profile}/post/{rkey}"))
}

fn image_items(embed: &Value) -> impl Iterator<Item = (&Value, &'static str)> {
	let (items, thumb, kind) = match embed["$type"].as_str() {
		| Some(IMAGES_VIEW) => (&embed["images"], "thumb", None),
		| Some(GALLERY_VIEW) => (&embed["items"], "thumbnail", Some(GALLERY_IMAGE)),
		| _ => (&Value::Null, "thumb", None),
	};
	array(items)
		.filter(move |item| kind.is_none_or(|kind| item["$type"] == kind))
		.map(move |item| (item, thumb))
}

fn bsky_quote_thumbnail(embed: &Value) -> Option<&str> {
	let embed = if embed["$type"] == RECORD_WITH_MEDIA_VIEW {
		&embed["media"]
	} else {
		embed
	};
	match embed["$type"].as_str()? {
		| IMAGES_VIEW | GALLERY_VIEW => image_items(embed)
			.find_map(|(image, thumb)| field(image, thumb).or_else(|| field(image, "fullsize"))),
		| VIDEO_VIEW => field(embed, "thumbnail"),
		| EXTERNAL_VIEW => field(&embed["external"], "thumb"),
		| _ => None,
	}
}

fn bsky_media(embed: &Value) -> Vec<Media<'_>> {
	match embed["$type"].as_str() {
		| Some(IMAGES_VIEW | GALLERY_VIEW) => image_items(embed)
			.filter_map(|(image, thumb)| {
				let url = field(image, "fullsize").or_else(|| field(image, thumb));
				media_item(url, None, &image["aspectRatio"], field(image, "alt"))
			})
			.take(MAX_MEDIA)
			.collect(),
		| Some(VIDEO_VIEW) => {
			// The usual playlist is HLS, not a natively playable video file.
			let direct = field(embed, "playlist").and_then(|url| direct_video(url, None));
			let image = field(embed, "thumbnail");
			media_item(image, direct, &embed["aspectRatio"], field(embed, "alt"))
				.into_iter()
				.collect()
		},
		| _ => Vec::new(),
	}
}

pub(super) fn post_path<'a>(path: &[&'a str]) -> Option<(&'a str, &'a str)> {
	let ["profile", actor, "post", rkey] = path else { return None };
	(valid_actor(actor) && valid_rkey(rkey)).then_some((actor, rkey))
}

pub(super) async fn fetch(service: &Service, actor: &str, rkey: &str) -> Result<Value> {
	let resolved;
	let did = if actor.starts_with("did:") {
		actor
	} else {
		let endpoint = Url::parse_with_params(BSKY_RESOLVE, [("handle", actor)])?;
		resolved = service
			.social_json(&endpoint, HANDLE_API_MAX_SIZE)
			.await?;
		field(&resolved, "did")
			.filter(|did| did.starts_with("did:") && valid_actor(did))
			.ok_or_else(|| err!(Request(Unknown("Invalid Bluesky DID"))))?
	};
	let endpoint = Url::parse_with_params(BSKY_POSTS, [(
		"uris",
		format!("at://{did}/app.bsky.feed.post/{rkey}"),
	)])?;
	service
		.social_json(&endpoint, SOCIAL_API_MAX_SIZE)
		.await
}

pub(super) fn parse(doc: &Value) -> Result<Post<'_>, PostUnavailable> {
	let post = &doc["posts"][0];
	let embed = &post["embed"];
	let (media, quote) = match embed["$type"].as_str() {
		| Some(RECORD_WITH_MEDIA_VIEW) => (&embed["media"], Some(&embed["record"]["record"])),
		| Some(RECORD_VIEW) => (embed, Some(&embed["record"])),
		| _ => (embed, None),
	};
	let record = &post["record"];
	let visibility = visibility(post, record, std::iter::once(embed));
	let failure = match visibility {
		| Visibility::Hidden => return Err(PostUnavailable::Suppressed),
		| Visibility::Sensitive => PostUnavailable::Suppressed,
		| Visibility::Public => PostUnavailable::Missing,
	};
	let mut text = handle(&post["author"], "handle")
		.and_then(|handle| post_text(&post["author"], record, handle, visibility))
		.ok_or(failure)?;
	let (media, quote) = if visibility == Visibility::Public {
		if media["$type"] == EXTERNAL_VIEW {
			if let Some(uri) = field(&media["external"], "uri") {
				append_external_link(&mut text.text, uri);
			}
			if text.text.trim().is_empty() {
				return Err(PostUnavailable::Missing);
			}
		}
		(bsky_media(media), quote.and_then(parse_quote))
	} else {
		(Vec::new(), None)
	};
	Ok(Post { text, media, quote })
}

fn append_external_link(text: &mut Cow<'_, str>, uri: &str) {
	let Some(url) = http_url(uri) else { return };
	let link = url.as_str();
	if text.contains(uri) || text.contains(link) {
		return;
	}
	let Some(budget) = MAX_TEXT.checked_sub(link.chars().count()) else { return };
	// Leave room for the entire destination; truncating its path can change where it leads.
	let prefix = clamp_text(text, budget.saturating_sub(1)).trim_end();
	*text = if prefix.is_empty() {
		Cow::Owned(link.to_owned())
	} else {
		Cow::Owned(format!("{prefix}\n{link}"))
	};
}

fn parse_quote(quote: &Value) -> Option<Quote<'_>> {
	if quote["$type"] != "app.bsky.embed.record#viewRecord" {
		return None;
	}
	let record = &quote["value"];
	let embeds = &quote["embeds"];
	if visibility(quote, record, array(embeds)) != Visibility::Public {
		return None;
	}
	let target = quote_target(quote);
	let author = &quote["author"];
	let handle = handle(author, "handle")
		.filter(|handle| *handle != "handle.invalid")
		.or_else(|| {
			target
				.map(|(actor, _)| actor)
				.filter(|actor| actor.starts_with("did:"))
		})?;
	let text = post_text(author, record, handle, Visibility::Public)?;
	Some(Quote {
		url: target.and_then(|at| bsky_quote_url(at, handle)),
		image: array(embeds).find_map(bsky_quote_thumbnail),
		text,
	})
}

fn post_text<'a>(
	author: &'a Value,
	record: &'a Value,
	handle: &'a str,
	visibility: Visibility,
) -> Option<Text<'a>> {
	Text::new(
		Author {
			name: field(author, "displayName").unwrap_or(handle),
			handle,
			avatar: if visibility == Visibility::Public {
				field(author, "avatar")
			} else {
				None
			},
			verified: field(&author["verification"], "verifiedStatus")
				.map(|status| status == "valid"),
		},
		record,
		DateTime::parse_from_rfc3339(field(record, "createdAt").unwrap_or_default())
			.ok()
			.map(|date| date.to_utc()),
	)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Visibility {
	Public,
	Sensitive,
	Hidden,
}

fn visibility<'a, I>(post: &'a Value, record: &'a Value, embeds: I) -> Visibility
where
	I: Iterator<Item = &'a Value>,
{
	let author_and_post = array(&post["author"]["labels"]).chain(array(&post["labels"]));
	let self_labels = array(&record["labels"]["values"]);
	let embed_labels =
		embeds.flat_map(|embed| array(&embed["labels"]).chain(array(&embed["media"]["labels"])));
	author_and_post
		.chain(self_labels)
		.chain(embed_labels)
		.filter(|label| label["neg"].as_bool() != Some(true))
		.filter_map(|label| field(label, "val"))
		.map(|label| match label {
			| "!no-unauthenticated" | "!hide" | "!takedown" | "!warn" => Visibility::Hidden,
			| "porn" | "sexual" | "sexual-figurative" | "nudity" | "graphic-media" | "gore"
			| "self-harm" | "sensitive" => Visibility::Sensitive,
			| _ => Visibility::Public,
		})
		.max()
		.unwrap_or(Visibility::Public)
}
