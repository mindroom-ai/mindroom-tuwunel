//! Structured previews of public posts plus their OpenGraph fallbacks.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
pub struct MindroomPreview {
	pub version: u32,
	pub kind: String,
	pub platform: String,
	pub author: SocialAuthor,
	pub text: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub created_at: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub media: Vec<SocialMedia>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub quote: Option<SocialQuote>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SocialAuthor {
	pub name: String,
	pub handle: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub avatar: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub verified: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SocialMedia {
	pub kind: String,
	pub url: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub thumbnail: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub width: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub height: Option<u32>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub alt: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mime_type: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SocialQuote {
	pub author: SocialAuthor,
	pub text: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub created_at: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub url: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub media_thumbnail: Option<String>,
}

#[cfg(feature = "url_preview")]
mod adapters {
	use std::time::Duration;

	use chrono::{DateTime, SecondsFormat, Utc};
	use serde_json::Value;
	use tuwunel_core::{Result, debug, err, implement};
	use url::Url;

	use super::{MindroomPreview, SocialAuthor, SocialMedia, SocialQuote};
	use crate::{
		client::read_response_capped,
		media::{Service, UrlPreviewData, preview::Agent},
	};

	const SOCIAL_TIMEOUT: Duration = Duration::from_secs(5);
	const SOCIAL_API_MAX_SIZE: usize = 256 * 1024;
	const HANDLE_API_MAX_SIZE: usize = 16 * 1024;
	const MAX_MEDIA: usize = 4;
	const MAX_TEXT: usize = 4000;
	const BSKY_RESOLVE: &str =
		"https://public.api.bsky.app/xrpc/com.atproto.identity.resolveHandle";
	const BSKY_POSTS: &str = "https://public.api.bsky.app/xrpc/app.bsky.feed.getPosts";
	const IMAGES_VIEW: &str = "app.bsky.embed.images#view";
	const VIDEO_VIEW: &str = "app.bsky.embed.video#view";
	const RECORD_VIEW: &str = "app.bsky.embed.record#view";
	const RECORD_WITH_MEDIA_VIEW: &str = "app.bsky.embed.recordWithMedia#view";

	#[derive(Clone, Copy)]
	enum Platform {
		Bluesky,
		X,
	}

	impl Platform {
		fn labels(self) -> (&'static str, &'static str) {
			match self {
				| Self::Bluesky => ("bluesky", "Bluesky"),
				| Self::X => ("x", "X"),
			}
		}
	}

	enum PostLink<'a> {
		Bluesky(&'a str, &'a str),
		X(&'a str, &'a str),
	}

	impl<'a> PostLink<'a> {
		fn parse(url: &'a Url, x_enabled: bool) -> Option<Self> {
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
				| Platform::Bluesky => {
					let ["profile", actor, "post", rkey] = path.as_slice() else { return None };
					(valid_actor(actor) && valid_rkey(rkey)).then_some(Self::Bluesky(actor, rkey))
				},
				| Platform::X => {
					let (name, id) = x_status(path.as_slice())?;
					(valid_token(name, 30, b"_") && id.len() <= 25 && digits(id))
						.then_some(Self::X(name, id))
				},
			}
		}

		fn platform(&self) -> Platform {
			match self {
				| Self::Bluesky(..) => Platform::Bluesky,
				| Self::X(..) => Platform::X,
			}
		}
	}

	fn valid_token(value: &str, max: usize, extra: &[u8]) -> bool {
		(1..=max).contains(&value.len())
			&& value
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
	}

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

	fn digits(value: &str) -> bool {
		!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
	}

	#[implement(Service)]
	pub(in crate::media) async fn social_post_preview(
		&self,
		url: &Url,
	) -> Option<UrlPreviewData> {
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
			| PostLink::Bluesky(actor, rkey) => {
				let resolved;
				let did = if actor.starts_with("did:") {
					actor
				} else {
					let endpoint = Url::parse_with_params(BSKY_RESOLVE, [("handle", actor)])?;
					resolved = self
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
				self.social_json(&endpoint, SOCIAL_API_MAX_SIZE)
					.await?
			},
			| PostLink::X(name, id) => {
				let path = if name.eq_ignore_ascii_case("i") {
					String::new()
				} else {
					format!("{name}/")
				};
				let endpoint =
					Url::parse(&format!("https://api.fxtwitter.com/{path}status/{id}"))?;
				self.social_json(&endpoint, SOCIAL_API_MAX_SIZE)
					.await?
			},
		};
		let post = parse_post(&doc, platform)
			.ok_or_else(|| err!(Request(Unknown("Social API did not return a post"))))?;
		self.render_social_post(url, platform, post).await
	}

	#[implement(Service)]
	async fn social_json(&self, endpoint: &Url, limit: usize) -> Result<Value> {
		self.check_url_host(endpoint)?;
		let response = self
			.preview_get(endpoint, Agent::Page)
			.timeout(SOCIAL_TIMEOUT)
			.send()
			.await?;
		self.check_remote_addr(&response)?;
		if !response.status().is_success() {
			return Err(err!(Request(Unknown("Social API returned {}", response.status()))));
		}

		let body = read_response_capped(response, limit).await?;
		decode_json(&body)
	}

	fn decode_json(body: &[u8]) -> Result<Value> {
		serde_json::from_slice(body)
			.map_err(|e| err!(Request(Unknown("Invalid social API JSON: {e}"))))
	}

	struct Author<'a> {
		name: &'a str,
		handle: &'a str,
		avatar: Option<&'a str>,
		verified: Option<bool>,
	}

