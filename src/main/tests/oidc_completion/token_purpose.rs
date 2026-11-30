use std::{collections::HashMap, net::TcpListener};

use axum::{
	Form, Json, Router,
	extract::State,
	http::HeaderMap,
	routing::{get, post},
};
use reqwest::{
	Client, Response, StatusCode, Url,
	header::{AUTHORIZATION, COOKIE, SET_COOKIE},
};
use serde_json::{Value, json};
use tuwunel_core::{Config, Err, Result, ruma::UserId};
use tuwunel_service::{
	Services,
	oauth::server::AuthRequest,
	users::LoginTokenPurpose::{self, OidcAuthorize},
};

use super::{
	approve, approve_for_code, location, login, new_native_request, parameter, peek_request,
	post_form, register_client, select_provider,
};

pub(super) async fn token_purpose(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	stale_refusal_preserves_token(services, client, base, user).await?;
	check_completion_binding(services, client, base, user).await?;
	check_sso_chain(services, client, base).await?;
	check_cross_purpose_refusal(services, client, base, user).await
}

async fn stale_refusal_preserves_token(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let token = "oidc-stale-refusal-token";
	let fields = [("oidc_req_id", "stale"), ("loginToken", token), ("action", "deny")];

	_ = services
		.users
		.create_login_token(user, token, OidcAuthorize);

	let refused = post_form(client, base, "_complete", &fields).await?;
	assert_eq!(refused.status(), StatusCode::NOT_FOUND);
	assert_eq!(
		services
			.users
			.find_from_login_token(token, OidcAuthorize)
			.await?,
		user
	);

	Ok(())
}

async fn check_completion_binding(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let redirect = "https://example.com/callback";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let unbound = peek_request(services, &req_id).await?;
	let oidc = services.oauth.get_server()?;
	let local = AuthRequest {
		local_auth_selected: true,
		..unbound.clone()
	};
	let upstream = AuthRequest {
		idp_id: Some("first-idp".to_owned()),
		..unbound.clone()
	};
	let token = "oidc-branch-token";
	let completion = Url::parse_with_params(&format!("{base}/_tuwunel/oidc/_complete"), [
		("oidc_req_id", req_id.as_str()),
		("loginToken", token),
	])?;

	for (request, provider) in [
		(&unbound, None),
		(&local, Some("first-idp")),
		(&upstream, None),
		(&upstream, Some("second-idp")),
	] {
		oidc.store_auth_request(&req_id, request);
		_ = services
			.users
			.create_login_token_with_provider(user, token, provider, OidcAuthorize);

		binding_refused(client, base, &completion).await?;
		assert_eq!(peek_request(services, &req_id).await?, *request);
		assert_eq!(
			services
				.users
				.find_from_login_token(token, OidcAuthorize)
				.await?,
			user
		);
	}

	Ok(())
}

