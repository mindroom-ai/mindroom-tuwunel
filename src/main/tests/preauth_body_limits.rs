#![cfg(test)]

use std::{
	net::{SocketAddr, TcpListener},
	str,
	sync::Arc,
	time::Duration,
};

#[cfg(feature = "oidc")]
use axum::http::header::{CACHE_CONTROL, PRAGMA};
use axum::{
	Router,
	body::{Body, Bytes, to_bytes},
	extract::{ConnectInfo, Request, State},
	http::{Request as HttpRequest, StatusCode},
};
use axum_server::from_tcp;
use reqwest::Response;
use serde_json::{Value, json};
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
	net::TcpStream,
	sync::mpsc::{UnboundedSender, error::TryRecvError, unbounded_channel},
	task::JoinSet,
	time::{Instant, sleep, timeout},
};
use tuwunel_api::router::{read_anonymous_body, read_authenticated_body};
use tuwunel_core::{
	Result, err,
	ruma::{
		MilliSecondsSinceUnixEpoch, TransactionId, UserId,
		api::{
			appservice::{Registration, RegistrationInit},
			error::ErrorKind,
			federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
		},
	},
	server::{BodyBudget, BodyBudgetClass, BodyBudgetGuard, BodyBudgetLimits, BodyBudgetSource},
};
use tuwunel_service::Services;

use self::{
	client::{Client, field, poll_until, register},
	fixture::boot,
};

#[expect(dead_code)] // Only part of the client harness is used.
mod client;
#[expect(dead_code)] // Only the loopback transaction helper is used.
mod federation;
mod fixture;

const USER_TOKEN: &str = "preauth-body-limits-access-token";
const AS_TOKEN: &str = "preauth-body-limits-as-token";
const AS_SENDER: &str = "body_limit_bot";

const UPLOAD: &str = "/_matrix/media/v3/upload";
const LOGIN: &str = "/_matrix/client/v3/login";
const EMAIL_VALIDATE: &str = "/_tuwunel/3pid/email/validate";
#[cfg(feature = "oidc")]
const OIDC_TOKEN: &str = "/_tuwunel/oidc/token";
#[cfg(feature = "oidc")]
const OIDC_USERINFO: &str = "/_tuwunel/oidc/userinfo";
const MSC4388: &str = "/_matrix/client/unstable/io.element.msc4388/rendezvous";
const FEDERATION_SEND: &str = "/_matrix/federation/v1/send/txn1";
const CLIENT_PROXY: &str = "/_matrix/client/v1/rtc/livekit/body_limits";
const FEDERATION_PROXY: &str = "/_matrix/federation/v1/rtc/livekit/body_limits";

const LARGE_UPLOAD: usize = 128 * 1024;
const LARGE_ANONYMOUS_BODY: usize = 70 * 1024;
// Less than the five-second body idle timeout configured for this fixture.
const REPLY_DEADLINE: Duration = Duration::from_secs(3);

#[test]
fn preauth_request_body_limits() -> Result {
	boot(
		"preauth-body-limits",
		[
			"logging.enable=false",
			"http.receive_timeout=5",
			"federation.enable=true",
			"registration.grant_admin_to_first_user=false",
			"media.upload_min_free_space=0",
			"well_known.client=\"https://localhost\"",
			"authentication.oidc.native_auth=true",
		],
		exercise,
	)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user = register(services, "body_limit_user", USER_TOKEN).await?;

	refusals_before_reading(services, base).await?;
	proxy_bodies(services, base).await?;
	anonymous_bodies(services, base).await?;
	appservice_login(services, base).await?;
	standalone_readers(services).await?;
	source_cap(services).await?;
	slow_body(services, base, "POST", LOGIN, "application/json").await?;
	slow_body(services, base, "POST", EMAIL_VALIDATE, "application/x-www-form-urlencoded")
		.await?;
	anonymous_headroom(services, base, &user).await?;
	authenticated_headroom(services, base).await?;
	federation_headroom(services, base).await
}

