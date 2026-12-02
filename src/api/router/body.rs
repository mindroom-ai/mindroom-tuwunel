//! Admission and streaming collection for request bodies.

use std::{error::Error as StdError, io, sync::Arc, time::Duration};

use axum::{
	body::Body,
	handler::Handler,
	response::{IntoResponse, Response},
};
use bytes::{Bytes, BytesMut};
use futures::{FutureExt, future::BoxFuture};
use http::{HeaderMap, Request, StatusCode, header::CONTENT_LENGTH, request::Parts};
use http_body_util::BodyExt;
use hyper::body::Body as _;
use ruma::api::error::{ErrorKind, LimitExceededErrorData};
use tokio::time::timeout;
use tower_http::timeout::TimeoutError;
use tuwunel_core::{
	Error, Result,
	config::Http,
	err,
	server::{
		BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits, BodyBudgetSource,
		RequestBodyLease, anonymous_body_limit, anonymous_body_timeout,
	},
};
use tuwunel_service::Services;

use super::{ConfiguredIpSource, State, client_ip::rate_limit_ip};

#[derive(Clone, Copy)]
pub(super) struct BodyPolicy {
	max_bytes: usize,
	class: BodyBudgetClass,
	timeout: Option<Duration>,
}

impl BodyPolicy {
	pub(super) fn authenticated(http: &Http) -> Self {
		Self {
			max_bytes: http.max_request_size,
			class: BodyBudgetClass::Authenticated,
			timeout: None,
		}
	}

	pub(super) fn anonymous(http: &Http) -> Self {
		Self {
			max_bytes: anonymous_body_limit(http.max_request_size),
			class: BodyBudgetClass::Anonymous,
			timeout: Some(anonymous_body_timeout(http.receive_timeout)),
		}
	}

	pub(super) fn federation(http: &Http) -> Self {
		Self {
			max_bytes: http.max_request_size,
			class: BodyBudgetClass::Federation,
			timeout: Some(Duration::from_secs(http.receive_timeout)),
		}
	}
}

/// A handler that applies anonymous body admission before extraction.
#[derive(Clone)]
pub struct AnonymousBody(Arc<BodyHandler>, Arc<ErrorMapper>);

type BodyHandler = dyn Fn(Request<Body>, State) -> BoxFuture<'static, Response> + Send + Sync;
type ErrorMapper = dyn Fn(Error) -> Response + Send + Sync;

/// Wraps a handler without exposing its extractor tuple to route registration.
#[must_use]
pub fn anonymous_body<H, T>(handler: H) -> AnonymousBody
where
	H: Handler<T, State>,
	T: 'static,
{
	anonymous_body_with_error(handler, IntoResponse::into_response)
}

/// Wraps a handler with anonymous body admission and a protocol-specific error mapper.
#[must_use]
pub fn anonymous_body_with_error<H, T, F>(handler: H, map_error: F) -> AnonymousBody
where
	H: Handler<T, State>,
	T: 'static,
	F: Fn(Error) -> Response + Send + Sync + 'static,
{
	let call = move |request, state| handler.clone().call(request, state).boxed();

	AnonymousBody(Arc::new(call), Arc::new(map_error))
}

impl Handler<(), State> for AnonymousBody {
	type Future = BoxFuture<'static, Response>;

	fn call(self, request: Request<Body>, state: State) -> Self::Future {
		if request.body().is_end_stream() {
			return (self.0)(request, state);
		}

		async move {
			let (parts, body) = request.into_parts();
			let policy = BodyPolicy::anonymous(&state.server.config.http);
			let (bytes, _guard) = match read_body_for_request(&state, &parts, body, policy).await
			{
				| Ok(collected) => collected,
				| Err(error) => return (self.1)(error),
			};
			let request = Request::from_parts(parts, Body::from(bytes));

			(self.0)(request, state).await
		}
		.boxed()
	}
}

/// Reads a public endpoint's body using anonymous admission and its own size cap.
///
/// The endpoint limit can be lower than, but does not override, the anonymous
/// size limit. A request lease holds the reservation through the handler;
/// without a lease the reservation ends when this function returns.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_anonymous_body(
	services: &Services,
	parts: &Parts,
	body: Body,
	max_bytes: usize,
) -> Result<Bytes> {
	let mut policy = BodyPolicy::anonymous(&services.server.config.http);
	policy.max_bytes = policy.max_bytes.min(max_bytes);
	let (bytes, _guard) = read_body_for_request(services, parts, body, policy).await?;

	Ok(bytes)
}

