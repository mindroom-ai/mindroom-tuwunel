mod support;

#[cfg(test)]
mod tests {
	use std::{
		collections::BTreeMap,
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
		time::Duration,
	};

	use axum::{
		Extension, Json, Router, body::Body, http::StatusCode as AxumStatus, response::Response,
		routing::any,
	};
	use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
	use serde_json::json;
	use tokio::sync::Notify;
	use tower::ServiceExt;
	use tuwunel_core::{
		Result,
		http::{Request, StatusCode, header},
		ruma::user_id,
		utils::url::url_encode,
	};
	use tuwunel_service::{
		Services,
		oauth::Session,
		users::{DeactivationReason, LoginTokenPurpose},
	};
	use url::Url;

	use super::support::{Harness, api_router};

	const LOGIN_REDIRECT: &str = "https%3A%2F%2Fclient.example.test%2Flogin%2Fdone";

	/// Pin the branches of `complete_sso_session` that the new-user happy path
	/// in `apple_userinfo_fallback` does not reach. `complete_sso_session` is
	/// the helper extracted during the upstream-main rebase so the browser SSO
	/// callback and the native Apple endpoint share one identity -> account
	/// completion path; a rebase that silently drops or reorders a step inside
	/// it still compiles, so these drive the real router (redirect -> callback)
	/// to catch that.
	///
	/// The login scenarios run against separate providers/identities in a
	/// single server, because each `with_services` initializes the global
	/// tracing subscriber and a test binary can only do that once.
	#[test]
	#[expect(clippy::too_many_lines)]
	fn complete_sso_session_reuse_rejection_and_reactivation() -> Result {
		let mut harness = Harness::new("mindroom_rebase_sso_completion", [
			"well_known.client=\"https://client.example.test/base/\"".to_owned(),
			"authentication.oidc.registration_allowed_redirect_hosts=[\"https://client.example.test/\",\"https://client.example.test/login/*\"]".to_owned(),
		])?;

		// Scenario A: re-login reuses the identity and deletes the prior session.
		let token_requested = Arc::new(AtomicBool::new(false));
		let reuse = harness.mock_server(
			idp_router("sub-reuse", "reuseone@example.test")
				.layer(Extension(token_requested.clone())),
		)?;
		// Scenario B: an admin-deactivated account is rejected on re-login.
		let admin = harness.mock_server(idp_router("sub-admin", "reusetwo@example.test"))?;
		// Scenario C: a self-deactivated account is reactivated on re-login.
		let reactivate =
			harness.mock_server(idp_router("sub-self", "reusethree@example.test"))?;
		// Scenario E: a locked account is rejected on re-login.
		let locked = harness.mock_server(idp_router("sub-locked", "locked@example.test"))?;

		harness
			.args
			.option
			.extend(provider_options("reuse", "reuse-client", &reuse.base_url));
		harness
			.args
			.option
			.extend(provider_options("admin", "admin-client", &admin.base_url));
		harness.args.option.extend(provider_options(
			"reactivate",
			"reactivate-client",
			&reactivate.base_url,
		));
		harness
			.args
			.option
			.extend(provider_options("locked", "locked-client", &locked.base_url));

		let result = harness.with_services(async |services| {
			let (state, _guard) = tuwunel_api::router::state::create(services.clone());
			let router = api_router(&services.server).with_state(state);

			reject_legacy_redirect(&services, &router, &token_requested).await?;

			// --- Scenario A: identity reuse + previous-session deletion --------
			let reuse_user = user_id!("@reuseone:localhost");
			let (sess1, status1, location1) = drive_login(&router, "reuse-client").await;
			assert!(token_requested.load(Ordering::Acquire), "valid callback exchanges code");
			assert_eq!(status1, StatusCode::FOUND, "first login should complete: {location1:?}");
			assert!(has_login_token(location1.as_ref()), "first login should mint a loginToken");
			assert!(services.users.exists(reuse_user).await, "first login should register");
			let (exchange1, session1) = exchange_login_token(&router, location1.as_ref()).await;
			assert_eq!(exchange1, StatusCode::OK, "first loginToken should log in: {session1}");
			assert_eq!(session1["user_id"], reuse_user.as_str());
			assert_eq!(services.users.origin(reuse_user).await?, "sso");
			assert!(
				services.oauth.sessions.get(&sess1).await.is_ok(),
				"first login's session should be committed",
			);

			let (sess2, status2, location2) = drive_login(&router, "reuse-client").await;
			assert_eq!(status2, StatusCode::FOUND, "re-login should complete: {location2:?}");
			assert!(has_login_token(location2.as_ref()), "re-login should mint a loginToken");
			assert_ne!(sess1, sess2, "re-login should use a fresh session id");
			assert!(services.users.is_active_local(reuse_user).await);
			assert!(
				services.oauth.sessions.get(&sess2).await.is_ok(),
				"the newest session should be committed",
			);
			assert!(
				services.oauth.sessions.get(&sess1).await.is_err(),
				"re-login should delete the previous session for the same identity",
			);

			// --- Scenario B: admin-deactivated accounts cannot re-login --------
			let admin_user = user_id!("@reusetwo:localhost");
			let (_a1, admin_status1, _al1) = drive_login(&router, "admin-client").await;
			assert_eq!(admin_status1, StatusCode::FOUND, "admin-scenario first login registers");

			services
				.deactivate
				.full_deactivate(admin_user, false, DeactivationReason::Admin)
				.await?;
			assert!(services.users.is_deactivated(admin_user).await?);

			let (_a2, admin_status2, admin_location2) =
				drive_login(&router, "admin-client").await;
			assert_ne!(
				admin_status2,
				StatusCode::FOUND,
				"admin-deactivated account must not complete SSO login: {admin_location2:?}",
			);
			assert!(
				!has_login_token(admin_location2.as_ref()),
				"a rejected login must not mint a loginToken: {admin_location2:?}",
			);
			assert!(
				services.users.is_deactivated(admin_user).await?,
				"account must stay deactivated after the rejected re-login",
			);

			// --- Scenario C: self-deactivated accounts reactivate on re-login --
			let self_user = user_id!("@reusethree:localhost");
			let (_c1, self_status1, _cl1) = drive_login(&router, "reactivate-client").await;
			assert_eq!(self_status1, StatusCode::FOUND, "self-scenario first login registers");

			services
				.deactivate
				.full_deactivate(self_user, false, DeactivationReason::SelfService)
				.await?;
			assert!(services.users.is_deactivated(self_user).await?);

			let (_c2, self_status2, self_location2) =
				drive_login(&router, "reactivate-client").await;
			assert_eq!(
				self_status2,
				StatusCode::FOUND,
				"self-deactivated account should reactivate + complete: {self_location2:?}",
			);
			assert!(
				has_login_token(self_location2.as_ref()),
				"reactivated login should mint a loginToken: {self_location2:?}",
			);
			assert!(
				services.users.is_active_local(self_user).await,
				"self-deactivated account should be active again after SSO re-login",
			);

			// Login refuses deactivated accounts, so the reactivation must hold
			// until the client exchanges the token the callback minted.
			let (self_exchange, self_session) =
				exchange_login_token(&router, self_location2.as_ref()).await;
			assert_eq!(
				self_exchange,
				StatusCode::OK,
				"the reactivated account's loginToken should log in: {self_session}",
			);
			assert_eq!(self_session["user_id"], self_user.as_str());
			assert!(
				self_session["access_token"]
					.as_str()
					.is_some_and(|token| !token.is_empty()),
				"the reactivated login should return an access token: {self_session}",
			);

			// --- Scenario D: one identity is committed serially ----------------
			let identity = "serialized-identity";
			let identity_user = user_id!("@serialized:localhost").to_owned();
			let first_entered = Arc::new(Notify::new());
			let release_first = Arc::new(Notify::new());
			let second_started = Arc::new(Notify::new());
			let second_entered = Arc::new(AtomicBool::new(false));

			let first_sessions = services.oauth.sessions.clone();
			let first_user = identity_user.clone();
			let first_entered_task = first_entered.clone();
			let release_first_task = release_first.clone();
			let first = tokio::spawn(async move {
				first_sessions
					.commit_identity_session(identity, async move |old_user_id| {
						assert!(old_user_id.is_none());
						first_entered_task.notify_one();
						release_first_task.notified().await;

						Ok((
							Session {
								sess_id: Some("serialized-first".to_owned()),
								user_id: Some(first_user),
								..Default::default()
							},
							(),
						))
					})
					.await
			});

			first_entered.notified().await;

			let second_sessions = services.oauth.sessions.clone();
			let second_user = identity_user.clone();
			let second_started_task = second_started.clone();
			let second_entered_task = second_entered.clone();
			let second = tokio::spawn(async move {
				second_started_task.notify_one();
				second_sessions
					.commit_identity_session(identity, async move |old_user_id| {
						second_entered_task.store(true, Ordering::Release);
						assert_eq!(old_user_id.as_ref(), Some(&second_user));

						Ok((
							Session {
								sess_id: Some("serialized-second".to_owned()),
								user_id: Some(second_user),
								..Default::default()
							},
							(),
						))
					})
					.await
			});

			second_started.notified().await;
			tokio::time::sleep(Duration::from_millis(100)).await;
			assert!(
				!second_entered.load(Ordering::Acquire),
				"a second commit for the same identity entered before the first completed",
			);

			release_first.notify_one();
			let (_, (), first_old_session) = first.await.expect("first task should join")?;
			let (_, (), second_old_session) = second.await.expect("second task should join")?;
			assert!(first_old_session.is_none());
			assert_eq!(second_old_session.as_deref(), Some("serialized-first"));
			assert_eq!(
				services
					.oauth
					.sessions
					.get_sess_id_by_unique_id(identity)
					.await?,
				"serialized-second",
			);

			// --- Scenario E: locked accounts cannot re-login -------------------
			let locked_user = user_id!("@locked:localhost");
			let (_e1, locked_status1, _el1) = drive_login(&router, "locked-client").await;
			assert_eq!(locked_status1, StatusCode::FOUND, "first locked login registers");

			services
				.users
				.set_locked(locked_user, &services.globals.server_user);

			let (_e2, locked_status2, locked_location2) =
				drive_login(&router, "locked-client").await;
			assert_eq!(
				locked_status2,
				StatusCode::UNAUTHORIZED,
				"a locked account must not complete SSO login: {locked_location2:?}",
			);
			assert!(
				!has_login_token(locked_location2.as_ref()),
				"a locked account's login must not mint a loginToken: {locked_location2:?}",
			);

			// --- Scenario F: non-HTTPS or scheme-aliased redirects must confirm -
			// Only HTTPS paths match these rules; similarly named private schemes
			// must still show the Continue page.
			for untrusted_redirect in [
				"http%3A%2F%2Fclient.example.test%2Fdone",
				"evil%3A%2F%2Fclient.example.test%2Fdone",
				"client.example.test%3A%2Fdone",
			] {
				let (_sess, status, location) =
					drive_login_to(&router, "reuse-client", untrusted_redirect).await;
				assert_eq!(
					status,
					StatusCode::OK,
					"untrusted redirect {untrusted_redirect} must show confirmation page, got \
					 {status} ({location:?})",
				);
				assert!(
					location.is_none(),
					"untrusted redirect {untrusted_redirect} must not auto-redirect: \
					 {location:?}",
				);
			}

			check_redirect_scopes(&services, &router).await
		});

		reuse.handle.abort();
		admin.handle.abort();
		reactivate.handle.abort();
		locked.handle.abort();
		result
	}

