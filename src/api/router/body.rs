//! Admission and streaming collection for request bodies.

use std::{error::Error as StdError, io, net::IpAddr, sync::Arc, time::Duration};

use axum::{body::Body, extract::State, middleware::Next, response::Response};
use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Request, StatusCode, header::CONTENT_LENGTH, request::Parts};
use http_body_util::{BodyExt, LengthLimitError};
use hyper::body::Body as _;
use ruma::api::error::{ErrorKind, LimitExceededErrorData};
use tokio::time::timeout;
use tower_http::timeout::TimeoutError;
use tuwunel_core::{
	Error, Result,
	config::Http,
	err,
	server::{
		BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits, MAX_ANONYMOUS_BODY_BYTES,
		RequestBodyLease, anonymous_body_timeout,
	},
};
use tuwunel_service::Services;

use super::client_ip::rate_limit_ip;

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
			max_bytes: MAX_ANONYMOUS_BODY_BYTES.min(http.max_request_size),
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

/// Applies anonymous body admission before a public form or JSON extractor.
pub async fn anonymous_body_middleware(
	State(services): State<crate::State>,
	request: Request<Body>,
	next: Next,
) -> Result<Response> {
	if request.body().is_end_stream() {
		return Ok(next.run(request).await);
	}

	let (parts, body) = request.into_parts();
	let policy = BodyPolicy::anonymous(&services.server.config.http);
	let (bytes, _guard) = read_body_for_request(&services, &parts, body, policy).await?;
	let request = Request::from_parts(parts, Body::from(bytes));

	Ok(next.run(request).await)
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

pub(super) async fn read_body_for_request(
	services: &Services,
	parts: &Parts,
	body: Body,
	policy: BodyPolicy,
) -> Result<(Bytes, Option<BodyBudgetGuard>)> {
	let limits = budget_limits(services);
	let source = match policy.class {
		| BodyBudgetClass::Authenticated => None,
		| BodyBudgetClass::Anonymous | BodyBudgetClass::Federation => {
			let source = services
				.server
				.config
				.http
				.ip_source
				.unwrap_or_default();
			rate_limit_ip(parts)
				.ok()
				.filter(|&ip| source.identifies_client(ip))
		},
	};
	let (bytes, guard) =
		read(&services.server.body_budget, limits, Some(&parts.headers), source, body, policy)
			.await?;

	if let Some(lease) = parts.extensions.get::<RequestBodyLease>() {
		guard.transfer_to(lease);
		Ok((bytes, None))
	} else {
		Ok((bytes, Some(guard)))
	}
}

pub(super) async fn read_body_unattached(
	services: &Services,
	body: Body,
	policy: BodyPolicy,
) -> Result<Bytes> {
	let limits = budget_limits(services);
	let (bytes, _guard) =
		read(&services.server.body_budget, limits, None, None, body, policy).await?;

	Ok(bytes)
}

fn budget_limits(services: &Services) -> BodyBudgetLimits {
	BodyBudgetLimits::from_max_request_size(services.server.config.http.max_request_size)
}

fn check_content_length(
	headers: Option<&HeaderMap>,
	body: &Body,
	max_bytes: usize,
) -> Result<Option<u64>> {
	let max_bytes = u64::try_from(max_bytes).unwrap_or(u64::MAX);
	let lower = body.size_hint().lower();
	if lower > max_bytes {
		return Err(too_large());
	}

	let mut length = (lower != 0).then_some(lower);
	if let Some(headers) = headers {
		for value in headers.get_all(CONTENT_LENGTH) {
			let value = value.to_str().unwrap_or_default().trim_ascii();
			if value.is_empty() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
				continue;
			}

			let declared = value.parse::<u64>().map_err(|_| too_large())?;
			if declared > max_bytes {
				return Err(too_large());
			}

			length = length.max(Some(declared));
		}
	}

	Ok(length)
}

async fn read(
	budget: &Arc<BodyBudget>,
	limits: BodyBudgetLimits,
	headers: Option<&HeaderMap>,
	source: Option<IpAddr>,
	body: Body,
	policy: BodyPolicy,
) -> Result<(Bytes, BodyBudgetGuard)> {
	let declared_len = check_content_length(headers, &body, policy.max_bytes)?;
	let small_threshold = u64::try_from(limits.small_request_bytes).unwrap_or(u64::MAX);
	let known_large = declared_len.is_some_and(|len| len > small_threshold);

	let mut guard = BodyBudgetGuard::new_with_source(budget, policy.class, source, known_large);
	let read = collect(body, &mut guard, limits, policy.max_bytes);
	let bytes = match policy.timeout {
		| Some(deadline) => timeout(deadline, read)
			.await
			.map_err(|_| timed_out())??,
		| None => read.await?,
	};

	Ok((bytes, guard))
}

