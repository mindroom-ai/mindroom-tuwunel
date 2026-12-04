use std::{borrow::Cow, time::Duration};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use tuwunel_core::{Result, debug, err, implement};
use url::Url;

use super::{bluesky, fxtwitter};
use crate::{
	client::read_response_capped,
	media::{Service, UrlPreviewData, preview::Agent},
};

pub(super) const SOCIAL_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const SOCIAL_API_MAX_SIZE: usize = 256 * 1024;

pub(super) const MAX_MEDIA: usize = 4;
pub(super) const MAX_TEXT: usize = 4000;

#[derive(Clone, Copy)]
pub(super) enum Platform {
	Bluesky,
	X,
}

impl Platform {
	pub(super) fn labels(self) -> (&'static str, &'static str) {
		match self {
			| Self::Bluesky => ("bluesky", "Bluesky"),
			| Self::X => ("x", "X"),
		}
	}
}

pub(super) enum PostLink<'a> {
	Bluesky(&'a str, &'a str),
	X(&'a str, &'a str),
}

impl<'a> PostLink<'a> {
	pub(super) fn parse(url: &'a Url, x_enabled: bool) -> Option<Self> {
		if !matches!(url.scheme(), "http" | "https") {
			return None;
		}

		// Url already folds HTTP(S) hostnames to ASCII lowercase.
		let platform = match url.host_str()? {
			| "bsky.app" | "www.bsky.app" => Platform::Bluesky,
			| "x.com" | "www.x.com" | "mobile.x.com" | "twitter.com" | "www.twitter.com"
			| "mobile.twitter.com"
				if x_enabled =>
				Platform::X,
			| _ => return None,
		};
		// Accept at most six segments; count a seventh to catch extra suffixes.
		let path: Vec<_> = url.path_segments()?.take(7).collect();
		match platform {
			| Platform::Bluesky =>
				bluesky::post_path(&path).map(|(actor, rkey)| Self::Bluesky(actor, rkey)),
			| Platform::X => fxtwitter::post_path(&path).map(|(name, id)| Self::X(name, id)),
		}
	}

	fn platform(&self) -> Platform {
		match self {
			| Self::Bluesky(..) => Platform::Bluesky,
			| Self::X(..) => Platform::X,
		}
	}
}

pub(super) fn valid_token(value: &str, max: usize, extra: &[u8]) -> bool {
	(1..=max).contains(&value.len())
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

#[implement(Service)]
pub(in crate::media) async fn social_post_preview(&self, url: &Url) -> Option<UrlPreviewData> {
	let config = &self.services.config.media.url_preview;
	let link = PostLink::parse(url, config.x_fxtwitter_enabled)?;
	self.fetch_social_post(url, link)
		.await
		.inspect_err(|e| debug!(%url, %e, "Social post preview failed; falling back to HTML"))
		.ok()
}

#[implement(Service)]
async fn fetch_social_post(&self, url: &Url, link: PostLink<'_>) -> Result<UrlPreviewData> {
	let platform = link.platform();
	let doc = match link {
		| PostLink::Bluesky(actor, rkey) => bluesky::fetch(self, actor, rkey).await?,
		| PostLink::X(name, id) =>
			self.social_json(&fxtwitter::endpoint(name, id)?, SOCIAL_API_MAX_SIZE)
				.await?,
	};
	self.render_social_document(url, platform, &doc)
		.await
}

#[implement(Service)]
pub(super) async fn render_social_document(
	&self,
	url: &Url,
	platform: Platform,
	doc: &Value,
) -> Result<UrlPreviewData> {
	match parse_post(doc, platform) {
		| Ok(post) => self.render_social_post(url, platform, post).await,
		// A successful empty preview is cacheable and must not trigger an HTML fetch.
		| Err(PostUnavailable::Suppressed) => Ok(UrlPreviewData::default()),
		| Err(PostUnavailable::Missing) =>
			Err(err!(Request(Unknown("Social API did not return a post")))),
	}
}

pub(super) fn api_request<T, F>(endpoint: &Url, allowed: bool, build: F) -> Result<T>
where
	F: FnOnce() -> Result<T>,
{
	if !allowed {
		return Err(err!(Request(Forbidden("Social API endpoint is not allowed: {endpoint}"))));
	}
	build()
}

#[implement(Service)]
pub(super) async fn social_json(&self, endpoint: &Url, limit: usize) -> Result<Value> {
	let request = api_request(endpoint, self.url_preview_allowed(endpoint), || {
		self.check_url_host(endpoint)?;
		Ok(self
			.preview_get(endpoint, Agent::SocialApi)
			.timeout(SOCIAL_TIMEOUT))
	})?;
	let response = request.send().await?;
	self.check_remote_addr(&response)?;
	if !response.status().is_success() {
		return Err(err!(Request(Unknown("Social API returned {}", response.status()))));
	}

	let body = read_response_capped(response, limit).await?;
	decode_json(&body)
}

#[derive(Debug)]
pub(super) enum PostUnavailable {
	Missing,
	Suppressed,
}

pub(super) fn parse_post(doc: &Value, platform: Platform) -> Result<Post<'_>, PostUnavailable> {
	match platform {
		| Platform::Bluesky => bluesky::parse(doc),
		| Platform::X => fxtwitter::parse(doc).ok_or(PostUnavailable::Missing),
	}
}