	async fn reject_legacy_redirect(
		services: &Services,
		router: &Router,
		token_requested: &AtomicBool,
	) -> Result {
		let client = "reuse-client";
		let (sess_id, grant_cookie) = start_login(router, client, LOGIN_REDIRECT).await;
		let stored = &services.db["oauthid_session"];
		let mut legacy = stored.get(&sess_id).await?.to_vec();
		// The old CBOR record stored the URL string under an equal-length key.
		let key = b"redirect_uri";
		let offset = legacy
			.windows(key.len())
			.position(|bytes| bytes == key)
			.expect("redirect_uri field in grant session");
		legacy[offset..][..key.len()].copy_from_slice(b"redirect_url");
		stored.insert(&sess_id, &legacy);
		assert!(
			services
				.oauth
				.sessions
				.get(&sess_id)
				.await?
				.redirect_uri
				.is_none()
		);

		let response = finish_login(router, client, &sess_id, &grant_cookie).await;
		assert_eq!(response.status(), StatusCode::BAD_REQUEST);
		assert!(!response.headers().contains_key(header::LOCATION));
		assert!(!token_requested.load(Ordering::Acquire), "must not exchange the code");
		assert!(
			!services
				.users
				.exists(user_id!("@reuseone:localhost"))
				.await
		);
		assert_eq!(stored.get(&sess_id).await?.as_ref(), legacy.as_slice());
		Ok(())
	}