/// Send only the headers, with no body or write-side EOF to unblock a reader.
async fn refusals_before_reading(services: &Services, base: &str) -> Result {
	#[cfg(feature = "synapse_admin")]
	let admin_auth = format!("Authorization: Bearer {USER_TOKEN}\r\n");

	for (method, path, auth, status, errcode) in [
		("POST", UPLOAD, "", 401, "M_MISSING_TOKEN"),
		#[cfg(feature = "synapse_admin")]
		(
			"POST",
			"/_synapse/admin/v1/send_server_notice",
			admin_auth.as_str(),
			403,
			"M_FORBIDDEN",
		),
		("PUT", FEDERATION_SEND, "", 403, "M_FORBIDDEN"),
		(
			"PUT",
			FEDERATION_SEND,
			concat!(
				r#"Authorization: X-Matrix origin="example.com",destination="elsewhere.example.com","#,
				r#"key="ed25519:a",sig="AAAA""#,
				"\r\n",
			),
			401,
			"M_UNAUTHORIZED",
		),
	] {
		let response = heads_only(base, method, path, auth).await?;
		assert_eq!(response, (status, errcode.to_owned()), "{method} {path}");
		assert_idle(services);
	}

	Ok(())
}

async fn proxy_bodies(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let url = format!("http://{}/", listener.local_addr()?);
	listener.set_nonblocking(true)?;

	let (seen, mut received) = unbounded_channel();
	let app = Router::new()
		.fallback(stand_in)
		.with_state((seen, services.server.body_budget.clone()));
	let mut tasks = JoinSet::new();
	tasks.spawn_on(from_tcp(listener)?.serve(app.into_make_service()), services.server.runtime());

	let registration: Registration = RegistrationInit {
		id: "body_limits".to_owned(),
		url: None,
		as_token: AS_TOKEN.to_owned(),
		hs_token: "preauth-body-limits-hs-token".to_owned(),
		sender_localpart: AS_SENDER.to_owned(),
		namespaces: Default::default(),
		rate_limited: None,
		protocols: None,
	}
	.into();
	services
		.appservice
		.register_appservice(Registration {
			proxy_prefix: Some("rtc/livekit".to_owned()),
			proxy_url: Some(url),
			..registration
		})
		.await?;

	assert_eq!(
		heads_only(base, "POST", CLIENT_PROXY, "").await?,
		(401, "M_MISSING_TOKEN".into())
	);
	assert_eq!(
		heads_only(base, "POST", FEDERATION_PROXY, "").await?,
		(403, "M_FORBIDDEN".into())
	);
	assert_idle(services);
	let error = received
		.try_recv()
		.expect_err("an unauthenticated request reached the appservice");
	assert_eq!(error, TryRecvError::Empty);

	let payload = Bytes::from(vec![b'x'; LARGE_UPLOAD]);
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}{CLIENT_PROXY}"))
		.bearer_auth(USER_TOKEN)
		.body(payload.clone())
		.send()
		.await?;
	assert_eq!(response.status(), StatusCode::OK);
	let (forwarded, in_flight) = received
		.try_recv()
		.map_err(|e| err!("the proxy did not forward the request: {e}"))?;
	assert_eq!(forwarded, payload);
	assert_eq!(in_flight, LARGE_UPLOAD);
	assert_idle(services);

	Ok(())
}

type StandInState = (UnboundedSender<(Bytes, usize)>, Arc<BodyBudget>);

async fn stand_in(State((seen, budget)): State<StandInState>, request: Request) -> StatusCode {
	let body = to_bytes(request.into_body(), LARGE_UPLOAD)
		.await
		.unwrap_or_default();
	seen.send((body, budget.in_flight_authenticated()))
		.ok();

	StatusCode::OK
}