	struct Media<'a> {
		image: Option<&'a str>,
		video: Option<(&'a str, &'a str)>, // URL and MIME, only for directly playable files
		width: Option<u32>,
		height: Option<u32>,
		alt: Option<&'a str>,
	}

	struct Text<'a> {
		author: Author<'a>,
		text: &'a str,
		created_at: Option<String>,
	}

	struct Quote<'a> {
		text: Text<'a>,
		url: Option<Url>,
		image: Option<&'a str>,
	}

	struct Post<'a> {
		text: Text<'a>,
		media: Vec<Media<'a>>,
		quote: Option<Quote<'a>>,
	}

	fn field<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
		node[name].as_str().filter(|s| !s.is_empty())
	}

	fn dimension(node: &Value, name: &str) -> Option<u32> {
		node[name]
			.as_u64()
			.and_then(|n| u32::try_from(n).ok())
			.filter(|&n| n > 0)
	}

	fn http_url(raw: &str) -> Option<Url> {
		Url::parse(raw)
			.ok()
			.filter(|url| matches!(url.scheme(), "http" | "https"))
	}

	fn clamp_text(text: &str) -> &str {
		text.char_indices()
			.nth(MAX_TEXT)
			.and_then(|(end, _)| text.get(..end))
			.unwrap_or(text)
	}

	fn post_text(post: &Value, platform: Platform, quoted: bool) -> Option<Text<'_>> {
		let author = &post["author"];
		let (name, handle, avatar, verified, record) = match platform {
			| Platform::Bluesky => (
				"displayName",
				"handle",
				"avatar",
				field(&author["verification"], "verifiedStatus").map(|s| s == "valid"),
				&post[if quoted { "value" } else { "record" }],
			),
			| Platform::X => (
				"name",
				"screen_name",
				"avatar_url",
				author["verification"]["verified"].as_bool(),
				post,
			),
		};
		let handle = field(author, handle)
			.map(|handle| handle.trim_start_matches('@'))
			.filter(|handle| !handle.is_empty())?;
		let text = record["text"].as_str()?;
		Some(Text {
			author: Author {
				name: field(author, name).unwrap_or(handle),
				handle,
				avatar: field(author, avatar),
				verified,
			},
			text: clamp_text(text),
			created_at: post_date(record, platform),
		})
	}

	fn post_date(record: &Value, platform: Platform) -> Option<String> {
		let rfc3339 = |key| {
			DateTime::parse_from_rfc3339(field(record, key)?)
				.ok()
				.map(|date| date.with_timezone(&Utc))
		};
		let date = match platform {
			| Platform::Bluesky => rfc3339("createdAt"),
			| Platform::X => record["created_timestamp"]
				.as_i64()
				.and_then(|epoch| DateTime::from_timestamp(epoch, 0))
				.or_else(|| rfc3339("created_at"))
				.or_else(|| {
					let date = field(record, "created_at")?;
					DateTime::parse_from_str(date, "%a %b %d %T %z %Y")
						.or_else(|_| DateTime::parse_from_rfc2822(date))
						.ok()
						.map(|date| date.with_timezone(&Utc))
				}),
		}?;
		Some(date.to_rfc3339_opts(SecondsFormat::AutoSi, true))
	}

	fn parse_post(doc: &Value, platform: Platform) -> Option<Post<'_>> {
		let (post, media, quoted) = match platform {
			| Platform::Bluesky => {
				let post = &doc["posts"][0];
				let embed = &post["embed"];
				let (media, quoted) = match embed["$type"].as_str() {
					| Some(RECORD_WITH_MEDIA_VIEW) =>
						(&embed["media"], Some(&embed["record"]["record"])),
					| Some(RECORD_VIEW) => (embed, Some(&embed["record"])),
					| _ => (embed, None),
				};
				(
					post,
					bsky_media(media),
					quoted.filter(|q| q["$type"] == "app.bsky.embed.record#viewRecord"),
				)
			},
			| Platform::X if doc["code"].as_u64() == Some(200) => {
				let post = &doc["tweet"];
				(post, x_media(&post["media"]).take(MAX_MEDIA).collect(), Some(&post["quote"]))
			},
			| Platform::X => return None,
		};
		Some(Post {
			text: post_text(post, platform, false)?,
			media,
			quote: quoted.and_then(|quote| {
				let text = post_text(quote, platform, true)?;
				let (url, image) = match platform {
					| Platform::Bluesky => (
						bsky_quote_url(quote, text.author.handle),
						array(&quote["embeds"]).find_map(bsky_quote_thumbnail),
					),
					| Platform::X => (
						field(quote, "url").and_then(http_url),
						x_media(&quote["media"])
							.take(MAX_MEDIA)
							.find_map(|item| item.image),
					),
				};
				Some(Quote { text, url, image })
			}),
		})
	}

	fn bsky_quote_url(quote: &Value, handle: &str) -> Option<Url> {
		let (actor, rkey) = field(quote, "uri")?
			.strip_prefix("at://")?
			.split_once("/app.bsky.feed.post/")?;
		if !valid_actor(actor) || !valid_actor(handle) || !valid_rkey(rkey) {
			return None;
		}
		http_url(&format!("https://bsky.app/profile/{handle}/post/{rkey}"))
	}

	fn array(value: &Value) -> impl Iterator<Item = &Value> {
		value.as_array().into_iter().flatten()
	}

	fn bsky_quote_thumbnail(embed: &Value) -> Option<&str> {
		let embed = if embed["$type"] == RECORD_WITH_MEDIA_VIEW {
			&embed["media"]
		} else {
			embed
		};
		match embed["$type"].as_str()? {
			| IMAGES_VIEW => array(&embed["images"])
				.find_map(|image| field(image, "thumb").or_else(|| field(image, "fullsize"))),
			| VIDEO_VIEW => field(embed, "thumbnail"),
			| "app.bsky.embed.external#view" => field(&embed["external"], "thumb"),
			| _ => None,
		}
	}

	fn bsky_media(embed: &Value) -> Vec<Media<'_>> {
		match embed["$type"].as_str() {
			| Some(IMAGES_VIEW) => array(&embed["images"])
				.filter_map(|image| {
					let url = field(image, "fullsize").or_else(|| field(image, "thumb"));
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

	fn media_item<'a>(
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

	fn direct_video<'a>(raw: &'a str, format: Option<&'a str>) -> Option<(&'a str, &'a str)> {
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
						field(item, "url")
							.and_then(|url| direct_video(url, field(item, "format"))),
					),
					| _ => return None,
				};
				media_item(image, video, item, field(item, "altText"))
			})
	}

	impl Post<'_> {
		fn primary(&self) -> Option<(usize, &str)> {
			self.media
				.iter()
				.enumerate()
				.find_map(|(i, item)| item.image.map(|url| (i, url)))
		}

		fn checked_urls(&self) -> impl Iterator<Item = Result<Url>> {
			// Check every retained media URL before any bytes or relay entries are staged.
			let quote = self.quote.as_ref();
			let avatars_and_quote = [
				self.text.author.avatar,
				quote.and_then(|q| q.text.author.avatar),
				quote.and_then(|q| q.image),
			];
			let media = self
				.media
				.iter()
				.flat_map(|m| [m.image, m.video.map(|(url, _)| url)]);
			avatars_and_quote
				.into_iter()
				.chain(media)
				.flatten()
				.map(|raw| {
					http_url(raw)
						.ok_or_else(|| err!(Request(Unknown("Invalid social media URL"))))
				})
		}
	}

	#[implement(Service)]
	async fn render_social_post(
		&self,
		url: &Url,
		platform: Platform,
		post: Post<'_>,
	) -> Result<UrlPreviewData> {
		for media in post.checked_urls() {
			self.check_url_host(&media?)?;
		}

		let data = if let Some((_, raw)) = post.primary() {
			let image = Url::parse(raw)?; // Already scheme- and host-checked above.
			let data = tokio::time::timeout(SOCIAL_TIMEOUT, self.preview_image(&image))
				.await
				.map_err(|_| err!(Request(Unknown("Social preview image timed out"))))??;
			if data.image.is_none() {
				return Err(err!(Request(Unknown("Social preview image unavailable"))));
			}
			data
		} else {
			UrlPreviewData::default()
		};
		Ok(render_post(url, platform, post, data, |raw| self.register_lazy_media(raw)))
	}

	fn render_post<F>(
		url: &Url,
		platform: Platform,
		post: Post<'_>,
		mut data: UrlPreviewData,
		relay: F,
	) -> UrlPreviewData
	where
		F: Fn(&str) -> String,
	{
		let primary = post.primary().map(|(i, _)| i);
		let Post { text, media, quote } = post;
		let author = |source: Author<'_>| SocialAuthor {
			name: source.name.to_owned(),
			handle: format!("@{}", source.handle),
			avatar: source.avatar.map(&relay),
			verified: source.verified,
		};
		let media: Vec<_> = media
			.into_iter()
			.enumerate()
			.filter_map(|(i, item)| {
				let image = if Some(i) == primary {
					data.image_alt = item.alt.map(ToOwned::to_owned);
					data.image.clone()
				} else {
					item.image.map(&relay)
				};
				let (kind, url, thumbnail, mime_type) = if let Some((url, mime)) = item.video {
					let url = relay(url);
					if data.video.is_none() {
						data.video = Some(url.clone());
						data.video_type = Some(mime.into());
						data.video_width = item.width;
						data.video_height = item.height;
					}
					("video", url, image, Some(mime.to_owned()))
				} else {
					("image", image?, None, None)
				};
				Some(SocialMedia {
					kind: kind.to_owned(),
					url,
					thumbnail,
					width: item.width,
					height: item.height,
					alt: item.alt.map(ToOwned::to_owned),
					mime_type,
				})
			})
			.collect();
		let author_main = author(text.author);
		let (platform, site) = platform.labels();
		let large_card = data.image.is_some() || (platform == "x" && !media.is_empty());
		UrlPreviewData {
			title: Some(format!("{} ({})", author_main.name, author_main.handle)),
			description: Some(text.text.to_owned()),
			site_name: Some(site.to_owned()),
			og_type: Some("article".to_owned()),
			og_url: Some(url.as_str().to_owned()),
			twitter_card: Some(
				if large_card { "summary_large_image" } else { "summary" }.to_owned(),
			),
			mindroom_preview: Some(MindroomPreview {
				version: 1,
				kind: "post".to_owned(),
				platform: platform.to_owned(),
				author: author_main,
				text: text.text.to_owned(),
				created_at: text.created_at,
				media,
				quote: quote.map(|quote| SocialQuote {
					author: author(quote.text.author),
					text: quote.text.text.to_owned(),
					created_at: quote.text.created_at,
					url: quote.url.map(Into::into),
					media_thumbnail: quote.image.map(&relay),
				}),
			}),
			..data
		}
	}

	#[cfg(test)]
	mod tests;
}