	async fn check_redirect_scopes(services: &Services, router: &Router) -> Result {
		use LoginTokenPurpose::{ClientLogin, OidcAccount, OidcAuthorize, OidcDevice};

		for (path, purpose) in [
			("/base/_tuwunel/oidc/_complete?oidc_req_id=example", OidcAuthorize),
			("/base/_tuwunel/oidc/account_callback?action=org.matrix.profile", OidcAccount),
			("/base/_tuwunel/oidc/device_callback?user_code=example", OidcDevice),
			("/#/login", ClientLogin),
			("/login/example.test", ClientLogin),
		] {
			let uri = format!("https://client.example.test{path}");
			let (_, status, location) =
				drive_login_to(router, "reuse-client", &url_encode(&uri)).await;
			assert_eq!(status, StatusCode::FOUND, "{path}");
			let destination = Url::parse(&location.expect("silent redirect"))?;
			assert_eq!(destination.path(), Url::parse(&uri)?.path());
			let token = destination
				.query_pairs()
				.find(|(key, _)| key == "loginToken")
				.expect("login token")
				.1;
			let login = services
				.users
				.find_login_token_with_provider(&token, purpose)
				.await?;
			assert_eq!(login.user_id, user_id!("@reuseone:localhost"));
			assert_eq!(login.idp_id.as_deref(), Some("reuse-client"));
		}

		for path in [
			"/other/example/",
			"/login",
			"/login-elsewhere",
			"/pages/../login/example",
			"/login/../other/example/",
			"/base/pages/../_tuwunel/oidc/_complete",
			"/base\\_tuwunel/oidc/_complete",
			"/base//_tuwunel/oidc/_complete",
			"/base/_tuwunel/oidc/_complete/",
			"/base/_tuwunel/oidc/_complete#login",
			"/base/_tuwunel/oidc/_complete?%6cOGINtOKEN=existing",
			"/_tuwunel/oidc/_complete",
		] {
			let uri = format!("https://client.example.test{path}");
			let (_, response) =
				drive_login_response(router, "reuse-client", &url_encode(&uri)).await;
			assert_eq!(response.status(), StatusCode::OK, "{path}");
			assert!(!response.headers().contains_key(header::LOCATION), "{path}");
			let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
				.await
				.expect("readable confirmation page");
			let html = std::str::from_utf8(&bytes)?;
			let mut display = Url::parse(&uri)?;
			display.set_query(None);
			display.set_fragment(None);
			assert!(html.contains("Continue sign-in"));
			assert!(html.contains(&format!("<strong>{display}</strong>")), "{path}");
		}

		Ok(())
	}