async fn check_sso_chain(services: &Services, client: &Client, base: &str) -> Result {
	let original = Config::clone(&services.server.config);
	let mut chained = original.clone();
	chained.authentication.login.single_sso = true;
	services.config.replace(chained)?;

	let redirect = "https://example.com/callback";
	let client_id = register_client(services, redirect).await?;
	let req_id = new_native_request(client, base, &client_id, redirect).await?;
	let selection = select_provider(client, base, &req_id, "first-idp").await?;
	let first_sso = location(&selection)?;
	let bound = peek_request(services, &req_id).await?;
	assert_eq!(bound.idp_id.as_deref(), Some("first-idp"));

	// A direct sign-in at the second provider does not satisfy the first provider's branch.
	let direct = client
		.get(format!("{base}/_matrix/client/v3/login/sso/redirect/second-idp"))
		.query(&[("redirectUrl", parameter(&first_sso, "redirectUrl"))])
		.send()
		.await?;
	let wrong = sso_callback(client, &direct, "second-idp", "bob").await?;
	let wrong = sso_completion(&wrong, &req_id)?;
	binding_refused(client, base, &wrong).await?;
	assert_eq!(peek_request(services, &req_id).await?, bound);
	let token = parameter(&wrong, "loginToken");
	assert_eq!(
		services
			.users
			.peek_login_token(&token, OidcAuthorize)
			.await?,
		UserId::parse_with_server_name("bob", services.globals.server_name())?,
	);

	// Follow the selected provider and the second grant that its callback creates.
	let first = client.get(first_sso).send().await?;
	let second = sso_callback(client, &first, "first-idp", "alice").await?;
	let completion = sso_callback(client, &second, "second-idp", "carol").await?;
	let completion = sso_completion(&completion, &req_id)?;
	let html = client
		.get(completion.as_str())
		.send()
		.await?
		.error_for_status()?
		.text()
		.await?;
	assert!(html.contains(r#"name="action" value="approve""#));

	check_device_sso_chain(services, client, base, &client_id).await?;

	// Approval is a new HTTP request and must not recompute the completed chain.
	services.config.replace(original)?;
	let code = approve_for_code(client, base, &completion, redirect).await?;
	let session = services
		.oauth
		.get_server()?
		.exchange_auth_code(&code, &client_id, redirect, None, false)
		.await?;
	assert_eq!(
		session.user_id,
		UserId::parse_with_server_name("alice", services.globals.server_name())?,
	);
	peek_request(services, &req_id)
		.await
		.expect_err("approved request retired");
	services
		.users
		.peek_login_token(&parameter(&completion, "loginToken"), OidcAuthorize)
		.await
		.expect_err("approved login token consumed");

	Ok(())
}

async fn check_device_sso_chain(
	services: &Services,
	client: &Client,
	base: &str,
	client_id: &str,
) -> Result {
	let device_id = "CHAINEDSSO";
	let grant = services
		.oauth
		.get_server()?
		.create_device_grant(client_id, &format!("openid urn:matrix:client:device:{device_id}"));
	let selection = client
		.get(format!("{base}/_tuwunel/oidc/native"))
		.query(&[("user_code", grant.user_code.as_str()), ("idp_id", "first-idp")])
		.send()
		.await?;
	let first = client.get(location(&selection)?).send().await?;
	let second = sso_callback(client, &first, "first-idp", "alice").await?;
	let callback = sso_callback(client, &second, "second-idp", "carol").await?;
	let consent = location(&callback)?;
	assert_eq!(consent.path(), "/_tuwunel/oidc/device_callback");
	assert_eq!(parameter(&consent, "user_code"), grant.user_code);
	let token = parameter(&consent, "loginToken");
	client
		.get(consent)
		.send()
		.await?
		.error_for_status()?;

	let fields = [
		("user_code", grant.user_code.as_str()),
		("loginToken", token.as_str()),
		("action", "approve"),
	];
	post_form(client, base, "device_callback", &fields)
		.await?
		.error_for_status()?;
	let fields = [
		("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
		("device_code", grant.device_code.as_str()),
		("client_id", client_id),
	];
	post_form(client, base, "token", &fields)
		.await?
		.error_for_status()?;

	let user = UserId::parse_with_server_name("alice", services.globals.server_name())?;
	let provider = services
		.users
		.get_oidc_device_idp(&user, device_id.into())
		.await;
	assert_eq!(provider.as_deref(), Some("second-idp"));

	Ok(())
}

async fn check_cross_purpose_refusal(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	use LoginTokenPurpose::{ClientLogin, OidcAccount, OidcDevice};

	let redirect = "https://example.com/purpose";
	let client_id = register_client(services, redirect).await?;
	let completion = login(client, base, &client_id, redirect, "query").await?;
	let req_id = parameter(&completion, "oidc_req_id");
	let oidc = services.oauth.get_server()?;
	let grant = oidc.create_device_grant(&client_id, "openid");
	// Isolate the expected login failures from the other exercises' limiter.
	let ip = "127.0.0.66";
	let token = "oidc-purpose-test";

	for purpose in [ClientLogin, OidcAuthorize, OidcAccount, OidcDevice] {
		_ = services
			.users
			.create_login_token(user, token, purpose);
		for (expected, route, key, value) in [
			(OidcAuthorize, "_complete", "oidc_req_id", req_id.as_str()),
			(OidcAccount, "account_callback", "action", "org.matrix.profile"),
			(OidcDevice, "device_callback", "user_code", grant.user_code.as_str()),
		] {
			if expected != purpose {
				let response = client
					.get(format!("{base}/_tuwunel/oidc/{route}"))
					.header("x-real-ip", ip)
					.query(&[(key, value), ("loginToken", token)])
					.send()
					.await?;
				assert_eq!(response.status(), StatusCode::FORBIDDEN, "{purpose:?} at {route}");
			}
		}
		let matrix = client
			.post(format!("{base}/_matrix/client/v3/login"))
			.header("x-real-ip", ip)
			.json(&json!({"type": "m.login.token", "token": token}))
			.send()
			.await?;
		if purpose == ClientLogin {
			assert_eq!(matrix.status(), StatusCode::OK);
			services
				.users
				.peek_login_token(token, purpose)
				.await
				.expect_err("Matrix login consumed its token");
		} else {
			assert_eq!(matrix.status(), StatusCode::FORBIDDEN, "{purpose:?} at Matrix login");
			assert_eq!(
				services
					.users
					.find_from_login_token(token, purpose)
					.await?,
				user
			);
		}
	}
	peek_request(services, &req_id).await?;

	Ok(())
}

async fn binding_refused(client: &Client, base: &str, completion: &Url) -> Result {
	let response = client.get(completion.as_str()).send().await?;
	assert_eq!(response.status(), StatusCode::FORBIDDEN, "completion GET");
	for action in ["approve", "deny"] {
		let response = approve(client, base, completion, action).await?;
		assert_eq!(response.status(), StatusCode::FORBIDDEN, "completion {action}");
	}

	Ok(())
}

// As in the SSO account tests, use the code to tell the mock which subject signed in.
async fn sso_callback(
	client: &Client,
	grant: &Response,
	idp: &str,
	code: &str,
) -> Result<Response> {
	assert!(grant.status().is_redirection(), "SSO grant for {idp}");
	let authorization = location(grant)?;
	assert_eq!(parameter(&authorization, "client_id"), idp);
	let callback = Url::parse(&parameter(&authorization, "redirect_uri"))?;
	assert_eq!(callback.path(), format!("/_tuwunel/sso/callback/{idp}"));
	let cookie = grant.headers()[SET_COOKIE]
		.to_str()
		.expect("grant cookie")
		.split(';')
		.next()
		.expect("cookie pair");
	let state = parameter(&authorization, "state");

	client
		.get(callback)
		.query(&[("code", code), ("state", state.as_str())])
		.header(COOKIE, cookie)
		.send()
		.await
		.map_err(Into::into)
}

fn sso_completion(response: &Response, req_id: &str) -> Result<Url> {
	assert!(response.status().is_redirection(), "SSO callback did not redirect");
	let completion = location(response)?;
	assert_eq!(completion.path(), "/_tuwunel/oidc/_complete");
	assert_eq!(parameter(&completion, "oidc_req_id"), req_id);

	Ok(completion)
}

pub(super) async fn serve_provider(listener: TcpListener, issuer: String) -> Result {
	let app = Router::new()
		.route("/.well-known/openid-configuration", get(discover))
		.route("/token", post(token))
		.route("/userinfo", get(userinfo))
		.with_state(issuer);

	axum_server::from_tcp(listener)?
		.serve(app.into_make_service())
		.await?;

	Err!("the identity provider stand-in stopped serving")
}

async fn discover(State(issuer): State<String>) -> Json<Value> {
	Json(json!({
		"issuer": issuer,
		"authorization_endpoint": format!("{issuer}/authorize"),
		"token_endpoint": format!("{issuer}/token"),
		"userinfo_endpoint": format!("{issuer}/userinfo"),
	}))
}

async fn token(Form(form): Form<HashMap<String, String>>) -> Json<Value> {
	Json(json!({ "access_token": form["code"], "token_type": "Bearer" }))
}

async fn userinfo(headers: HeaderMap) -> Json<Value> {
	let subject = headers[AUTHORIZATION]
		.to_str()
		.expect("authorization header")
		.trim_start_matches("Bearer ");

	Json(json!({ "sub": subject, "preferred_username": subject }))
}
