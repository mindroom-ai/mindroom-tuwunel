use std::{any::TypeId, fmt::Debug, net::IpAddr, ops::Deref};

use axum::{body::Body, extract::FromRequest};
use axum_extra::extract::cookie::CookieJar;
use bytes::{BufMut, Bytes, BytesMut};
use http::{Method, Request as HttpRequest};
use ruma::{
	CanonicalJsonObject, CanonicalJsonValue, DeviceId, OwnedDeviceId, OwnedServerName,
	OwnedUserId, ServerName, UserId,
	api::{
		IncomingRequest, IncomingRequestExt,
		client::{
			appservice::fed_proxy::unstable::Request as FedProxyRequest,
			media::{
				create_content::v3::Request as UploadRequest,
				create_content_async::v3::Request as AsyncUploadRequest,
			},
			membership::is_joined::unstable::Request as IsJoinedRequest,
		},
		error::{DeserializationError, FromHttpRequestError},
	},
};
use serde_json::{Value as JsonValue, from_slice};
use tuwunel_core::{
	Err, Error, Result, err, implement, server::BodyBudgetGuard, smallvec::SmallVec,
	utils::string::EMPTY,
};
use tuwunel_service::{Services, appservice::RegistrationInfo};

use super::{
	auth::{
		Auth, AuthDispatch, Scheme, admin::require_admin, auth, check_origin_header,
		fetch_origin_key,
	},
	body::{BodyPolicy, check_request_length, read_body_for_request},
	client_ip::rate_limit_ip,
	request::{Request, from as request_from},
};
use crate::State;

type PathArgs<'a> = SmallVec<[&'a str; 8]>;

/// Extracts a typed Ruma request and its authentication context.
///
/// Only a federation request's body, which its signature covers, is read
/// before authentication completes. Client authentication and the admin
/// check on [`ArgsAdmin`] routes happen before reading the body.
#[derive(Debug)]
pub struct Args<T, const ADMIN: bool = false> {
	/// Request struct body
	pub body: T,

	/// Cookies received from the useragent.
	pub cookie: CookieJar,

	/// Authenticated X-Matrix origin, absent for non-federation requests.
	pub origin: Option<OwnedServerName>,

	/// Authenticated local user, absent when no local user is identified.
	pub sender_user: Option<OwnedUserId>,

	/// Authenticated local device, absent for device-less authentication.
	pub sender_device: Option<OwnedDeviceId>,

	/// Authenticated appservice registration, absent for other callers.
	pub appservice_info: Option<RegistrationInfo>,

	/// Parsed canonical JSON, absent for raw or noncanonical request bodies and
	/// for federation requests.
	pub json_body: Option<CanonicalJsonValue>,

	/// Client address for password throttling, resolved independently of legacy IP hints.
	pub rate_limit_ip: Result<IpAddr, &'static str>,
}

/// Requires administrator authorization, before the body is read on client routes.
///
/// Routes opt in through this alias.
pub type ArgsAdmin<T> = Args<T, true>;

/// Marks a request the MAS extractor authenticated with the shared secret.
///
/// That extractor runs before the body extractor, which then treats the
/// request as authenticated.
#[derive(Clone, Copy, Debug)]
pub struct MasAuthenticated;

/// Returns the user authenticated for a route requiring a user identity.
///
/// Panics if the endpoint's authentication scheme did not identify a user.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool>",
	params = "<T, ADMIN>"
)]
#[inline]
pub fn sender_user(&self) -> &UserId {
	self.sender_user
		.as_deref()
		.expect("user must be authenticated for this handler")
}

/// Returns the server authenticated for a federation route.
///
/// Panics if the endpoint's authentication scheme did not identify a server.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool>",
	params = "<T, ADMIN>"
)]
#[inline]
pub fn origin(&self) -> &ServerName {
	self.origin
		.as_deref()
		.expect("server must be authenticated for this handler")
}

/// Returns the authenticated device or rejects a device-less request.
///
/// User authentication alone does not guarantee a device identity.
#[implement(
	Args,
	generics = "<T, const ADMIN: bool>",
	params = "<T, ADMIN>"
)]
#[inline]
pub fn sender_device(&self) -> Result<&DeviceId> {
	self.sender_device
		.as_deref()
		.ok_or(err!(Request(Forbidden("user must be authenticated and device identified"))))
}

impl<T, const ADMIN: bool> Deref for Args<T, ADMIN>
where
	T: Sync,
{
	type Target = T;

	fn deref(&self) -> &Self::Target { &self.body }
}