async fn anonymous_bodies(services: &Services, base: &str) -> Result {
	let body = json!({"password": "x".repeat(LARGE_ANONYMOUS_BODY)}).to_string();
	let http = &services.client.clients.default;
	let response = http
		.post(format!("{base}{LOGIN}"))
		.header("Content-Type", "application/json")
		.body(body.clone())
		.send()
		.await?;
	assert_eq!(matrix_response(response).await?, (413, "M_TOO_LARGE".into()));

	let mut stream = raw_request(
		base,
		"POST",
		LOGIN,
		"Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n",
	)
	.await?;
	let chunk = format!("{:X}\r\n{body}\r\n0\r\n\r\n", body.len());
	stream.write_all(chunk.as_bytes()).await?;
	assert_eq!(raw_matrix_response(stream).await?, (413, "M_TOO_LARGE".into()));

	let response = http
		.post(format!("{base}{EMAIL_VALIDATE}"))
		.form(&[("token", "x".repeat(LARGE_ANONYMOUS_BODY))])
		.send()
		.await?;
	assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
	assert_idle(services);

	Ok(())
}

/// Appservice login authenticates the registration without setting sender_user.
async fn appservice_login(services: &Services, base: &str) -> Result {
	let response = services
		.client
		.clients
		.default
		.post(format!("{base}{LOGIN}"))
		.bearer_auth(AS_TOKEN)
		.json(&json!({
			"type": "m.login.application_service",
			"identifier": {"type": "m.id.user", "user": AS_SENDER},
			"padding": "x".repeat(LARGE_UPLOAD),
		}))
		.send()
		.await?;
	let body: Value = response.error_for_status()?.json().await?;
	assert_eq!(field(&body, "user_id")?, format!("@{AS_SENDER}:{}", services.server.name));
	assert_idle(services);

	Ok(())
}

async fn standalone_readers(services: &Services) -> Result {
	let payload = Bytes::from(vec![b'x'; LARGE_ANONYMOUS_BODY]);
	let (parts, ()) = HttpRequest::new(()).into_parts();
	let error = read_anonymous_body(services, &parts, Body::from(payload.clone()), usize::MAX)
		.await
		.unwrap_err();
	assert_eq!(error.kind(), ErrorKind::TooLarge);
	let read = read_authenticated_body(services, &parts, Body::from(payload.clone())).await?;
	assert_eq!(read, payload);
	assert_idle(services);

	Ok(())
}

async fn source_cap(services: &Services) -> Result {
	let ip = "192.0.2.1".parse().unwrap();
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let mut source = BodyBudgetGuard::new_with_source(
		budget,
		BodyBudgetClass::Anonymous,
		limits,
		Some(BodyBudgetSource::Address(ip)),
		false,
	);
	assert!(source.try_reserve(limits.anonymous.per_source.unwrap()));

	// Forwarding headers cannot change the source key when it is the TCP peer.
	let (mut parts, ()) = HttpRequest::builder()
		.extension(ConnectInfo(SocketAddr::new(ip, 1234)))
		.header("X-Forwarded-For", "192.0.2.2")
		.body(())?
		.into_parts();
	let error = read_anonymous_body(services, &parts, Body::from("data"), 8192)
		.await
		.unwrap_err();
	assert_eq!(error.status_code(), StatusCode::TOO_MANY_REQUESTS);

	let peer: SocketAddr = "192.0.2.2:1234".parse().unwrap();
	parts.extensions.insert(ConnectInfo(peer));
	let body = read_anonymous_body(services, &parts, Body::from("data"), 8192).await?;
	assert_eq!(body.as_ref(), b"data");

	drop(source);
	assert_idle(services);

	Ok(())
}

