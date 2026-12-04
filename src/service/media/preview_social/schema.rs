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
