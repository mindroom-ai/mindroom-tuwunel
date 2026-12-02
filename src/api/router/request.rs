use std::str;

use axum::{RequestPartsExt, body::Body, extract::Path};
use axum_extra::extract::cookie::CookieJar;
use bytes::Bytes;
use http::request::Parts;
use serde::Deserialize;
use tuwunel_core::{Result, err, smallstr::SmallString, smallvec::SmallVec};
use tuwunel_service::Services;

use super::body::{BodyPolicy, read_body_unattached};

#[derive(Debug, Deserialize)]
pub(super) struct QueryParams {
	pub(super) user_id: Option<UserId>,

	pub(super) device_id: Option<DeviceId>,

	#[serde(rename = "org.matrix.msc3202.device_id")]
	pub(super) msc3202_device_id: Option<DeviceId>,
}

impl QueryParams {
	pub(super) fn device_id(&self) -> Option<&str> {
		self.device_id
			.as_deref()
			.or(self.msc3202_device_id.as_deref())
	}
}

pub(super) type UserId = SmallString<[u8; 48]>;
pub(super) type DeviceId = SmallString<[u8; 24]>;

#[derive(Debug)]
pub(super) struct Request {
	pub(super) cookie: CookieJar,
	pub(super) path: Path<PathParams>,
	pub(super) query: QueryParams,
	pub(super) parts: Parts,
}

pub(super) type PathParams = SmallVec<[PathParam; 8]>;
pub(super) type PathParam = SmallString<[u8; 32]>;

#[tracing::instrument(
	name = "parse",
	level = "trace",
	skip_all,
	err(level = "debug")
)]
pub(super) async fn from(request: http::Request<Body>) -> Result<(Request, Body)> {
	let (mut parts, body) = request.into_parts();
	let path: Path<PathParams> = parts.extract().await?;

	Ok((from_parts(parts, path)?, body))
}

/// Builds a request head from its parts and the path parameters its route matched.
///
/// A request no route matched passes no parameters.
pub(super) fn from_parts(parts: Parts, path: Path<PathParams>) -> Result<Request> {
	let cookie = CookieJar::from_headers(&parts.headers);

	let query = parts.uri.query().unwrap_or_default();
	let query = serde_html_form::from_str(query)
		.map_err(|e| err!(Request(Unknown("Failed to read query parameters: {e}"))))?;

	Ok(Request { cookie, path, query, parts })
}

/// Reads a body using the anonymous size limit and total read deadline.
///
/// This standalone helper reserves bytes only while collecting.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_body(services: &Services, body: Body) -> Result<Bytes> {
	let policy = BodyPolicy::anonymous(&services.server.config.http);
	read_body_unattached(services, body, policy).await
}

/// Reads a body up to the configured request size after independent authentication.
///
/// Callers must authenticate before polling this future. This standalone helper
/// reserves bytes only while collecting.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_authenticated_body(services: &Services, body: Body) -> Result<Bytes> {
	let policy = BodyPolicy::authenticated(&services.server.config.http);
	read_body_unattached(services, body, policy).await
}