impl<T, const ADMIN: bool> FromRequest<State, Body> for Args<T, ADMIN>
where
	T: IncomingRequest + Debug + Send + Sync + 'static,
	T::Authentication: AuthDispatch,
{
	type Rejection = Error;

	#[tracing::instrument(name = "ar", level = "debug", skip_all, err(level = "debug"))]
	async fn from_request(
		request: HttpRequest<Body>,
		services: &State,
	) -> Result<Self, Self::Rejection> {
		let route = TypeId::of::<T>();
		let scheme = T::Authentication::SCHEME;
		let (mut request, raw_body) = request_from(request).await?;

		let (body, _body_guard, json_body, auth) = if scheme == Scheme::ServerSignatures {
			let (body, guard, json_body) =
				read_signed(services, &mut request, raw_body, route).await?;
			let auth = authenticate::<T::Authentication, ADMIN>(
				services,
				&mut request,
				json_body.as_ref(),
				route,
			)
			.await?;

			(body, guard, json_body, auth)
		} else {
			let auth =
				authenticate::<T::Authentication, ADMIN>(services, &mut request, None, route)
					.await?;
			let anonymous = auth.sender_user.is_none()
				&& auth.appservice_info.is_none()
				&& request
					.parts
					.extensions
					.get::<MasAuthenticated>()
					.is_none();
			let policy = if anonymous {
				BodyPolicy::anonymous(&services.server.config.http)
			} else {
				BodyPolicy::authenticated(&services.server.config.http)
			};
			let (body, guard) =
				read_body_for_request(services, &request.parts, raw_body, policy).await?;

			if anonymous {
				check_anonymous_json_tokens(&body)?;
			}

			let json_body = parse_json(&request.parts.method, &body, route, scheme)?;

			(body, guard, json_body, auth)
		};

		make_args(services, request, body, json_body, auth, route)
	}
}

/// Checks the origin and known body length before fetching the key and reading the body.
pub(super) async fn read_signed(
	services: &Services,
	request: &mut Request,
	raw_body: Body,
	route: TypeId,
) -> Result<(Bytes, Option<BodyBudgetGuard>, Option<CanonicalJsonValue>)> {
	let x_matrix = check_origin_header(services, request).await?;
	let policy = BodyPolicy::federation(&services.server.config.http);
	check_request_length(&request.parts, &raw_body, policy.max_bytes)?;
	let origin_key = fetch_origin_key(services, x_matrix).await?;
	request.parts.extensions.insert(origin_key);

	let (body, guard) = read_body_for_request(services, &request.parts, raw_body, policy).await?;
	let json_body = parse_json(&request.parts.method, &body, route, Scheme::ServerSignatures)?;

	Ok((body, guard, json_body))
}

fn record_auth_context(span: &tracing::Span, auth: &Auth) {
	_ = auth
		.sender_user
		.as_deref()
		.inspect(|sender_user| {
			span.record("user_id", sender_user.as_str());
		});

	_ = auth
		.sender_device
		.as_deref()
		.inspect(|sender_device| {
			span.record("device_id", sender_device.as_str());
		});

	_ = auth.origin.as_deref().inspect(|origin| {
		span.record("origin", origin.as_str());
	});
}

/// Most brackets, commas and colons in the body of an anonymous request.
///
/// Such requests (login, registration, token refresh, email and phone token
/// requests, rendezvous) send flat objects of a few dozen values. A parsed tree
/// can take about a hundred times the text of small values, so this bounds the
/// structure of such a body's tree to a few hundred KiB on top of the bytes of
/// its strings.
const MAX_ANONYMOUS_JSON_TOKENS: usize = 1024;

/// Bounds the structure of an unauthenticated request body before JSON parsing.
pub fn check_anonymous_json_tokens(body: &[u8]) -> Result {
	if json_tokens(body) > MAX_ANONYMOUS_JSON_TOKENS {
		return Err!(Request(TooLarge(
			"Request body has too many JSON values for an unauthenticated request."
		)));
	}

	Ok(())
}

/// Parses canonical JSON while retaining ordinary JSON for typed deserialization.
///
/// A raw-body route's bytes are never parsed and pass through unchanged. Empty
/// POST and DELETE bodies on other routes become objects for UIA.
/// A server-signed body must be canonical JSON because its signature covers only
/// the canonical form; only a zero-byte body is authenticated without content.
fn parse_json(
	method: &Method,
	body: &[u8],
	route: TypeId,
	scheme: Scheme,
) -> Result<Option<CanonicalJsonValue>> {
	if takes_raw_body(route) {
		return Ok(None);
	}

	let json_body = from_slice(body).ok();
	let signed = scheme == Scheme::ServerSignatures;
	let json_endpoint =
		signed || matches!(*method, Method::POST | Method::PUT | Method::DELETE | Method::PATCH);

	if json_body.is_some() || !json_endpoint {
		return Ok(json_body);
	}

	let empty = match signed {
		| true => body.is_empty(),
		| false => body.iter().all(u8::is_ascii_whitespace),
	};

	if !empty {
		from_slice::<JsonValue>(body)
			.map_err(|_| err!(Request(NotJson("Request body is not valid JSON."))))?;

		if signed {
			return Err!(Request(BadJson("Request body is not canonical JSON.")));
		}
	}

	let empty_object = (empty && matches!(*method, Method::POST | Method::DELETE))
		.then(|| CanonicalJsonValue::Object(CanonicalJsonObject::new()));

	Ok(empty_object)
}

