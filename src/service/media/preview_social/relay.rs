use tuwunel_core::{Result, err, implement};
use url::Url;

use super::{
	MindroomPreview, SocialAuthor, SocialMedia, SocialQuote,
	adapter::{Author, Platform, Post, SOCIAL_TIMEOUT, http_url},
};
use crate::media::{Service, UrlPreviewData};

#[derive(Clone, Copy)]
pub(super) enum Primary<'a> {
	Media(usize, &'a str),
	Avatar(&'a str),
}

impl<'a> Post<'a> {
	pub(super) fn primary(&self, platform: Platform) -> Option<Primary<'a>> {
		if matches!(platform, Platform::Bluesky) && self.media.is_empty() {
			return self.text.author.avatar.map(Primary::Avatar);
		}
		self.media
			.iter()
			.enumerate()
			.find_map(|(i, item)| item.image.map(|url| Primary::Media(i, url)))
	}

	pub(super) fn checked_urls(&self) -> impl Iterator<Item = Result<Url>> {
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
				http_url(raw).ok_or_else(|| err!(Request(Unknown("Invalid social media URL"))))
			})
	}
}

#[implement(Service)]
pub(super) async fn render_social_post(
	&self,
	url: &Url,
	platform: Platform,
	post: Post<'_>,
) -> Result<UrlPreviewData> {
	for media in post.checked_urls() {
		self.check_url_host(&media?)?;
	}

	let primary = post.primary(platform);
	let data = match primary {
		| Some(Primary::Media(_, raw)) => {
			let data = self.measure_social_image(raw).await?;
			if data.image.is_none() {
				return Err(err!(Request(Unknown("Social preview image unavailable"))));
			}
			data
		},
		// The avatar is a compatibility fallback, not attachment media. Keep the
		// structured post if the avatar can't be measured (e.g. HTTP 404).
		| Some(Primary::Avatar(raw)) => self
			.measure_social_image(raw)
			.await
			.unwrap_or_default(),
		| None => UrlPreviewData::default(),
	};
	Ok(render_post(url, platform, post, primary, data, |raw| {
		self.register_lazy_media(raw)
	}))
}

#[implement(Service)]
async fn measure_social_image(&self, raw: &str) -> Result<UrlPreviewData> {
	let image = Url::parse(raw)?; // Already scheme- and host-checked above.
	tokio::time::timeout(SOCIAL_TIMEOUT, self.preview_image(&image))
		.await
		.map_err(|_| err!(Request(Unknown("Social preview image timed out"))))?
}

pub(super) fn render_post<F>(
	url: &Url,
	platform: Platform,
	post: Post<'_>,
	primary: Option<Primary<'_>>,
	mut data: UrlPreviewData,
	relay: F,
) -> UrlPreviewData
where
	F: Fn(&str) -> String,
{
	let avatar = matches!(primary, Some(Primary::Avatar(_)))
		.then(|| data.image.clone())
		.flatten();
	let primary = match primary {
		| Some(Primary::Media(i, _)) => Some(i),
		| _ => None,
	};
	let Post { text, media, quote } = post;
	let author = |source: Author<'_>, measured: Option<String>| SocialAuthor {
		name: source.name.to_owned(),
		handle: format!("@{}", source.handle),
		avatar: measured.or_else(|| source.avatar.map(&relay)),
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
	let author_main = author(text.author, avatar);
	let (platform, site) = platform.labels();
	let large_card =
		(primary.is_some() && data.image.is_some()) || (platform == "x" && !media.is_empty());
	UrlPreviewData {
		title: Some(format!("{} ({})", author_main.name, author_main.handle)),
		description: Some(text.text.as_ref().to_owned()),
		site_name: Some(site.to_owned()),
		og_type: Some("article".to_owned()),
		og_url: Some(url.as_str().to_owned()),
		twitter_card: Some(if large_card { "summary_large_image" } else { "summary" }.to_owned()),
		mindroom_preview: Some(MindroomPreview {
			version: 1,
			kind: "post".to_owned(),
			platform: platform.to_owned(),
			author: author_main,
			text: text.text.into_owned(),
			created_at: text.created_at,
			media,
			quote: quote.map(|quote| SocialQuote {
				author: author(quote.text.author, None),
				text: quote.text.text.into_owned(),
				created_at: quote.text.created_at,
				url: quote.url.map(Into::into),
				media_thumbnail: quote.image.map(&relay),
			}),
		}),
		..data
	}
}
