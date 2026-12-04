//! Structured previews of public posts plus their OpenGraph fallbacks.

mod schema;
pub use schema::{MindroomPreview, SocialAuthor, SocialMedia, SocialQuote};

#[cfg(feature = "url_preview")]
mod bluesky;
#[cfg(feature = "url_preview")]
mod fxtwitter;
#[cfg(feature = "url_preview")]
mod relay;
#[cfg(feature = "url_preview")]
#[cfg(test)]
mod tests;

#[cfg(feature = "url_preview")]
mod adapter;