async fn collect(
	mut body: Body,
	guard: &mut BodyBudgetGuard,
	limits: BodyBudgetLimits,
	max_bytes: usize,
) -> Result<Bytes> {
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

		if !guard.try_reserve(data.len(), limits) {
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
		if cause.is::<LengthLimitError>() {
			return too_large();
		}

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
	use std::{convert::Infallible, io, sync::Arc, time::Duration};

	use axum::body::Body;
	use bytes::Bytes;
	use futures::{StreamExt, stream};
	use http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_LENGTH};
	use http_body_util::{Limited, StreamBody};
	use hyper::body::Frame;
	use ruma::api::error::ErrorKind;
	use tower_http::timeout::TimeoutBody;
	use tuwunel_core::{
		config::Http,
		server::{
			BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits,
			MAX_ANONYMOUS_BODY_BYTES,
		},
	};

	use super::{BodyPolicy, check_content_length, read};

	const LIMITS: BodyBudgetLimits = BodyBudgetLimits {
		small_request_bytes: 4,
		anonymous: 8,
		anonymous_per_source: 4,
		federation: 32,
		federation_per_source: 8,
		authenticated_large: 32,
		authenticated: 40,
	};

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
		assert_eq!(check_content_length(Some(&headers), &Body::empty(), 4).unwrap(), Some(4));
		assert_eq!(check_content_length(None, &Body::empty(), 4).unwrap(), None);

		for length in ["  5 ", "18446744073709551616"] {
			let mut headers = headers.clone();
			headers.append(CONTENT_LENGTH, HeaderValue::from_static(length));
			let error = check_content_length(Some(&headers), &Body::empty(), 4).unwrap_err();
			assert_eq!(error.kind(), ErrorKind::TooLarge, "length {length:?}");
		}

		let body = Body::from("12345");
		let error = check_content_length(None, &body, 4).unwrap_err();
		assert_eq!(error.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
		assert_eq!(check_content_length(Some(&headers), &body, 5).unwrap(), Some(5));
	}

	#[tokio::test]
	async fn declared_large_body_is_shed_on_its_first_small_frame() {
		let budget = Arc::new(BodyBudget::default());
		let mut filler = BodyBudgetGuard::new(&budget, BodyBudgetClass::Authenticated);
		assert!(filler.try_reserve(LIMITS.authenticated_large, LIMITS));
		let mut headers = HeaderMap::new();
		headers.insert(CONTENT_LENGTH, HeaderValue::from_static("8"));
		let body = framed([Frame::data(Bytes::from_static(b"ab"))]);
		let policy = BodyPolicy::authenticated(&Http::default());

		let error = read(&budget, LIMITS, Some(&headers), None, body, policy)
			.await
			.unwrap_err();
		assert_eq!(error.status_code(), StatusCode::TOO_MANY_REQUESTS);
		assert_eq!(budget.in_flight_authenticated(), LIMITS.authenticated_large);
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
		let (bytes, guard) = read(&budget, LIMITS, None, None, body, policy(4))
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
		let (bytes, guard) = read(&budget, LIMITS, None, None, body, policy(6))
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
		let limits = BodyBudgetLimits { anonymous: 4, ..LIMITS };
		let mut headers = HeaderMap::new();
		headers.insert(CONTENT_LENGTH, HeaderValue::from_static("1"));
		let frames = [b"1234", b"5678"].map(|frame| Frame::data(Bytes::from_static(frame)));
		let error = read(&budget, limits, Some(&headers), None, framed(frames), policy(4))
			.await
			.unwrap_err();

		assert_eq!(error.kind(), ErrorKind::TooLarge);
		assert_eq!(budget.in_flight_total(), 0);
		assert_eq!(budget.in_flight_anonymous(), 0);
	}

	#[tokio::test]
	async fn budget_shedding_releases_partial_reads_but_not_other_requests() {
		let budget = Arc::new(BodyBudget::default());
		let mut filler = BodyBudgetGuard::new(&budget, BodyBudgetClass::Anonymous);
		assert!(filler.try_reserve(5, LIMITS));
		let body = framed([b"12", b"34"].map(|frame| Frame::data(Bytes::from_static(frame))));
		let error = read(&budget, LIMITS, None, None, body, policy(8))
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
		let limited = Body::new(Limited::new(Body::from("too long"), 2));
		let idle = Body::new(TimeoutBody::new(Duration::ZERO, stalled()));
		for (body, status, kind) in [
			(limited, StatusCode::PAYLOAD_TOO_LARGE, ErrorKind::TooLarge),
			(idle, StatusCode::REQUEST_TIMEOUT, ErrorKind::Unknown),
			(
				failing(io::ErrorKind::TimedOut),
				StatusCode::REQUEST_TIMEOUT,
				ErrorKind::Unknown,
			),
			(failing(io::ErrorKind::BrokenPipe), StatusCode::BAD_REQUEST, ErrorKind::Unknown),
		] {
			let error = read(&budget, LIMITS, None, None, body, policy(8))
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
		let error = read(&budget, LIMITS, None, None, body, BodyPolicy::federation(&http))
			.await
			.unwrap_err();

		assert_eq!(error.status_code(), StatusCode::REQUEST_TIMEOUT);
		assert_eq!(error.kind(), ErrorKind::Unknown);
		assert_eq!(budget.in_flight_total(), 0);
	}

	#[tokio::test]
	async fn standalone_policies_distinguish_anonymous_and_authenticated_bodies() {
		let budget = Arc::new(BodyBudget::default());
		let http = Http::default();
		let limits = BodyBudgetLimits::from_max_request_size(http.max_request_size);
		let payload = Bytes::from(vec![b'x'; MAX_ANONYMOUS_BODY_BYTES + 1]);

		let policy = BodyPolicy::anonymous(&http);
		assert_eq!(policy.timeout, Some(Duration::from_secs(15)));
		let error = read(&budget, limits, None, None, Body::from(payload.clone()), policy)
			.await
			.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::TooLarge);
		assert_eq!(budget.in_flight_total(), 0);
		let (bytes, guard) = read(&budget, limits, None, None, Body::from("data"), policy)
			.await
			.unwrap();
		assert_eq!(budget.in_flight_anonymous(), bytes.len());
		drop(guard);

		let policy = BodyPolicy::authenticated(&http);
		assert_eq!(policy.timeout, None);
		let body = Body::from(payload.clone());
		let (bytes, guard) = read(&budget, limits, None, None, body, policy)
			.await
			.unwrap();
		assert_eq!(bytes, payload);
		assert_eq!(budget.in_flight_authenticated(), payload.len());
		assert_eq!(budget.in_flight_anonymous(), 0);
		drop(guard);
		assert_eq!(budget.in_flight_total(), 0);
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