/// Reads a body up to the configured request size after independent authentication.
///
/// Callers must authenticate before polling this future. A request lease holds
/// the reservation through the handler when present.
#[tracing::instrument(level = "trace", skip_all, err(level = "debug"))]
pub async fn read_authenticated_body(
	services: &Services,
	parts: &Parts,
	body: Body,
) -> Result<Bytes> {
	let policy = BodyPolicy::authenticated(&services.server.config.http);
	let (bytes, _guard) = read_body_for_request(services, parts, body, policy).await?;

	Ok(bytes)
}

pub(super) async fn read_body_for_request(
	services: &Services,
	parts: &Parts,
	body: Body,
	policy: BodyPolicy,
) -> Result<(Bytes, Option<BodyBudgetGuard>)> {
	let limits =
		BodyBudgetLimits::from_max_request_size(services.server.config.http.max_request_size);
	read(&services.server.body_budget, limits, parts, body, policy).await
}

fn source_for_request(parts: &Parts) -> Option<BodyBudgetSource> {
	let source = parts
		.extensions
		.get::<ConfiguredIpSource>()
		.map(|&ConfiguredIpSource(source)| source)
		.unwrap_or_default();

	match rate_limit_ip(parts) {
		| Ok(ip) => source
			.identifies_client(ip)
			.then_some(BodyBudgetSource::Address(ip)),
		| Err(_) => source
			.is_header()
			.then_some(BodyBudgetSource::Unknown),
	}
}

fn check_content_length(headers: &HeaderMap, body: &Body, max_bytes: usize) -> Result<u64> {
	let max_bytes = u64::try_from(max_bytes).unwrap_or(u64::MAX);
	let mut length = body.size_hint().lower();
	if length > max_bytes {
		return Err(too_large());
	}

	for value in headers.get_all(CONTENT_LENGTH) {
		let value = value.to_str().unwrap_or_default().trim_ascii();
		if value.is_empty() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
			continue;
		}

		let declared = value.parse::<u64>().map_err(|_| too_large())?;
		if declared > max_bytes {
			return Err(too_large());
		}

		length = length.max(declared);
	}

	Ok(length)
}

async fn read(
	budget: &Arc<BodyBudget>,
	limits: BodyBudgetLimits,
	parts: &Parts,
	body: Body,
	policy: BodyPolicy,
) -> Result<(Bytes, Option<BodyBudgetGuard>)> {
	let declared_len = check_content_length(&parts.headers, &body, policy.max_bytes)?;
	let pool = limits.pool(policy.class);
	let small_threshold = u64::try_from(pool.small_request_bytes).unwrap_or(u64::MAX);
	let known_large = declared_len > small_threshold;
	let source = pool
		.per_source
		.and_then(|_| source_for_request(parts));
	let mut guard =
		BodyBudgetGuard::new_with_source(budget, policy.class, limits, source, known_large);
	let read = collect(body, &mut guard, policy.max_bytes);
	let bytes = match policy.timeout {
		| Some(deadline) => timeout(deadline, read)
			.await
			.map_err(|_| timed_out())??,
		| None => read.await?,
	};

	if let Some(lease) = parts.extensions.get::<RequestBodyLease>() {
		guard.transfer_to(lease);
		Ok((bytes, None))
	} else {
		Ok((bytes, Some(guard)))
	}
}

async fn collect(mut body: Body, guard: &mut BodyBudgetGuard, max_bytes: usize) -> Result<Bytes> {
	let mut total = 0_usize;
	let mut first = None;
	let mut buffer = BytesMut::new();

	while let Some(frame) = body.frame().await {
		let frame = frame.map_err(|error| frame_error(&error))?;
		let Ok(data) = frame.into_data() else { continue };
		if data.is_empty() {
			continue;
		}

		total = total
			.checked_add(data.len())
			.filter(|&next| next <= max_bytes)
			.ok_or_else(too_large)?;

		if !guard.try_reserve(data.len()) {
			return Err(Error::Request(
				ErrorKind::LimitExceeded(LimitExceededErrorData { retry_after: None }),
				"Server busy: in-flight request body limit reached.".into(),
				StatusCode::TOO_MANY_REQUESTS,
			));
		}

		if total == data.len() {
			first = Some(data);
		} else {
			if let Some(first) = first.take() {
				buffer = BytesMut::with_capacity(total);
				buffer.extend_from_slice(&first);
			}

			buffer.extend_from_slice(&data);
		}
	}

	Ok(first.unwrap_or_else(|| buffer.freeze()))
}