/// Identifies the routes whose request body is an uploaded file, not JSON.
///
/// These are the media uploads the specification exempts from JSON request
/// bodies and the only ruma requests declaring a raw body; a new one belongs
/// here too, so its bytes are stored and served exactly as sent.
fn takes_raw_body(route: TypeId) -> bool {
	route == TypeId::of::<UploadRequest>() || route == TypeId::of::<AsyncUploadRequest>()
}

/// Counts the brackets, commas and colons outside strings without parsing.
///
/// Every value but the outermost follows one of them, so the count bounds the
/// values and members a parse would build.
fn json_tokens(body: &[u8]) -> usize {
	let (mut tokens, mut string, mut escaped) = (0_usize, false, false);
	for &byte in body {
		match byte {
			| _ if escaped => escaped = false,
			| b'\\' if string => escaped = true,
			| b'"' => string = !string,
			| b'[' | b'{' | b',' | b':' if !string => tokens = tokens.saturating_add(1),
			| _ => {},
		}
	}

	tokens
}

/// Authenticates the caller and enforces administrator-only access when required.
pub(super) async fn authenticate<A: AuthDispatch, const ADMIN: bool>(
	services: &Services,
	request: &mut Request,
	json_body: Option<&CanonicalJsonValue>,
	route: TypeId,
) -> Result<Auth> {
	let auth = auth::<A>(services, request, json_body, route).await?;

	if let Some(span) = request.parts.extensions.get::<tracing::Span>() {
		record_auth_context(span, &auth);
	}

	if ADMIN {
		let sender = auth.sender_user.as_deref().ok_or_else(|| {
			err!(Request(Forbidden("Only server administrators can use this endpoint")))
		})?;

		require_admin(services, sender).await?;
	}

	Ok(auth)
}

/// Builds typed arguments after authentication and any UIA body merge.
///
/// Re-serializing an object body canonically, merged or not, is deliberate: a
/// duplicate key keeps its last value, as in Synapse, and a federation request
/// parses from the content its X-Matrix signature was checked against.
///
/// Transfers the original HTTP parts without cloning headers or the URI.
fn make_args<T, const ADMIN: bool>(
	services: &Services,
	request: Request,
	body: Bytes,
	json_body: Option<CanonicalJsonValue>,
	auth: Auth,
	route: TypeId,
) -> Result<Args<T, ADMIN>>
where
	T: IncomingRequest,
{
	let json_body = json_body.map(|json| match json {
		| CanonicalJsonValue::Object(json) => restore_body(services, json, &auth).into(),
		| json => json,
	});

	let body = json_body
		.as_ref()
		.filter(|json| json.is_object())
		.map_or(body, serialize_body);

	let rate_limit_ip = rate_limit_ip(&request.parts).map_err(|(_, message)| message);
	let path: PathArgs<'_> = request.path.iter().map(AsRef::as_ref).collect();
	let http_request = HttpRequest::from_parts(request.parts, body.as_ref());
	let body =
		T::try_from_http_request(http_request, &path).map_err(|e| parse_error(route, &e))?;

	// Federation handlers read only the typed body, so a server's request does
	// not keep the parsed copy while it is handled.
	let json_body = json_body.filter(|_| auth.origin.is_none());

	Ok(Args {
		body,
		cookie: request.cookie,
		origin: auth.origin,
		sender_user: auth.sender_user,
		sender_device: auth.sender_device,
		appservice_info: auth.appservice_info,
		json_body,
		rate_limit_ip,
	})
}

/// Restores omitted fields from a UIA session before typed body parsing.
///
/// Current request fields take precedence over the saved initial request.
fn restore_body(
	services: &Services,
	json_body: CanonicalJsonObject,
	auth: &Auth,
) -> CanonicalJsonObject {
	let uiaa_request = json_body
		.get("auth")
		.and_then(CanonicalJsonValue::as_object)
		.and_then(|auth| auth.get("session"))
		.and_then(CanonicalJsonValue::as_str)
		.and_then(|session| {
			let user_id = auth.sender_user.clone().unwrap_or_else(|| {
				UserId::parse_with_server_name(EMPTY, services.globals.server_name())
					.expect("valid user_id")
			});

			services
				.uiaa
				.get_uiaa_request(&user_id, auth.sender_device.as_deref(), session)
		});

	uiaa_request
		.and_then(|json| match json {
			| CanonicalJsonValue::Object(json) => Some(json),
			| _ => None,
		})
		.into_iter()
		.flatten()
		.fold(json_body, |mut json, (key, value)| {
			json.entry(key).or_insert(value);

			json
		})
}