	fn provider_options(id: &str, client: &str, base: &str) -> Vec<String> {
		vec![
			format!("identity_provider.{id}.brand=\"appleoidc\""),
			format!("identity_provider.{id}.client_id=\"{client}\""),
			format!("identity_provider.{id}.client_secret=\"secret\""),
			format!("identity_provider.{id}.issuer_url=\"{base}\""),
			format!(
				"identity_provider.{id}.discovery_url=\"{base}/.well-known/openid-configuration\""
			),
			format!(
				"identity_provider.{id}.callback_url=\"https://matrix.example.test/_matrix/client/unstable/login/sso/callback/{client}\""
			),
		]
	}

	/// Drive one full redirect -> callback for `client` to the allowlisted HTTPS
	/// test redirect URL and return `(sess_id, callback_status, callback_location)`.
	async fn drive_login(router: &Router, client: &str) -> (String, StatusCode, Option<String>) {
		drive_login_to(router, client, LOGIN_REDIRECT).await
	}

	/// Drive one full redirect -> callback for `client` with an explicit
	/// percent-encoded `redirect_url`.
	async fn drive_login_to(
		router: &Router,
		client: &str,
		encoded_redirect_url: &str,
	) -> (String, StatusCode, Option<String>) {
		let (sess_id, response) =
			drive_login_response(router, client, encoded_redirect_url).await;
		let status = response.status();
		let location = response
			.headers()
			.get(header::LOCATION)
			.map(|value| value.to_str().expect("UTF-8 Location").to_owned());

		(sess_id, status, location)
	}

	async fn drive_login_response(
		router: &Router,
		client: &str,
		encoded_redirect_url: &str,
	) -> (String, Response) {
		let (sess_id, grant_cookie) = start_login(router, client, encoded_redirect_url).await;
		let response = finish_login(router, client, &sess_id, &grant_cookie).await;
		(sess_id, response)
	}

