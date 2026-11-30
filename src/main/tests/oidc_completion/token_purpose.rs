use reqwest::{Client, StatusCode};
use serde_json::json;
use tuwunel_core::{Result, ruma::UserId};
use tuwunel_service::{
	Services,
	users::LoginTokenPurpose::{ClientLogin, OidcAccount, OidcAuthorize, OidcDevice},
};

use super::{new_native_request, peek_request, post_form, register_client};

pub(super) async fn token_purpose(
	services: &Services,
	client: &Client,
	base: &str,
	user: &UserId,
) -> Result {
	let redirect = "https://example.com/purpose";
	let client_id = register_client(services, redirect).await?;
	let oidc = services.oauth.get_server()?;
	let grant = oidc.create_device_grant(&client_id, "openid");
	let tokens = &services.db["logintoken_expiresatuserid"];
	let token = "oidc-purpose-test";

	for (purpose, ip) in [
		(Some(ClientLogin), "127.0.0.66"),
		(Some(OidcAuthorize), "127.0.0.67"),
		(Some(OidcAccount), "127.0.0.68"),
		(Some(OidcDevice), "127.0.0.69"),
		(None, "127.0.0.70"),
	] {
		if let Some(purpose) = purpose {
			_ = services
				.users
				.create_login_token(user, token, purpose);
		} else {
			// A pre-upgrade token with provider provenance but no purpose.
			tokens.raw_put(token, (u64::MAX, user, Some("example-provider")));
		}

		if purpose != Some(OidcAuthorize) {
			let req_id = new_native_request(client, base, &client_id, redirect).await?;
			assert_get_refused(client, base, "_complete", &[
				("oidc_req_id", &req_id),
				("loginToken", token),
			])
			.await?;
			let fields =
				[("oidc_req_id", req_id.as_str()), ("loginToken", token), ("action", "approve")];
			let response = post_form(client, base, "_complete", &fields).await?;
			assert_eq!(
				response.status(),
				StatusCode::FORBIDDEN,
				"{purpose:?}: completion approval"
			);

			let req_id = new_native_request(client, base, &client_id, redirect).await?;
			let fields =
				[("oidc_req_id", req_id.as_str()), ("loginToken", token), ("action", "deny")];
			let response = post_form(client, base, "_complete", &fields).await?;
			assert_eq!(response.status(), StatusCode::OK, "completion denial is idempotent");
			peek_request(services, &req_id)
				.await
				.expect_err("denial retires the request");
		}

		for (expected, route, fields) in [
			(OidcAccount, "account_callback", [
				("action", "org.matrix.profile"),
				("loginToken", token),
				("displayname", "Example"),
			]),
			(OidcDevice, "device_callback", [
				("action", "approve"),
				("loginToken", token),
				("user_code", grant.user_code.as_str()),
			]),
		] {
			if purpose != Some(expected) {
				assert_get_refused(client, base, route, &fields).await?;
				let response = post_form(client, base, route, &fields).await?;
				assert_eq!(response.status(), StatusCode::FORBIDDEN, "{purpose:?}: {route} POST");
			}
		}

		// Neither a failed check nor a denial may spend a token for another flow.
		assert!(tokens.get(token).await.is_ok(), "{purpose:?}: token was spent");
		let response = client
			.post(format!("{base}/_matrix/client/v3/login"))
			// Keep these expected failures separate from other login rate-limit tests.
			.header("x-real-ip", ip)
			.json(&json!({"type": "m.login.token", "token": token}))
			.send()
			.await?;
		if purpose == Some(ClientLogin) {
			assert_eq!(response.status(), StatusCode::OK);
			assert!(tokens.get(token).await.is_err(), "Matrix login consumes its token");
		} else {
			assert_eq!(response.status(), StatusCode::FORBIDDEN, "{purpose:?}: Matrix login");
			assert!(tokens.get(token).await.is_ok(), "{purpose:?}: Matrix login spent the token");
		}
	}

	// A stale denial must still spend a token issued for OIDC authorization.
	_ = services
		.users
		.create_login_token(user, token, OidcAuthorize);
	let fields = [("oidc_req_id", "stale"), ("loginToken", token), ("action", "deny")];
	let response = post_form(client, base, "_complete", &fields).await?;
	assert_eq!(response.status(), StatusCode::OK);
	assert!(
		tokens.get(token).await.is_err(),
		"stale denial consumes the authorization token"
	);

	Ok(())
}

async fn assert_get_refused(
	client: &Client,
	base: &str,
	route: &str,
	fields: &[(&str, &str)],
) -> Result {
	let response = client
		.get(format!("{base}/_tuwunel/oidc/{route}"))
		.query(fields)
		.send()
		.await?;
	assert_eq!(response.status(), StatusCode::FORBIDDEN, "{route} GET");
	Ok(())
}