pub(super) fn decode_json(body: &[u8]) -> Result<Value> {
	serde_json::from_slice(body)
		.map_err(|e| err!(Request(Unknown("Invalid social API JSON: {e}"))))
}

pub(super) struct Author<'a> {
	pub(super) name: &'a str,
	pub(super) handle: &'a str,
	pub(super) avatar: Option<&'a str>,
	pub(super) verified: Option<bool>,
}

pub(super) struct Media<'a> {
	pub(super) image: Option<&'a str>,
	pub(super) video: Option<(&'a str, &'a str)>, // URL and MIME, only for directly playable files
	pub(super) width: Option<u32>,
	pub(super) height: Option<u32>,
	pub(super) alt: Option<&'a str>,
}

pub(super) struct Text<'a> {
	pub(super) author: Author<'a>,
	pub(super) text: Cow<'a, str>,
	pub(super) created_at: Option<String>,
}

pub(super) struct Quote<'a> {
	pub(super) text: Text<'a>,
	pub(super) url: Option<Url>,
	pub(super) image: Option<&'a str>,
}

pub(super) struct Post<'a> {
	pub(super) text: Text<'a>,
	pub(super) media: Vec<Media<'a>>,
	pub(super) quote: Option<Quote<'a>>,
}

pub(super) fn field<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
	node[name].as_str().filter(|s| !s.is_empty())
}

fn dimension(node: &Value, name: &str) -> Option<u32> {
	node[name]
		.as_u64()
		.and_then(|n| u32::try_from(n).ok())
		.filter(|&n| n > 0)
}

pub(super) fn http_url(raw: &str) -> Option<Url> {
	Url::parse(raw)
		.ok()
		.filter(|url| matches!(url.scheme(), "http" | "https"))
}

fn timestamp(date: DateTime<Utc>) -> String { date.to_rfc3339_opts(SecondsFormat::AutoSi, true) }

impl<'a> Text<'a> {
	pub(super) fn new(
		author: Author<'a>,
		record: &'a Value,
		date: Option<DateTime<Utc>>,
	) -> Option<Self> {
		Some(Self {
			author,
			text: Cow::Borrowed(clamp_text(record["text"].as_str()?, MAX_TEXT)),
			created_at: date.map(timestamp),
		})
	}
}

pub(super) fn handle<'a>(author: &'a Value, key: &str) -> Option<&'a str> {
	field(author, key)
		.map(|handle| handle.trim_start_matches('@'))
		.filter(|handle| !handle.is_empty())
}

pub(super) fn clamp_text(text: &str, limit: usize) -> &str {
	text.char_indices()
		.nth(limit)
		.and_then(|(end, _)| text.get(..end))
		.unwrap_or(text)
}

pub(super) fn array(value: &Value) -> impl Iterator<Item = &Value> {
	value.as_array().into_iter().flatten()
}

pub(super) fn media_item<'a>(
	image: Option<&'a str>,
	video: Option<(&'a str, &'a str)>,
	dim: &Value,
	alt: Option<&'a str>,
) -> Option<Media<'a>> {
	(image.is_some() || video.is_some()).then(|| Media {
		image,
		video,
		width: dimension(dim, "width"),
		height: dimension(dim, "height"),
		alt,
	})
}

pub(super) fn direct_video<'a>(
	raw: &'a str,
	format: Option<&'a str>,
) -> Option<(&'a str, &'a str)> {
	let url = http_url(raw)?;
	let extension = url
		.path()
		.rsplit_once('.')
		.map_or("", |(_, ext)| ext);
	if extension.eq_ignore_ascii_case("m3u8") {
		return None;
	}
	let mime = if extension.eq_ignore_ascii_case("mp4") {
		"video/mp4"
	} else {
		format.filter(|s| s.starts_with("video/"))?
	};
	Some((raw, mime))
}