fn frame_error(error: &axum::Error) -> Error {
	let mut source: Option<&(dyn StdError + 'static)> = Some(error);
	while let Some(cause) = source {
		if cause.is::<TimeoutError>()
			|| cause
				.downcast_ref::<io::Error>()
				.is_some_and(|error| error.kind() == io::ErrorKind::TimedOut)
		{
			return timed_out();
		}

		source = cause.source();
	}

	err!(Request(Unknown("Failed to read request body.")))
}

fn too_large() -> Error { err!(Request(TooLarge("Request body too large."))) }

fn timed_out() -> Error {
	Error::Request(
		ErrorKind::Unknown,
		"Timed out reading request body.".into(),
		StatusCode::REQUEST_TIMEOUT,
	)
}

#[cfg(test)]
mod tests {
	use std::{convert::Infallible, io, net::SocketAddr, sync::Arc, time::Duration};

	use axum::{body::Body, extract::ConnectInfo};
	use bytes::Bytes;
	use futures::{StreamExt, stream};
	use http::{
		HeaderMap, HeaderValue, Request, StatusCode, header::CONTENT_LENGTH, request::Parts,
	};
	use http_body_util::StreamBody;
	use hyper::body::{Body as _, Frame};
	use ruma::api::error::ErrorKind;
	use tower_http::timeout::TimeoutBody;
	use tuwunel_core::{
		config::{Http, IpSource},
		server::{
			BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits, BodyBudgetSource,
			PoolLimits, RequestBodyGuard,
		},
	};

	use super::{BodyPolicy, ConfiguredIpSource, check_content_length, read, source_for_request};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits {
		anonymous: PoolLimits {
			small_request_bytes: 4,
			large: 6,
			total: 8,
			per_source: Some(4),
		},
		federation: PoolLimits {
			small_request_bytes: 4,
			large: 32,
			total: 40,
			per_source: Some(8),
		},
		authenticated: PoolLimits {
			small_request_bytes: 4,
			large: 32,
			total: 40,
			per_source: None,
		},
	};

	fn empty_parts() -> Parts { Request::new(()).into_parts().0 }

	#[test]
	fn forwarding_source_uses_the_installed_policy_and_fails_closed() {
		let mut parts = empty_parts();
		assert_eq!(source_for_request(&parts), None);

		let peer: SocketAddr = "192.0.2.5:1234".parse().unwrap();
		parts.extensions.insert(ConnectInfo(peer));
		assert_eq!(source_for_request(&parts), Some(BodyBudgetSource::Address(peer.ip())));

		parts
			.extensions
			.insert(ConfiguredIpSource(IpSource::XRealIp));
		assert_eq!(source_for_request(&parts), Some(BodyBudgetSource::Unknown));
		parts
			.headers
			.insert("x-real-ip", HeaderValue::from_static("not-an-ip"));
		assert_eq!(source_for_request(&parts), Some(BodyBudgetSource::Unknown));

		parts
			.headers
			.insert("x-real-ip", HeaderValue::from_static("127.0.0.1"));
		let forwarded = "127.0.0.1".parse().unwrap();
		assert_eq!(source_for_request(&parts), Some(BodyBudgetSource::Address(forwarded)));
	}

	fn policy(max_bytes: usize) -> BodyPolicy {
		BodyPolicy {
			max_bytes,
			class: BodyBudgetClass::Anonymous,
			timeout: None,
		}
	}

	fn framed<const N: usize>(frames: [Frame<Bytes>; N]) -> Body {
		Body::new(StreamBody::new(stream::iter(frames.map(Ok::<_, Infallible>))))
	}

	#[test]
	fn length_check_considers_all_values_and_the_size_hint() {
		let mut headers = HeaderMap::new();
		for length in ["", "garbage", "+9", "3, 4", "\t 4 \t"] {
			headers.append(CONTENT_LENGTH, HeaderValue::from_static(length));
		}

		headers.append(CONTENT_LENGTH, HeaderValue::from_static("2"));
		assert_eq!(check_content_length(&headers, &Body::empty(), 4).unwrap(), 4);
		assert_eq!(check_content_length(&HeaderMap::new(), &Body::empty(), 4).unwrap(), 0);

		for length in ["  5 ", "18446744073709551616"] {
			let mut headers = headers.clone();
			headers.append(CONTENT_LENGTH, HeaderValue::from_static(length));
			let error = check_content_length(&headers, &Body::empty(), 4).unwrap_err();
			assert_eq!(error.kind(), ErrorKind::TooLarge, "length {length:?}");
		}

		let body = Body::from("12345");
		let error = check_content_length(&HeaderMap::new(), &body, 4).unwrap_err();
		assert_eq!(error.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
		assert_eq!(check_content_length(&headers, &body, 5).unwrap(), 5);
	}

	#[tokio::test]
	async fn authenticated_collection_checks_the_declared_length_and_hands_off_its_lease() {
		let budget = Arc::new(BodyBudget::default());
		let mut filler = BodyBudgetGuard::new(&budget, BodyBudgetClass::Authenticated, LIMITS);
		assert!(filler.try_reserve(LIMITS.authenticated.large));
		let mut parts = empty_parts();
		parts
			.headers
			.insert(CONTENT_LENGTH, HeaderValue::from_static("8"));
		let request = RequestBodyGuard::new();
		parts.extensions.insert(request.lease());
		let body = || Body::new(TimeoutBody::new(Duration::from_secs(5), Body::from("ab")));
		assert_eq!(body().size_hint().lower(), 0);
		let policy = BodyPolicy::authenticated(&Http::default());

		let error = read(&budget, LIMITS, &parts, body(), policy)
			.await
			.unwrap_err();
		assert_eq!(error.status_code(), StatusCode::TOO_MANY_REQUESTS);
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated.large);

		parts
			.headers
			.insert(CONTENT_LENGTH, HeaderValue::from_static("2"));
		let (bytes, guard) = read(&budget, LIMITS, &parts, body(), policy)
			.await
			.unwrap();
		assert_eq!(bytes.as_ref(), b"ab");
		assert!(guard.is_none());
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated.large + 2);

		drop(request);
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated.large);
	}

	#[tokio::test]
	async fn single_frame_stays_zero_copy_and_ignores_empty_frames_and_trailers() {
		let budget = Arc::new(BodyBudget::default());
		let source = Bytes::from_static(b"data");
		let body = framed([
			Frame::data(Bytes::new()),
			Frame::data(source.clone()),
			Frame::trailers(HeaderMap::new()),
		]);
		let (bytes, guard) = read(&budget, LIMITS, &empty_parts(), body, policy(4))
			.await
			.unwrap();

		assert_eq!(bytes, source);
		assert_eq!(bytes.as_ptr(), source.as_ptr());
		assert_eq!(budget.in_flight_anonymous(), 4);
		assert_eq!(budget.in_flight_total(), 4);

		drop(guard);
		assert_eq!(budget.in_flight_total(), 0);
		assert_eq!(budget.in_flight_anonymous(), 0);
	}

	#[tokio::test]
	async fn multiple_frames_are_assembled_in_order() {
		let budget = Arc::new(BodyBudget::default());
		let frames = [b"ab", b"cd", b"ef"].map(|frame| Frame::data(Bytes::from_static(frame)));
		let body = framed(frames);
		let (bytes, guard) = read(&budget, LIMITS, &empty_parts(), body, policy(6))
			.await
			.unwrap();

		assert_eq!(bytes.as_ref(), b"abcdef");
		assert_eq!(budget.in_flight_total(), 6);
		drop(guard);
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[tokio::test]
	async fn streaming_limit_wins_over_budget_and_ignores_understated_length() {
		let budget = Arc::new(BodyBudget::default());
		let limits = BodyBudgetLimits {
			anonymous: PoolLimits { large: 4, total: 4, ..LIMITS.anonymous },
			..LIMITS
		};
		let mut parts = empty_parts();
		parts
			.headers
			.insert(CONTENT_LENGTH, HeaderValue::from_static("1"));
		let frames = [b"1234", b"5678"].map(|frame| Frame::data(Bytes::from_static(frame)));
		let error = read(&budget, limits, &parts, framed(frames), policy(4))
			.await
			.unwrap_err();

		assert_eq!(error.kind(), ErrorKind::TooLarge);
		assert_eq!(budget.in_flight_total(), 0);
		assert_eq!(budget.in_flight_anonymous(), 0);
	}

	#[tokio::test]
	async fn budget_shedding_releases_partial_reads_but_not_other_requests() {
		let budget = Arc::new(BodyBudget::default());
		let mut filler = BodyBudgetGuard::new(&budget, BodyBudgetClass::Anonymous, LIMITS);
		assert!(filler.try_reserve(5));
		let body =
			framed(["12", "345"].map(|frame| Frame::data(Bytes::from_static(frame.as_bytes()))));
		let error = read(&budget, LIMITS, &empty_parts(), body, policy(8))
			.await
			.unwrap_err();

		assert_eq!(error.status_code(), StatusCode::TOO_MANY_REQUESTS);
		assert!(matches!(
			error.kind(),
			ErrorKind::LimitExceeded(data) if data.retry_after.is_none()
		));
		assert_eq!(budget.in_flight_total(), 5);
		assert_eq!(budget.in_flight_anonymous(), 5);
	}

	#[tokio::test]
	async fn frame_errors_keep_their_status_through_wrappers() {
		let budget = Arc::new(BodyBudget::default());
		let idle = Body::new(TimeoutBody::new(Duration::ZERO, stalled()));
		for (body, status, kind) in [
			(idle, StatusCode::REQUEST_TIMEOUT, ErrorKind::Unknown),
			(
				failing(io::ErrorKind::TimedOut),
				StatusCode::REQUEST_TIMEOUT,
				ErrorKind::Unknown,
			),
			(failing(io::ErrorKind::BrokenPipe), StatusCode::BAD_REQUEST, ErrorKind::Unknown),
		] {
			let error = read(&budget, LIMITS, &empty_parts(), body, policy(8))
				.await
				.unwrap_err();
			assert_eq!(error.status_code(), status);
			assert_eq!(error.kind(), kind);
			assert_eq!(budget.in_flight_total(), 0);
			assert_eq!(budget.in_flight_anonymous(), 0);
		}
	}

	#[tokio::test]
	async fn federation_deadline_releases_bytes_from_a_stalled_read() {
		let budget = Arc::new(BodyBudget::default());
		let http = Http {
			max_request_size: 8,
			receive_timeout: 5,
			..Http::default()
		};
		let policy = BodyPolicy::federation(&http);
		assert_eq!(policy.timeout, Some(Duration::from_secs(5)));
		assert_eq!(policy.max_bytes, 8);
		assert!(matches!(policy.class, BodyBudgetClass::Federation));

		let http = Http { receive_timeout: 0, ..http };
		let body = Body::from_stream(
			stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"data"))])
				.chain(stream::pending()),
		);
		let error = read(&budget, LIMITS, &empty_parts(), body, BodyPolicy::federation(&http))
			.await
			.unwrap_err();

		assert_eq!(error.status_code(), StatusCode::REQUEST_TIMEOUT);
		assert_eq!(error.kind(), ErrorKind::Unknown);
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[test]
	fn anonymous_policy_sets_a_total_deadline_unlike_authenticated_policy() {
		let http = Http::default();

		assert_eq!(BodyPolicy::anonymous(&http).timeout, Some(Duration::from_secs(15)));
		assert_eq!(BodyPolicy::authenticated(&http).timeout, None);
	}

	fn stalled() -> Body { Body::from_stream(stream::pending::<Result<Bytes, io::Error>>()) }

	fn failing(kind: io::ErrorKind) -> Body {
		let frames = [
			Ok(Frame::data(Bytes::from_static(b"data"))),
			Err(axum::Error::new(io::Error::from(kind))),
		];

		Body::new(StreamBody::new(stream::iter(frames)))
	}
}
