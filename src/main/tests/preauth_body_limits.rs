#![cfg(test)]

use std::{
	net::{SocketAddr, TcpListener},
	time::Duration,
};

use axum::{Router, body::Bytes};
use axum_server::from_tcp;
#[cfg(feature = "oidc")]
use reqwest::header::{CACHE_CONTROL, PRAGMA};
use reqwest::{
	Response, StatusCode,
	header::{CONTENT_TYPE, TRANSFER_ENCODING},
};
use serde_json::{Value, json};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpStream,
	sync::mpsc::{error::TryRecvError, unbounded_channel},
	task::JoinSet,
	time::{Instant, timeout},
};
use tuwunel_core::{
	Result, err,
	ruma::{
		MilliSecondsSinceUnixEpoch, TransactionId, UserId,
		api::{
			appservice::{Registration, RegistrationInit},
			federation::transactions::send_transaction_message::v1::Request as TransactionRequest,
		},
	},
	server::{
		BodyBudgetClass::{self, Anonymous, Authenticated, Federation},
		BodyBudgetGuard, BodyBudgetLimits,
	},
};
use tuwunel_service::Services;

use self::{
	client::{Client, accepted, field, poll_until, register},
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
const FEDERATION_SEND: &str = "/_matrix/federation/v1/send/txn1";
const CLIENT_PROXY: &str = "/_matrix/client/v1/rtc/livekit/body_limits";
const FEDERATION_PROXY: &str = "/_matrix/federation/v1/rtc/livekit/body_limits";
const LARGE_UPLOAD: usize = 128 * 1024;
const LARGE_ANONYMOUS_BODY: usize = 70 * 1024;
// Less than the five-second body idle timeout configured for these fixtures.
const REPLY_DEADLINE: Duration = Duration::from_secs(3);

type Reply = (u16, Value);

#[test]
fn preauth_request_body_limits() -> Result {
	boot(
		"preauth-body-limits",
		[
			"logging.enable=false",
			"http.receive_timeout=5",
			"federation.enable=true",
			"trusted_servers=[]",
			"registration.grant_admin_to_first_user=false",
			"media.upload_min_free_space=0",
			#[cfg(feature = "oidc")]
			"well_known.client=\"https://localhost\"",
			#[cfg(feature = "oidc")]
			"authentication.oidc.native_auth=true",
		],
		exercise,
	)
}

async fn exercise(services: &Services, base: &str) -> Result {
	let user = register(services, "body_limit_user", USER_TOKEN).await?;
	appservice_flows(services, base).await?;
	anonymous_bodies(services, base).await?;
	anonymous_headroom(services, base, &user).await?;
	authenticated_headroom(services, base).await?;
	federation_headroom(services, base).await?;
	rendezvous_admission(services, base).await
}

async fn appservice_flows(services: &Services, base: &str) -> Result {
	let listener = TcpListener::bind(("127.0.0.1", 0))?;
	let url = format!("http://{}/", listener.local_addr()?);
	listener.set_nonblocking(true)?;
	let (seen, mut received) = unbounded_channel();
	let budget = services.server.body_budget.clone();
	let app = Router::new().fallback(async move |body: Bytes| {
		seen.send((body, budget.in_flight_authenticated()))
			.unwrap();
		StatusCode::OK
	});
	let mut tasks = JoinSet::new();
	tasks.spawn_on(from_tcp(listener)?.serve(app.into_make_service()), services.server.runtime());

	let mut registration: Registration = RegistrationInit {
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
	registration.proxy_prefix = Some("rtc/livekit".to_owned());
	registration.proxy_url = Some(url);
	services
		.appservice
		.register_appservice(registration)
		.await?;

	refusals_before_reading(services, base).await?;
	assert_eq!(received.try_recv(), Err(TryRecvError::Empty));

	let http = &services.client.clients.default;
	let payload = Bytes::from(vec![b'x'; LARGE_UPLOAD]);
	let proxy = http
		.post(format!("{base}{CLIENT_PROXY}"))
		.bearer_auth(USER_TOKEN);
	assert_eq!(proxy.body(payload.clone()).send().await?.status(), StatusCode::OK);
	assert_eq!(received.try_recv().unwrap(), (payload, LARGE_UPLOAD));
	assert_idle(services);

	// Appservice login authenticates the registration without setting sender_user.
	let login = http
		.post(format!("{base}{LOGIN}"))
		.bearer_auth(AS_TOKEN)
		.json(&json!({
			"type": "m.login.application_service",
			"identifier": {"type": "m.id.user", "user": AS_SENDER},
			"padding": "x".repeat(LARGE_UPLOAD),
		}));
	let body = accepted(login.send().await?).await?;
	assert_eq!(field(&body, "user_id")?, format!("@{AS_SENDER}:{}", services.server.name));
	assert_idle(services);
	Ok(())
}

async fn refusals_before_reading(services: &Services, base: &str) -> Result {
	let config = &services.server.config.http;
	let oversized = config.max_request_size.saturating_add(1);
	let unknown_token = "Authorization: Bearer invalid-token\r\n";
	#[cfg(feature = "synapse_admin")]
	let admin = format!("Authorization: Bearer {USER_TOKEN}\r\n");
	#[cfg(feature = "synapse_admin")]
	let notice = "/_synapse/admin/v1/send_server_notice";
	let invalid_header = "Authorization: X-Matrix invalid\r\n";
	let wrong_destination = concat!(
		r#"Authorization: X-Matrix origin="example.com",destination="elsewhere.example.com","#,
		r#"key="ed25519:a",sig="AAAA""#,
		"\r\n",
	);
	// Valid header, but the loopback origin cannot supply a signing key.
	let oversized_federation =
		"Authorization: X-Matrix origin=\"127.0.0.1:1\",key=\"ed25519:a\",sig=\"AAAA\"\r\n";

	for (method, path, auth, status, code) in [
		("POST", UPLOAD, unknown_token, 401, "M_UNKNOWN_TOKEN"),
		#[cfg(feature = "synapse_admin")]
		("POST", notice, admin.as_str(), 403, "M_FORBIDDEN"),
		("PUT", FEDERATION_SEND, invalid_header, 403, "M_FORBIDDEN"),
		("PUT", FEDERATION_SEND, wrong_destination, 401, "M_UNAUTHORIZED"),
		("PUT", FEDERATION_SEND, oversized_federation, 413, "M_TOO_LARGE"),
		("POST", CLIENT_PROXY, "", 401, "M_MISSING_TOKEN"),
		("POST", FEDERATION_PROXY, "", 403, "M_FORBIDDEN"),
	] {
		let headers = format!("Content-Length: {oversized}\r\n{auth}");
		let stream = open_partial(base, method, path, &headers).await?;
		assert_matrix(&partial_reply(stream).await?, status, code);
		assert_idle(services);
	}
	Ok(())
}

async fn anonymous_bodies(services: &Services, base: &str) -> Result {
	let http = &services.client.clients.default;
	let body = json!({"password": "x".repeat(LARGE_ANONYMOUS_BODY)});
	let login = || http.post(format!("{base}{LOGIN}")).json(&body);
	// Chunked framing hides the length, exercising the limit during collection.
	for request in [login(), login().header(TRANSFER_ENCODING, "chunked")] {
		assert_matrix(&reply(request.send().await?).await?, 413, "M_TOO_LARGE");
	}
	assert_idle(services);
	slow_body(services, base, "POST", LOGIN).await
}

async fn slow_body(services: &Services, base: &str, method: &str, path: &str) -> Result {
	let headers = "Content-Type: application/json\r\nContent-Length: 16\r\n";
	let mut stream = open_partial(base, method, path, headers).await?;
	let started = Instant::now();
	stream.write_all(b"{").await?;
	assert!(
		poll_until(Duration::from_millis(750), async || {
			services.server.body_budget.in_flight_anonymous() == 1
		})
		.await,
		"the first byte for {path} was never accounted for"
	);

	// Keep the socket open. The reply deadline is shorter than the receive-idle timer.
	assert_matrix(&partial_reply(stream).await?, 408, "M_UNKNOWN");
	assert!(started.elapsed() >= Duration::from_millis(800), "{path} expired too early");
	assert_idle(services);
	Ok(())
}

async fn anonymous_headroom(services: &Services, base: &str, user: &UserId) -> Result {
	let large = fill_large(services, Anonymous);
	let http = &services.client.clients.default;
	let url = format!("{base}{LOGIN}");
	let big_login = http
		.post(&url)
		.json(&json!({"password": "x".repeat(10 * 1024)}));
	assert_matrix(&reply(big_login.send().await?).await?, 429, "M_LIMIT_EXCEEDED");

	let password = "small-request-headroom-test";
	services
		.users
		.set_password(user, Some(password))
		.await?;
	let credentials = json!({
		"type": "m.login.password",
		"identifier": {"type": "m.id.user", "user": user.as_str()},
		"password": password,
	});
	let login = || http.post(&url).json(&credentials);
	let body = accepted(login().send().await?).await?;
	assert_eq!(field(&body, "user_id")?, user.as_str());

	#[cfg(feature = "oidc")]
	oidc_headroom(services, base, user).await?;

	let small = fill_headroom(services, Anonymous);
	assert_matrix(&reply(login().send().await?).await?, 429, "M_LIMIT_EXCEEDED");
	let upload = http
		.post(format!("{base}{UPLOAD}"))
		.bearer_auth(USER_TOKEN)
		.header(CONTENT_TYPE, "application/octet-stream")
		.body(vec![b'x'; LARGE_UPLOAD]);
	let uploaded = accepted(upload.send().await?).await?;
	assert!(field(&uploaded, "content_uri")?.starts_with("mxc://"));
	assert_eq!(services.server.body_budget.in_flight_total(), limits(services).anonymous.total);
	drop((small, large));
	assert_idle(services);
	Ok(())
}

#[cfg(feature = "oidc")]
async fn oidc_headroom(services: &Services, base: &str, user: &UserId) -> Result {
	let budget = &services.server.body_budget;
	let pool = limits(services).anonymous;
	let http = &services.client.clients.default;
	let oidc = services.oauth.get_server()?;
	let client = "body-budget-client";
	let grant = oidc.create_device_grant(client, "openid");
	oidc.verify_device_grant(&grant.user_code, user, None)
		.await?;
	oidc.approve_device_grant(&grant.user_code, user.to_owned(), None)
		.await?;
	let token = || http.post(format!("{base}/_tuwunel/oidc/token"));
	let userinfo = |value: &str| {
		http.post(format!("{base}/_tuwunel/oidc/userinfo"))
			.form(&[("access_token", value)])
	};
	let poll = || {
		token().form(&[
			("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
			("client_id", client),
			("device_code", grant.device_code.as_str()),
		])
	};

	let small = fill_headroom(services, Anonymous);
	let response = poll().send().await?;
	assert_eq!(response.headers()[PRAGMA], "no-cache");
	assert_oauth_error(response, 429, "slow_down").await?;
	assert_oauth_error(userinfo(USER_TOKEN).send().await?, 429, "slow_down").await?;
	assert_eq!(budget.in_flight_anonymous(), pool.total);

	// The refused poll did not consume the grant; it succeeds with headroom free.
	drop(small);
	let (status, body) = reply(poll().send().await?).await?;
	assert_eq!(status, 200, "{body}");
	assert_eq!(field(&body, "token_type")?, "Bearer");
	assert_eq!(budget.in_flight_total(), pool.large);

	let oversized = token()
		.body(vec![b'x'; LARGE_ANONYMOUS_BODY])
		.send()
		.await?;
	assert_eq!(oversized.headers()[PRAGMA], "no-cache");
	assert_oauth_error(oversized, 413, "invalid_request").await?;
	assert_oauth_error(userinfo(&"x".repeat(8192)).send().await?, 413, "invalid_request").await
}

#[cfg(feature = "oidc")]
async fn assert_oauth_error(response: Response, expected: u16, code: &str) -> Result {
	assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
	let (status, body) = reply(response).await?;
	assert_eq!(status, expected, "{body}");
	assert_eq!(body["error"], code, "{body}");
	assert_ne!(field(&body, "error_description")?, "");
	Ok(())
}

async fn authenticated_headroom(services: &Services, base: &str) -> Result {
	const FIRST_FRAME: &[u8] = &[b'x'; 16 * 1024];
	let large = fill_large(services, Authenticated);
	let headers = format!(
		"Authorization: Bearer {USER_TOKEN}\r\nContent-Type: \
		 application/octet-stream\r\nContent-Length: {LARGE_UPLOAD}\r\n"
	);
	let mut stream = open_partial(base, "POST", UPLOAD, &headers).await?;
	// The first frame fits small-request headroom, but the declared body does not.
	// Leave the upload incomplete so it cannot be shed only on a later frame.
	stream.write_all(FIRST_FRAME).await?;
	assert_matrix(&partial_reply(stream).await?, 429, "M_LIMIT_EXCEEDED");
	small_authenticated(services, base).await?;
	let (status, body) = federation_transaction(services, base).await?;
	assert_eq!(status, 200, "{body}");
	let budget = &services.server.body_budget;
	assert_eq!(budget.in_flight_total(), limits(services).authenticated.large);
	drop(large);
	assert_idle(services);
	Ok(())
}

async fn federation_headroom(services: &Services, base: &str) -> Result {
	let budget = &services.server.body_budget;
	let pool = limits(services).federation;
	let large = fill_large(services, Federation);
	let (status, body) = federation_transaction(services, base).await?;
	assert_eq!(status, 200, "{body}");
	assert_eq!(budget.in_flight_total(), pool.large);

	let small = fill_headroom(services, Federation);
	assert_matrix(&federation_transaction(services, base).await?, 429, "M_LIMIT_EXCEEDED");
	small_authenticated(services, base).await?;
	assert_eq!(budget.in_flight_total(), pool.total);
	drop((small, large));
	assert_idle(services);
	Ok(())
}

async fn rendezvous_admission(services: &Services, base: &str) -> Result {
	let (id, meta) = services
		.rendezvous
		.create(Bytes::from_static(b"initial"));
	let session = format!("/_matrix/client/unstable/io.element.msc4388/rendezvous/{id}");
	let path = format!("{session}/txn");
	let http = &services.client.clients.default;
	let update = json!({"sequence_token": meta.sequence_token(), "data": "updated"});
	let put = || http.put(format!("{base}{path}")).json(&update);
	let large = fill_large(services, Anonymous);
	let small = fill_headroom(services, Anonymous);
	assert_matrix(&reply(put().send().await?).await?, 429, "M_LIMIT_EXCEEDED");
	drop(small);
	let recorded = accepted(put().send().await?).await?;
	let small = fill_headroom(services, Anonymous);
	let budget = &services.server.body_budget;
	let full = limits(services).anonymous.total;
	assert_eq!(budget.in_flight_anonymous(), full);

	let oversized = |path: &str| {
		http.put(format!("{base}{path}"))
			.header(CONTENT_TYPE, "application/json")
			.body(vec![b'x'; LARGE_ANONYMOUS_BODY])
	};
	assert_eq!(accepted(oversized(&path).send().await?).await?, recorded);
	// An oversized replay must succeed without waiting for any bytes.
	let headers =
		format!("Content-Type: application/json\r\nContent-Length: {LARGE_ANONYMOUS_BODY}\r\n");
	let stream = open_partial(base, "PUT", &path, &headers).await?;
	assert_eq!(partial_reply(stream).await?, (200, recorded));
	assert_eq!(budget.in_flight_total(), full);
	drop((small, large));
	assert_idle(services);

	let unrecorded = format!("{session}/unrecorded");
	let too_large = oversized(&unrecorded).send().await?;
	assert_matrix(&reply(too_large).await?, 413, "M_TOO_LARGE");
	slow_body(services, base, "PUT", &unrecorded).await
}

#[cfg(feature = "livekit")]
#[test]
fn declared_large_livekit_webhook_cannot_use_headroom() -> Result {
	boot(
		"preauth-livekit-webhook",
		[
			"logging.enable=false",
			"http.receive_timeout=5",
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
	let large = fill_large(services, Authenticated);
	let now = now_secs();
	let claims = json!({
		"iss": "body-budget-webhook",
		"nbf": now,
		"exp": now.saturating_add(300),
		"sha256": STANDARD.encode(sha256(NOTICE.as_bytes())),
	});
	let key = EncodingKey::from_secret(b"body-budget-webhook-secret");
	let authorization =
		encode(&Header::new(Algorithm::HS256), &claims, &key).expect("webhook token signs");

	let headers = format!("Content-Length: {LARGE_UPLOAD}\r\nAuthorization: {authorization}\r\n");
	let mut stream = open_partial(base, "POST", WEBHOOK, &headers).await?;
	// A first frame that fits small-request headroom cannot admit a declared large body.
	stream.write_all(NOTICE.as_bytes()).await?;
	assert_matrix(&partial_reply(stream).await?, 429, "M_LIMIT_EXCEEDED");

	let http = &services.client.clients.default;
	let small = http
		.post(format!("{base}{WEBHOOK}"))
		.header("Authorization", authorization);
	assert_eq!(small.body(NOTICE).send().await?.status(), StatusCode::OK);
	drop(large);
	assert_idle(services);
	Ok(())
}

async fn small_authenticated(services: &Services, base: &str) -> Result {
	let client = Client { services, base, token: USER_TOKEN };
	client
		.post("keys/query", &json!({"device_keys": {}}))
		.await?;
	Ok(())
}

async fn federation_transaction(services: &Services, base: &str) -> Result<Reply> {
	let request = TransactionRequest::new(
		TransactionId::new(),
		services.globals.server_name().to_owned(),
		MilliSecondsSinceUnixEpoch::now(),
	);
	let (status, body) = federation::send(services, base, request).await?;
	Ok((status, serde_json::from_str(&body)?))
}

fn limits(services: &Services) -> BodyBudgetLimits {
	BodyBudgetLimits::from_max_request_size(services.server.config.http.max_request_size)
}

fn fill_large(services: &Services, class: BodyBudgetClass) -> BodyBudgetGuard {
	let limits = limits(services);
	let mut guard = BodyBudgetGuard::new(&services.server.body_budget, class, limits);
	assert!(guard.try_reserve(limits.pool(class).large));
	guard
}

// Only distinct small requests can consume the remaining headroom.
fn fill_headroom(services: &Services, class: BodyBudgetClass) -> Vec<BodyBudgetGuard> {
	let limits = limits(services);
	let pool = limits.pool(class);
	let headroom = pool.total.saturating_sub(pool.large);
	(0..headroom)
		.step_by(pool.small_request_bytes)
		.map(|offset| {
			let mut guard = BodyBudgetGuard::new(&services.server.body_budget, class, limits);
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

fn assert_idle(services: &Services) {
	assert_eq!(services.server.body_budget.in_flight_total(), 0);
}

async fn reply(response: Response) -> Result<Reply> {
	Ok((response.status().as_u16(), response.json().await?))
}

fn assert_matrix((status, body): &Reply, expected: u16, code: &str) {
	assert_eq!(*status, expected, "{body}");
	assert_eq!(body["errcode"], code, "{body}");
	if expected == 429 {
		assert_eq!(body["retry_after_ms"], 1_000, "{body}");
	}
}

// Keep the write side open; HTTP/1.0 lets us read an unchunked reply to EOF.
async fn open_partial(base: &str, method: &str, path: &str, headers: &str) -> Result<TcpStream> {
	let addr: SocketAddr = base
		.trim_start_matches("http://")
		.parse()
		.expect("fixture uses a socket address");
	assert!(addr.ip().is_loopback(), "the TCP helper only connects to the local fixture");
	let mut stream = TcpStream::connect(addr).await?;
	let head = format!("{method} {path} HTTP/1.0\r\nHost: {addr}\r\n{headers}\r\n");
	stream.write_all(head.as_bytes()).await?;
	Ok(stream)
}

async fn partial_reply(mut stream: TcpStream) -> Result<Reply> {
	let mut response = String::new();
	timeout(REPLY_DEADLINE, stream.read_to_string(&mut response))
		.await
		.map_err(|_| err!("no complete HTTP response before the deadline"))??;
	let (head, body) = response
		.split_once("\r\n\r\n")
		.ok_or_else(|| err!("no HTTP headers in {response:?}"))?;
	let status = head
		.split_ascii_whitespace()
		.nth(1)
		.ok_or_else(|| err!("no HTTP status line in {head:?}"))?;
	Ok((status.parse()?, serde_json::from_str(body)?))
}