	async fn start_login(
		router: &Router,
		client: &str,
		encoded_redirect_url: &str,
	) -> (String, String) {
		let response = router
			.clone()
			.oneshot(
				Request::builder()
					.method("GET")
					.uri(format!(
						"/_matrix/client/v3/login/sso/redirect/{client}?\
						 redirectUrl={encoded_redirect_url}",
					))
					.header("X-Forwarded-For", "127.0.0.1")
					.body(Body::empty())
					.expect("valid request"),
			)
			.await
			.expect("router response");
		assert_eq!(response.status(), StatusCode::FOUND, "SSO redirect should succeed");

		let location = response
			.headers()
			.get(header::LOCATION)
			.expect("redirect Location")
			.to_str()
			.expect("UTF-8 Location")
			.to_owned();
		let location = Url::parse(&location).expect("absolute redirect URL");
		let sess_id = location
			.query_pairs()
			.into_owned()
			.collect::<BTreeMap<_, _>>()
			.get("state")
			.expect("state in grant query")
			.clone();

		let grant_cookie = response
			.headers()
			.get(header::SET_COOKIE)
			.expect("grant session cookie")
			.to_str()
			.expect("UTF-8 cookie")
			.split(';')
			.next()
			.expect("cookie name=value pair")
			.to_owned();

		(sess_id, grant_cookie)
	}

	async fn finish_login(
		router: &Router,
		client: &str,
		sess_id: &str,
		grant_cookie: &str,
	) -> Response {
		router
			.clone()
			.oneshot(
				Request::builder()
					.method("GET")
					.uri(format!(
						"/_matrix/client/unstable/login/sso/callback/{client}?code=mock-code&\
						 state={sess_id}",
					))
					.header(header::COOKIE, grant_cookie)
					.header("X-Forwarded-For", "127.0.0.1")
					.body(Body::empty())
					.expect("valid request"),
			)
			.await
			.expect("router response")
	}

	/// Exchange the `loginToken` from a callback redirect at `/login` and return
	/// the response status and body.
	async fn exchange_login_token(
		router: &Router,
		location: Option<&String>,
	) -> (StatusCode, serde_json::Value) {
		let location = Url::parse(location.expect("callback Location")).expect("absolute URL");
		let token = location
			.query_pairs()
			.find(|(key, _)| key == "loginToken")
			.map(|(_, value)| value.into_owned())
			.expect("loginToken in callback Location");

		let response = router
			.clone()
			.oneshot(
				Request::builder()
					.method("POST")
					.uri("/_matrix/client/v3/login")
					.header(header::CONTENT_TYPE, "application/json")
					.header("X-Forwarded-For", "127.0.0.1")
					.body(Body::from(
						json!({"type": "m.login.token", "token": token}).to_string(),
					))
					.expect("valid request"),
			)
			.await
			.expect("router response");

		let status = response.status();
		let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
			.await
			.expect("readable response body");
		let body = serde_json::from_slice(&bytes).expect("JSON response body");

		(status, body)
	}

	fn has_login_token(location: Option<&String>) -> bool {
		location
			.and_then(|location| Url::parse(location).ok())
			.is_some_and(|location| {
				location
					.query_pairs()
					.any(|(key, value)| key == "loginToken" && !value.is_empty())
			})
	}

	/// Discovery + token + failing-userinfo mock IdP; the appleoidc id_token
	/// fallback carries a stable `sub` so every login maps to one identity.
	fn idp_router(sub: &str, email: &str) -> Router {
		let id_token = build_unsigned_id_token(&json!({ "sub": sub, "email": email }));
		let token_response = json!({
			"token_type": "Bearer",
			"access_token": "mock-access-token",
			"expires_in": 3600,
			"id_token": id_token,
		});

		Router::new()
			.route(
				"/.well-known/openid-configuration",
				any(async |request: Request<Body>| {
					let base = format!(
						"http://{}",
						request
							.headers()
							.get(header::HOST)
							.expect("Host header")
							.to_str()
							.expect("UTF-8 Host"),
					);
					Json(json!({
						"issuer": base,
						"authorization_endpoint": format!("{base}/authorize"),
						"token_endpoint": format!("{base}/token"),
						"userinfo_endpoint": format!("{base}/userinfo"),
						"revocation_endpoint": format!("{base}/revoke"),
						"introspection_endpoint": format!("{base}/introspect"),
					}))
				}),
			)
			.route(
				"/token",
				any(move |requested: Option<Extension<Arc<AtomicBool>>>| {
					let token_response = token_response.clone();
					async move {
						if let Some(Extension(requested)) = requested {
							requested.store(true, Ordering::Release);
						}
						Json(token_response)
					}
				}),
			)
			.route(
				"/userinfo",
				any(async || (AxumStatus::INTERNAL_SERVER_ERROR, "userinfo unavailable")),
			)
	}

	fn build_unsigned_id_token(claims: &serde_json::Value) -> String {
		let header = b64.encode(serde_json::to_vec(&json!({"alg": "none"})).expect("header"));
		let payload = b64.encode(serde_json::to_vec(claims).expect("claims"));
		format!("{header}.{payload}.signature")
	}
}