async fn slow_body(
	services: &Services,
	base: &str,
	method: &str,
	path: &str,
	content_type: &str,
) -> Result {
	let headers = format!("Content-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n");
	let stream = raw_request(base, method, path, &headers).await?;
	let (reader, mut writer) = stream.into_split();
	let started = Instant::now();
	writer.write_all(b"1\r\n{\r\n").await?;

	assert!(
		poll_until(Duration::from_millis(750), async || {
			services.server.body_budget.in_flight_anonymous() == 1
		})
		.await,
		"the first chunk for {path} was never accounted for"
	);

	// Keep the receive-idle timer from expiring while waiting for the total deadline.
	// Do not terminate the body or half-close the socket.
	let trickle = async {
		for _ in 0..12 {
			sleep(Duration::from_millis(250)).await;
			if writer.write_all(b"1\r\n \r\n").await.is_err() {
				break;
			}
		}
		std::future::pending::<()>().await;
	};

	let response = tokio::select! {
		response = raw_matrix_response(reader) => response?,
		() = trickle => unreachable!("the writer holds the connection open"),
	};
	assert_eq!(response, (408, "M_UNKNOWN".into()), "{path}");
	assert!(started.elapsed() >= Duration::from_millis(800), "{path} expired too early");
	assert_idle(services);

	Ok(())
}

async fn anonymous_headroom(services: &Services, base: &str, user: &UserId) -> Result {
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let mut filler = BodyBudgetGuard::new(budget, BodyBudgetClass::Anonymous, limits);
	assert!(filler.try_reserve(limits.anonymous.large));

	let http = &services.client.clients.default;
	let response = http
		.post(format!("{base}{LOGIN}"))
		.json(&json!({"password": "x".repeat(10 * 1024)}))
		.send()
		.await?;
	assert_eq!(matrix_response(response).await?, (429, "M_LIMIT_EXCEEDED".into()));

	let password = "small-request-headroom-test";
	services
		.users
		.set_password(user, Some(password))
		.await?;
	let login = http
		.post(format!("{base}{LOGIN}"))
		.json(&json!({
			"type": "m.login.password",
			"identifier": {"type": "m.id.user", "user": user.as_str()},
			"password": password,
		}))
		.send()
		.await?;
	let status = login.status();
	let body: Value = login.json().await?;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(field(&body, "user_id")?, user.as_str());

	#[cfg(feature = "oidc")]
	oidc_headroom(services, base, user).await?;

	let small = fill_headroom(budget, BodyBudgetClass::Anonymous, limits);
	let full = limits.anonymous.total;
	let uploaded: Value = http
		.post(format!("{base}{UPLOAD}"))
		.bearer_auth(USER_TOKEN)
		.header("Content-Type", "application/octet-stream")
		.body(vec![b'x'; LARGE_UPLOAD])
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;
	assert!(field(&uploaded, "content_uri")?.starts_with("mxc://"));
	assert_eq!(budget.in_flight_total(), full);

	drop((small, filler));
	assert_idle(services);

	Ok(())
}