/// Serializes a canonical body directly into the HTTP byte buffer.
///
/// Canonical JSON values are always serializable, including restored UIA bodies.
pub(super) fn serialize_body(json_body: &CanonicalJsonValue) -> Bytes {
	let mut buf = BytesMut::new().writer();

	serde_json::to_writer(&mut buf, json_body).expect("value serialization can't fail");

	buf.into_inner().freeze()
}

/// Maps a request that failed to parse to its error.
///
/// Malformed input answers `M_BAD_JSON`. On the routes whose MSC names
/// parameter errors, an absent required field answers `M_MISSING_PARAM`
/// instead, and any other unparsable value, path and query parameters
/// included, answers `M_INVALID_PARAM`.
fn parse_error(route: TypeId, error: &FromHttpRequestError) -> Error {
	match error {
		| _ if !names_param_errors(route) => err!(Request(BadJson(debug_warn!("{error}")))),
		| error if is_missing_field(error) => err!(Request(MissingParam(debug_warn!("{error}")))),
		| _ => err!(Request(InvalidParam(debug_warn!("{error}")))),
	}
}

/// Identifies the routes whose MSC names the errcodes for unparsable input.
///
/// These are MSC4502's `is_joined` and MSC4512's `fed_proxy`.
fn names_param_errors(route: TypeId) -> bool {
	route == TypeId::of::<IsJoinedRequest>() || route == TypeId::of::<FedProxyRequest>()
}

/// Reports whether a body failed to parse on an absent required field.
///
/// serde_json does not expose the case structurally, so this reads the message
/// serde's `de::Error::missing_field` writes. Only bodies are checked: neither
/// route has a required query parameter, and a matched route has its path.
fn is_missing_field(error: &FromHttpRequestError) -> bool {
	matches!(
		error,
		FromHttpRequestError::Deserialization(DeserializationError::Json(error))
			if error.is_data() && error.to_string().starts_with("missing field")
	)
}

#[cfg(test)]
mod tests {
	use std::any::TypeId;

	use http::{Method, StatusCode};
	use ruma::{CanonicalJsonValue, api::error::ErrorKind};

	use super::{Scheme, parse_json};

	#[test]
	fn signed_body_must_be_canonical() {
		let scheme = Scheme::ServerSignatures;
		for method in [Method::GET, Method::PUT, Method::POST] {
			for body in [br#"{"x":0.5}"#.as_slice(), br#"{"x":9007199254740992}"#] {
				let error = parse_json(&method, body, TypeId::of::<()>(), scheme).unwrap_err();

				assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
				assert_eq!(error.kind(), ErrorKind::BadJson);
			}
		}
	}

	#[test]
	fn client_body_stays_lenient() {
		for method in [Method::PUT, Method::POST] {
			for scheme in [Scheme::AccessToken, Scheme::None] {
				assert_eq!(
					parse_json(&method, br#"{"x":0.5}"#, TypeId::of::<()>(), scheme).unwrap(),
					None
				);
			}
		}

		for scheme in [Scheme::AccessToken, Scheme::None] {
			assert_eq!(
				parse_json(&Method::POST, b" \t\r\n", TypeId::of::<()>(), scheme).unwrap(),
				Some(CanonicalJsonValue::Object(Default::default()))
			);
		}
	}

	#[test]
	fn signed_empty_body_unchanged() {
		let scheme = Scheme::ServerSignatures;

		assert_eq!(parse_json(&Method::PUT, b"", TypeId::of::<()>(), scheme).unwrap(), None);
		assert_eq!(
			parse_json(&Method::POST, b"", TypeId::of::<()>(), scheme).unwrap(),
			Some(CanonicalJsonValue::Object(Default::default()))
		);
	}

	#[test]
	fn signed_garbage_body_is_not_json() {
		let scheme = Scheme::ServerSignatures;
		for method in [Method::GET, Method::PUT, Method::POST] {
			for body in [b"{".as_slice(), b" \t\r\n"] {
				let error = parse_json(&method, body, TypeId::of::<()>(), scheme).unwrap_err();

				assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
				assert_eq!(error.kind(), ErrorKind::NotJson);
			}
		}
	}
}