#[cfg(feature = "oidc")]
async fn oidc_headroom(services: &Services, base: &str, user: &UserId) -> Result {
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let http = &services.client.clients.default;
	let oidc = services.oauth.get_server()?;
	let client = "body-budget-client";
	let grant = oidc.create_device_grant(client, "openid");
	oidc.verify_device_grant(&grant.user_code, user, None)
		.await?;
	oidc.approve_device_grant(&grant.user_code, user.to_owned(), None)
		.await?;
	let poll = || {
		http.post(format!("{base}{OIDC_TOKEN}")).form(&[
			("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
			("client_id", client),
			("device_code", grant.device_code.as_str()),
		])
	};

	let small = fill_headroom(budget, BodyBudgetClass::Anonymous, limits);
	let full = limits.anonymous.total;
	assert_eq!(budget.in_flight_anonymous(), full);
	let response = poll().send().await?;
	assert!(
		response
			.headers()
			.get(PRAGMA)
			.is_some_and(|value| value == "no-cache")
	);
	assert_oauth_error(response, StatusCode::TOO_MANY_REQUESTS, "slow_down").await?;

	let userinfo = http
		.post(format!("{base}{OIDC_USERINFO}"))
		.form(&[("access_token", USER_TOKEN)])
		.send()
		.await?;
	assert_oauth_error(userinfo, StatusCode::TOO_MANY_REQUESTS, "slow_down").await?;
	assert_eq!(budget.in_flight_anonymous(), full);

	// The refused poll did not consume the grant; it succeeds with headroom free.
	drop(small);
	let tokens = poll().send().await?;
	let status = tokens.status();
	let body: Value = tokens.json().await?;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(field(&body, "token_type")?, "Bearer");
	assert_ne!(field(&body, "access_token")?, "");
	assert_eq!(budget.in_flight_total(), limits.anonymous.large);

	let oversized = http
		.post(format!("{base}{OIDC_TOKEN}"))
		.body(vec![b'x'; LARGE_ANONYMOUS_BODY])
		.send()
		.await?;
	assert!(
		oversized
			.headers()
			.get(PRAGMA)
			.is_some_and(|value| value == "no-cache")
	);
	assert_oauth_error(oversized, StatusCode::PAYLOAD_TOO_LARGE, "invalid_request").await?;
	let oversized = http
		.post(format!("{base}{OIDC_USERINFO}"))
		.form(&[("access_token", "x".repeat(8192))])
		.send()
		.await?;
	assert_oauth_error(oversized, StatusCode::PAYLOAD_TOO_LARGE, "invalid_request").await?;

	Ok(())
}

#[cfg(feature = "oidc")]
async fn assert_oauth_error(response: Response, status: StatusCode, code: &str) -> Result {
	assert_eq!(response.status(), status);
	assert!(
		response
			.headers()
			.get(CACHE_CONTROL)
			.is_some_and(|value| value == "no-store")
	);
	let body: Value = response.json().await?;
	assert_eq!(field(&body, "error")?, code, "{body}");
	assert_ne!(field(&body, "error_description")?, "");

	Ok(())
}

// One large reservation fills the large ceiling; only a series of distinct
// small requests can consume the remaining headroom.
fn fill_headroom(
	budget: &Arc<BodyBudget>,
	class: BodyBudgetClass,
	limits: BodyBudgetLimits,
) -> Vec<BodyBudgetGuard> {
	let pool = limits.pool(class);
	let headroom = pool.total.saturating_sub(pool.large);
	(0..headroom)
		.step_by(pool.small_request_bytes.max(1))
		.map(|offset| {
			let mut guard = BodyBudgetGuard::new(budget, class, limits);
			assert!(
				guard.try_reserve(
					pool.small_request_bytes
						.min(headroom.saturating_sub(offset))
				)
			);
			guard
		})
		.collect()
}

async fn authenticated_headroom(services: &Services, base: &str) -> Result {
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let mut uploads = BodyBudgetGuard::new(budget, BodyBudgetClass::Authenticated, limits);
	assert!(uploads.try_reserve(limits.authenticated.large));

	let headers = format!(
		"Authorization: Bearer {USER_TOKEN}\r\nContent-Type: \
		 application/octet-stream\r\nContent-Length: {LARGE_UPLOAD}\r\n"
	);
	let mut stream = raw_request(base, "POST", UPLOAD, &headers).await?;
	let first_frame = Bytes::from(vec![b'x'; 16 * 1024]);
	stream.write_all(&first_frame).await?;

	// Keep the upload incomplete and the socket open. An implementation that
	// takes these bytes from the small-request headroom waits for another frame.
	let (response, ()) =
		tokio::try_join!(raw_matrix_response(stream), small_client_requests(services, base),)?;
	assert_eq!(response, (429, "M_LIMIT_EXCEEDED".into()));
	let (status, body) = federation_transaction(services, base).await?;
	let body: Value = serde_json::from_str(&body)?;
	assert_eq!(status, 200, "{body}");
	assert_eq!(budget.in_flight_authenticated(), limits.authenticated.large);
	assert_eq!(budget.in_flight_anonymous(), 0);
	assert_eq!(budget.in_flight_federation(), 0);

	drop(uploads);
	assert_idle(services);

	Ok(())
}

async fn federation_headroom(services: &Services, base: &str) -> Result {
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let mut federation = BodyBudgetGuard::new(budget, BodyBudgetClass::Federation, limits);
	assert!(federation.try_reserve(limits.federation.large));

	let (status, body) = federation_transaction(services, base).await?;
	assert_eq!(status, 200, "{body}");
	assert_eq!(budget.in_flight_total(), limits.federation.large);

	let small = fill_headroom(budget, BodyBudgetClass::Federation, limits);
	let (status, body) = federation_transaction(services, base).await?;
	let body: Value = serde_json::from_str(&body)?;
	assert_eq!((status, field(&body, "errcode")?), (429, "M_LIMIT_EXCEEDED"));
	small_client_requests(services, base).await?;
	assert_eq!(budget.in_flight_total(), limits.federation.total);

	drop((small, federation));
	assert_idle(services);

	Ok(())
}

#[test]
fn rendezvous_put_is_admitted_only_for_unrecorded_transactions() -> Result {
	boot(
		"preauth-rendezvous-put",
		[
			"logging.enable=false",
			"well_known.client=\"https://localhost\"",
			"authentication.oidc.native_auth=true",
			"http.ip_source=\"x_real_ip\"",
			"http.receive_timeout=5",
		],
		rendezvous_admission,
	)
}

async fn rendezvous_admission(services: &Services, base: &str) -> Result {
	let (id, meta) = services
		.rendezvous
		.create(Bytes::from_static(b"initial"));
	let path = format!("{MSC4388}/{id}/txn");
	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let peer = "192.0.2.1";
	let source = BodyBudgetSource::Address(peer.parse().expect("fixture source IP"));
	let mut source = BodyBudgetGuard::new_with_source(
		budget,
		BodyBudgetClass::Anonymous,
		limits,
		Some(source),
		false,
	);
	let cap = limits.anonymous.per_source.unwrap();
	assert!(source.try_reserve(cap));

	let http = &services.client.clients.default;
	let put = |ip: &str| {
		http.put(format!("{base}{path}"))
			.header("X-Real-IP", ip)
			.json(&json!({
				"sequence_token": meta.sequence_token(),
				"data": "updated",
			}))
	};
	assert_eq!(
		matrix_response(put(peer).send().await?).await?,
		(429, "M_LIMIT_EXCEEDED".into())
	);
	// A different source can make progress while the first is capped.
	let recorded: Value = put("192.0.2.2")
		.send()
		.await?
		.error_for_status()?
		.json()
		.await?;
	assert_eq!(budget.in_flight_anonymous(), cap);

	let mut filler = BodyBudgetGuard::new(budget, BodyBudgetClass::Anonymous, limits);
	assert!(filler.try_reserve(limits.anonymous.large.saturating_sub(cap)));
	let small = fill_headroom(budget, BodyBudgetClass::Anonymous, limits);
	assert_eq!(budget.in_flight_anonymous(), limits.anonymous.total);

	let over_limits = format!("[{}", r#"{"a":0},"#.repeat(4_096));
	let replay = http
		.put(format!("{base}{path}"))
		.header("X-Real-IP", peer)
		.header("Content-Type", "application/json")
		.body(over_limits.clone())
		.send()
		.await?;
	assert_eq!(replay.status(), StatusCode::OK);
	assert_eq!(replay.json::<Value>().await?, recorded);

	// Send only headers and leave the socket open: replay must not wait for any bytes.
	let headers = format!(
		"X-Real-IP: {peer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
		over_limits.len()
	);
	let replay = raw_request(base, "PUT", &path, &headers).await?;
	assert_eq!(raw_json_response(replay).await?, (200, recorded));
	assert_eq!(budget.in_flight_total(), limits.anonymous.total);

	drop((small, filler, source));
	assert_idle(services);

	let unrecorded = format!("{MSC4388}/{id}/unrecorded");
	slow_body(services, base, "PUT", &unrecorded, "application/json").await
}

#[cfg(feature = "livekit")]
#[test]
fn declared_large_livekit_webhook_cannot_use_headroom() -> Result {
	boot(
		"preauth-livekit-webhook",
		[
			"logging.enable=false",
			"livekit.url=\"ws://127.0.0.1:9\"",
			"livekit.api_key=\"body-budget-webhook\"",
			"livekit.api_secret=\"body-budget-webhook-secret\"",
		],
		livekit_admission,
	)
}

#[cfg(feature = "livekit")]
async fn livekit_admission(services: &Services, base: &str) -> Result {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use tuwunel_core::{
		jwt::{Algorithm, EncodingKey, Header, encode},
		utils::{hash::sha256::hash as sha256, time::now_secs},
	};

	const WEBHOOK: &str = "/_tuwunel/livekit/webhook";
	const NOTICE: &str = r#"{"event":"room_finished"}"#;

	let budget = &services.server.body_budget;
	let limits = budget_limits(services);
	let mut filler = BodyBudgetGuard::new(budget, BodyBudgetClass::Authenticated, limits);
	assert!(filler.try_reserve(limits.authenticated.large));

	let key = EncodingKey::from_secret(b"body-budget-webhook-secret");
	let now = now_secs();
	let authorization = encode(
		&Header::new(Algorithm::HS256),
		&json!({
			"iss": "body-budget-webhook",
			"nbf": now,
			"exp": now.saturating_add(300),
			"sha256": STANDARD.encode(sha256(NOTICE.as_bytes())),
		}),
		&key,
	)
	.expect("webhook token signs");

	let headers = format!("Content-Type: application/json\r\nContent-Length: {LARGE_UPLOAD}\r\n");
	let unsigned = raw_request(base, "POST", WEBHOOK, &headers).await?;
	assert_eq!(raw_matrix_response(unsigned).await?, (401, "M_UNAUTHORIZED".into()));

	let mut large = raw_request(
		base,
		"POST",
		WEBHOOK,
		&format!("{headers}Authorization: {authorization}\r\n"),
	)
	.await?;
	// The first frame fits the headroom by itself. Do not send the remaining bytes.
	large.write_all(NOTICE.as_bytes()).await?;
	assert_eq!(raw_matrix_response(large).await?, (429, "M_LIMIT_EXCEEDED".into()));

	let small = services
		.client
		.clients
		.default
		.post(format!("{base}{WEBHOOK}"))
		.header("Authorization", authorization)
		.body(NOTICE)
		.send()
		.await?;
	assert_eq!(small.status(), StatusCode::OK);
	assert_eq!(budget.in_flight_total(), limits.authenticated.large);

	drop(filler);
	assert_idle(services);

	Ok(())
}

async fn small_client_requests(services: &Services, base: &str) -> Result {
	let client = Client { services, base, token: USER_TOKEN };
	client
		.post("keys/query", &json!({"device_keys": {}}))
		.await?;

	// Give the anonymous login-flows request a small body to reserve.
	let response = services
		.client
		.clients
		.default
		.get(format!("{base}{LOGIN}"))
		.json(&json!({}))
		.send()
		.await?;
	let status = response.status();
	let body: Value = response.json().await?;
	assert_eq!(status, StatusCode::OK, "{body}");

	Ok(())
}

async fn federation_transaction(services: &Services, base: &str) -> Result<(u16, String)> {
	let request = TransactionRequest::new(
		TransactionId::new(),
		services.globals.server_name().to_owned(),
		MilliSecondsSinceUnixEpoch::now(),
	);

	federation::send(services, base, request).await
}

fn budget_limits(services: &Services) -> BodyBudgetLimits {
	BodyBudgetLimits::from_max_request_size(services.server.config.http.max_request_size)
}

fn assert_idle(services: &Services) {
	assert_eq!(services.server.body_budget.in_flight_total(), 0);
}

async fn heads_only(base: &str, method: &str, path: &str, auth: &str) -> Result<(u16, String)> {
	let headers = format!("Content-Length: 50000000\r\n{auth}");
	let stream = raw_request(base, method, path, &headers).await?;

	raw_matrix_response(stream).await
}

async fn raw_request(base: &str, method: &str, path: &str, headers: &str) -> Result<TcpStream> {
	let addr = base
		.strip_prefix("http://")
		.ok_or_else(|| err!("expected plain HTTP"))?;
	let head =
		format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{headers}\r\n");
	let mut stream = TcpStream::connect(addr).await?;
	stream.write_all(head.as_bytes()).await?;

	Ok(stream)
}

async fn raw_matrix_response<R>(reader: R) -> Result<(u16, String)>
where
	R: AsyncRead + Send + Unpin,
{
	let (status, body) = raw_json_response(reader).await?;

	Ok((status, field(&body, "errcode")?.to_owned()))
}

async fn raw_json_response<R>(mut reader: R) -> Result<(u16, Value)>
where
	R: AsyncRead + Send + Unpin,
{
	let mut response = Vec::new();
	timeout(REPLY_DEADLINE, reader.read_to_end(&mut response))
		.await
		.map_err(|_| err!("no complete HTTP response before the deadline"))??;

	let (head, body) = split_bytes(&response, b"\r\n\r\n")
		.ok_or_else(|| err!("no HTTP headers in {response:?}"))?;
	let head = str::from_utf8(head)?;
	let status = head
		.lines()
		.next()
		.and_then(|line| line.split_ascii_whitespace().nth(1))
		.and_then(|code| code.parse().ok())
		.ok_or_else(|| err!("no status line in {head:?}"))?;

	let chunked = head
		.lines()
		.skip(1)
		.filter_map(|line| line.split_once(':'))
		.any(|(name, value)| {
			name.eq_ignore_ascii_case("transfer-encoding")
				&& value
					.split(',')
					.any(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
		});
	let body: Value = if chunked {
		serde_json::from_slice(&decode_chunked(body)?)?
	} else {
		serde_json::from_slice(body)?
	};

	Ok((status, body))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>> {
	let mut decoded = Vec::new();
	while let Some((size, rest)) = split_bytes(body, b"\r\n") {
		let size = str::from_utf8(size)?;
		let size = size.split(';').next().unwrap_or_default();
		let size = usize::from_str_radix(size.trim(), 16)?;
		if size == 0 {
			return Ok(decoded);
		}

		let (chunk, rest) = rest
			.split_at_checked(size)
			.ok_or_else(|| err!("HTTP response ended inside a chunk"))?;
		body = rest
			.strip_prefix(b"\r\n")
			.ok_or_else(|| err!("missing HTTP chunk terminator"))?;
		decoded.extend_from_slice(chunk);
	}

	Err(err!("missing final HTTP chunk"))
}

fn split_bytes<'a>(bytes: &'a [u8], delimiter: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
	let offset = bytes
		.windows(delimiter.len())
		.position(|window| window == delimiter)?;
	let (head, tail) = bytes.split_at(offset);

	Some((head, tail.strip_prefix(delimiter)?))
}

#[tokio::test]
async fn reads_plain_and_chunked_matrix_responses() {
	const PLAIN: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 29\r\n\r\n\
		{\"errcode\":\"M_MISSING_TOKEN\"}";
	const CHUNKED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nTransfer-Encoding: CHuNkEd\r\n\r\n\
		C;ext=value\r\n{\"errcode\":\"\r\n11\r\nM_MISSING_TOKEN\"}\r\n0\r\n\r\n";

	for response in [PLAIN, CHUNKED] {
		assert_eq!(
			raw_matrix_response(response).await.unwrap(),
			(401, "M_MISSING_TOKEN".to_owned())
		);
	}
}

async fn matrix_response(response: Response) -> Result<(u16, String)> {
	let status = response.status().as_u16();
	let body: Value = response.json().await?;

	Ok((status, field(&body, "errcode")?.to_owned()))
}
