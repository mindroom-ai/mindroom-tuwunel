mod native_apple;
mod uiaa;

use std::{borrow::Cow, collections::BTreeMap, net::IpAddr, time::Duration};

use axum::{
	extract::State,
	response::{Html, IntoResponse, Response},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
use const_str::format as const_format;
use futures::{FutureExt, TryFutureExt, future::try_join};
use reqwest::header::{
	CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderValue, REFERRER_POLICY,
	SET_COOKIE,
};
use ruma::{
	Mxc, OwnedMxcUri, OwnedRoomOrAliasId, OwnedUserId, UserId,
	api::{
		client::{
			session::{
				SsoRedirectAction,
				sso_callback::{self, unstable::Response as SsoCallbackResponse},
				sso_login, sso_login_with_provider,
			},
			uiaa::AuthType,
		},
		error::ErrorKind,
	},
};
use serde::{Deserialize, Serialize};
use serde_html_form::{from_str as from_form_str, to_string as to_form_string};
use tuwunel_core::{
	Err, Result, at,
	config::IdentityProvider,
	debug::INFO_SPAN_LEVEL,
	debug_info, debug_warn, err, info, is_not_equal_to,
	itertools::Itertools,
	utils,
	utils::{
		content_disposition::make_content_disposition,
		deadline_has_passed,
		hash::sha256,
		html::escape_template_value,
		result::{FlatOk, LogErr, NotFound},
		stream::ReadyExt,
		string::EMPTY,
		timepoint_from_now,
		url::{has_strict_http_redirect_path, is_strict_plain_path, redirect_allowlisted},
	},
	warn,
};
use tuwunel_service::{
	Services,
	client::read_response_capped,
	media::MXC_LENGTH,
	oauth::{
		CODE_VERIFIER_LENGTH, GITHUB_LOGIN_ISSUER, Provider, SESSION_ID_LENGTH, Session,
		TokenResponse, UserInfo, fallback_localpart, unique_id_iss_sub, unique_id_sub,
	},
	threepid::canonicalize_email,
	users::{LoginTokenPurpose, PASSWORD_SENTINEL, Register, SsoAssignment},
};
use url::Url;

pub(crate) use self::{
	native_apple::native_apple_login_route,
	uiaa::{sso_complete_js_route, sso_css_route, sso_fallback_route},
};
use super::TOKEN_LENGTH;
use crate::{ClientIp, Ruma, RumaResponse, router::ACCOUNT_HEAD, utils::bind_new_account_email};

/// Grant phase query string.
#[derive(Debug, Serialize)]
struct GrantQuery<'a> {
	client_id: &'a str,
	state: &'a str,
	nonce: &'a str,
	scope: &'a str,
	response_type: &'a str,
	access_type: &'a str,
	code_challenge_method: &'a str,
	code_challenge: &'a str,
	redirect_uri: Option<&'a str>,
	#[serde(skip_serializing_if = "Option::is_none")]
	prompt: Option<&'a str>,
}

#[derive(Debug, Deserialize, Serialize)]
struct GrantCookie<'a> {
	client_id: Cow<'a, str>,
	state: Cow<'a, str>,
	nonce: Cow<'a, str>,
	redirect_uri: Cow<'a, str>,
}

/// Browsers accept a `__Host-` cookie only when it is set by this host with
/// `Secure`, `Path=/` and no `Domain`, so the set and the removal cookie both
/// carry those attributes.
static GRANT_SESSION_COOKIE: &str = "__Host-tuwunel_grant_session";

static CONFIRM_HTML: &str = const_format!(
	r#"
<!DOCTYPE html>
<html lang="en">
	<head>
		{ACCOUNT_HEAD}
		<title>Continue sign-in · Tuwunel</title>
	</head>
	<body class="auth-page">
		<main class="auth-card auth-complete" aria-labelledby="auth-title">
			<h1 id="auth-title">Continue sign-in</h1>
			<p class="auth-description">
				You are signing in as <strong>{{user}}</strong> to <strong>{{target}}</strong>.
			</p>
			<p class="auth-description">Continue only if you started this sign-in.</p>
			<a class="auth-continue-link" href="{{location}}">Continue</a>
		</main>
	</body>
</html>"#
);

/// # `GET /_matrix/client/v3/login/sso/redirect`
///
/// A web-based Matrix client should instruct the user’s browser to navigate to
/// this endpoint in order to log in via SSO.
#[tracing::instrument(
	name = "sso_login",
	level = "debug",
	skip_all,
	fields(%client),
)]
pub(crate) async fn sso_login_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_login::v3::Request>,
) -> Result<sso_login::v3::Response> {
	if services
		.config
		.authentication
		.login
		.sso_custom_providers_page
	{
		return Err!(Request(NotImplemented(
			"authentication.login.sso_custom_providers_page has been enabled but this URL has \
			 not been overridden with any custom page listing the available providers..."
		)));
	}

	let redirect_url = body.body.redirect_url;
	let action = body.body.action;
	let default_idp_id = services
		.oauth
		.providers
		.get_default_id()
		.unwrap_or_default();

	handle_sso_login(&services, &client, default_idp_id, None, redirect_url, None, action)
		.map_ok(|response| sso_login::v3::Response {
			location: response.location,
			cookie: response.cookie,
		})
		.await
}

/// # `GET /_matrix/client/v3/login/sso/redirect/{idpId}`
///
/// This endpoint is the same as /login/sso/redirect, though with an IdP ID from
/// the original identity_providers array to inform the server of which IdP the
/// client/user would like to continue with.
#[tracing::instrument(
	name = "sso_login_with_provider",
	level = "info",
	skip_all,
	err(level = "debug"),
	fields(
		%client,
		idp_id = body.body.idp_id,
	),
)]
pub(crate) async fn sso_login_with_provider_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_login_with_provider::v3::Request>,
) -> Result<sso_login_with_provider::v3::Response> {
	let idp_id = body.body.idp_id;
	let redirect_url = body.body.redirect_url;
	let action = body.body.action;

	handle_sso_login(&services, &client, idp_id, None, redirect_url, None, action).await
}

async fn handle_sso_login(
	services: &Services,
	_client: &IpAddr,
	idp_id: String,
	chain_start_idp_id: Option<String>,
	raw_redirect_uri: String,
	user_id: Option<OwnedUserId>,
	action: Option<SsoRedirectAction>,
) -> Result<sso_login_with_provider::v3::Response> {
	let redirect_url = parse_redirect_url(&raw_redirect_uri)?;

	let provider = services.oauth.providers.get(&idp_id).await?;
	let sess_id = utils::random_string(SESSION_ID_LENGTH);
	let query_nonce = utils::random_string(CODE_VERIFIER_LENGTH);
	let cookie_nonce = utils::random_string(CODE_VERIFIER_LENGTH);
	let code_verifier = utils::random_string(CODE_VERIFIER_LENGTH);
	let code_challenge = b64.encode(sha256::hash(code_verifier.as_bytes()));
	let callback_uri = provider.callback_url.as_ref().map(Url::as_str);
	let scope = provider.scope.iter().join(" ");
	let prompt = action
		.filter(|_| provider.forward_action_prompt)
		.and_then(|action| matches!(action, SsoRedirectAction::Register).then_some("create"));

	let query = GrantQuery {
		client_id: &provider.client_id,
		state: &sess_id,
		nonce: &query_nonce,
		access_type: "online",
		response_type: "code",
		code_challenge_method: "S256",
		code_challenge: &code_challenge,
		redirect_uri: callback_uri,
		prompt,
		scope: scope
			.is_empty()
			.then_some("openid email profile")
			.unwrap_or(scope.as_str()),
	};

	let location = provider
		.authorization_url
		.clone()
		.map(|mut location| {
			location.set_query(to_form_string(&query).ok().as_deref());
			if !provider.extra_authorization_parameters.is_empty() {
				// Base wins on key collision so extras cannot disable CSRF/PKCE.
				let merged: BTreeMap<String, String> = provider
					.extra_authorization_parameters
					.clone()
					.into_iter()
					.chain(
						location
							.query_pairs()
							.map(|(k, v)| (k.into_owned(), v.into_owned())),
					)
					.collect();

				location.set_query(None);
				location.query_pairs_mut().extend_pairs(&merged);
			}
			location
		})
		.ok_or_else(|| {
			err!(Config("authorization_url", "Missing required IdentityProvider config"))
		})?;

	let cookie_val = GrantCookie {
		client_id: query.client_id.into(),
		state: query.state.into(),
		nonce: cookie_nonce.as_str().into(),
		redirect_uri: redirect_url.as_str().into(),
	};

	let cookie = grant_session_cookie(&cookie_val, &provider)?;

	let session = Session {
		idp_id: Some(idp_id),
		chain_start_idp_id,
		sess_id: Some(sess_id.clone()),
		redirect_uri: Some(raw_redirect_uri),
		code_verifier: Some(code_verifier),
		query_nonce: Some(query_nonce),
		cookie_nonce: Some(cookie_nonce),
		authorize_expires_at: provider
			.grant_session_duration
			.map(Duration::from_secs)
			.map(timepoint_from_now)
			.transpose()?,

		user_id,
		..Default::default()
	};

	services.oauth.sessions.put(&session).await;

	Ok(sso_login_with_provider::v3::Response {
		location: location.into(),
		cookie: Some(cookie.into()),
	})
}

fn grant_session_cookie(value: &GrantCookie<'_>, provider: &Provider) -> Result<String> {
	let max_age = provider
		.grant_session_duration
		.map(Duration::from_secs)
		.expect("Defaulted to Some value during configure_idp()")
		.try_into()
		.expect("std::time::Duration to time::Duration conversion failure");

	// CookieJar percent-decodes the value on read; encode it so the form survives.
	let cookie = Cookie::build((GRANT_SESSION_COOKIE, to_form_string(value)?))
		.path("/")
		.max_age(max_age)
		.same_site(SameSite::None)
		.secure(true)
		.http_only(true)
		.build()
		.encoded()
		.to_string();

	Ok(cookie)
}

fn grant_session_removal_cookie() -> String {
	Cookie::build((GRANT_SESSION_COOKIE, EMPTY))
		.path("/")
		.secure(true)
		.removal()
		.build()
		.to_string()
}

#[tracing::instrument(
	name = "sso_callback"
	level = "debug",
	skip_all,
	fields(
		%client,
		idp_id = ?body.body.idp_id,
		state = ?body.body.state,
	),
)]
pub(crate) async fn sso_callback_route(
	State(services): State<crate::State>,
	ClientIp(client): ClientIp,
	body: Ruma<sso_callback::unstable::Request>,
) -> Result<Response> {
	let sess_id = body
		.body
		.state
		.as_deref()
		.ok_or_else(|| err!(Request(Forbidden("Missing sess_id in callback."))))?;

	let code = body
		.body
		.code
		.as_deref()
		.ok_or_else(|| err!(Request(Forbidden("Missing code in callback."))))?;

	let session = services
		.oauth
		.sessions
		.get(sess_id)
		.map_err(|_| err!(Request(Forbidden("Invalid state in callback"))));

	let provider = services
		.oauth
		.providers
		.get(body.body.idp_id.as_str());

	let (provider, session) = try_join(provider, session).await.log_err()?;
	let idp_id = provider.id();
	let next_idp_id = chain_next_idp_id(&services, idp_id);

	if session.sess_id.as_deref() != Some(sess_id) {
		return Err!(Request(Unauthorized("Session ID {sess_id:?} not recognized.")));
	}

	if session.idp_id.as_deref() != Some(idp_id) {
		return Err!(Request(Unauthorized(
			"Identity Provider {idp_id:?} session not recognized."
		)));
	}

	if deadline_has_passed(session.authorize_expires_at) {
		return Err!(Request(Unauthorized("Authorization grant session has expired.")));
	}

	if provider.check_cookie || session.user_id.is_some() || next_idp_id.is_some() {
		validate_session_cookie(&body.cookie, &provider, &session, sess_id)?;
	}

	let raw_redirect_uri = session
		.redirect_uri
		.clone()
		.ok_or_else(|| err!(Request(InvalidParam("Missing redirect URL in session data"))))?;
	let redirect_url = parse_redirect_url(&raw_redirect_uri)?;

	let token_response = services
		.oauth
		.request_token((&provider, &session), code)
		.await?;

	let session = apply_token_response(session, token_response)?;

	let userinfo = services
		.oauth
		.request_userinfo((&provider, &session))
		.await
		.or_else(|error| {
			if provider.brand != "appleoidc" {
				return Err(error);
			}

			debug_warn!(
				?error,
				idp_id = provider.id(),
				"Failed to fetch Apple userinfo endpoint; falling back to id_token claims.",
			);

			native_apple::decode_userinfo_from_id_token(&session).map_err(|decode_error| {
				debug_warn!(
					?decode_error,
					idp_id = provider.id(),
					"Failed to decode Apple id_token fallback.",
				);
				error
			})
		})?;

	let (user_id, session) =
		complete_sso_session(&services, &provider, session, userinfo).await?;

	let chain_start_idp_id = session
		.chain_start_idp_id
		.as_deref()
		.unwrap_or(idp_id);
	let cookie = grant_session_removal_cookie().into();

	if redirect_url.scheme() == "uiaa" {
		return handle_uiaa(&services, &user_id, cookie, &redirect_url)
			.map_ok(|response| RumaResponse(response).into_response())
			.await;
	}

	if let Some(next_idp_id) = next_idp_id {
		let next = handle_sso_login(
			&services,
			&client,
			next_idp_id,
			Some(chain_start_idp_id.to_owned()),
			raw_redirect_uri,
			Some(user_id),
			None,
		)
		.await?;

		return Ok(RumaResponse(next).into_response());
	}

	let allowed = &services
		.config
		.authentication
		.oidc
		.registration_allowed_redirect_hosts;
	// Url::parse can collapse dot segments or rewrite backslashes. Use the
	// stored input to decide trust and the parsed URL only as the destination.
	let purpose = has_strict_http_redirect_path(&raw_redirect_uri)
		.then(|| internal_oidc_callback_purpose(&services, &redirect_url))
		.flatten()
		.or_else(|| {
			redirect_allowlisted(allowed, &raw_redirect_uri)
				.then_some(LoginTokenPurpose::ClientLogin)
		});

	if let Some(purpose) = purpose {
		let location = finalize_login_redirect(
			&services,
			redirect_url,
			&user_id,
			Some(chain_start_idp_id),
			purpose,
		);
		let response = SsoCallbackResponse { location, cookie: Some(cookie) };

		return Ok(RumaResponse(response).into_response());
	}

	confirm_login_redirect(
		&services,
		redirect_url,
		&user_id,
		&cookie,
		chain_start_idp_id,
		LoginTokenPurpose::ClientLogin,
	)
}

fn validate_session_cookie(
	cookies: &CookieJar,
	provider: &Provider,
	session: &Session,
	sess_id: &str,
) -> Result {
	let client_id = &provider.client_id;
	let cookie: GrantCookie<'_> = cookies
		.get(GRANT_SESSION_COOKIE)
		.map(Cookie::value)
		.map(from_form_str)
		.transpose()?
		.ok_or_else(|| err!(Request(Unauthorized("Missing cookie {GRANT_SESSION_COOKIE:?}"))))?;

	if cookie.client_id.as_ref() != client_id.as_str() {
		return Err!(Request(Unauthorized("Client ID {client_id:?} cookie mismatch.")));
	}

	if Some(cookie.nonce.as_ref()) != session.cookie_nonce.as_deref() {
		return Err!(Request(Unauthorized("Cookie nonce does not match session state.")));
	}

	if cookie.state.as_ref() != sess_id {
		return Err!(Request(Unauthorized("Session ID {sess_id:?} cookie mismatch.")));
	}

	Ok(())
}

fn apply_token_response(session: Session, token: TokenResponse) -> Result<Session> {
	let expires_at = token
		.expires_in
		.map(Duration::from_secs)
		.map(timepoint_from_now)
		.transpose()?;

	let refresh_token_expires_at = token
		.refresh_token_expires_in
		.map(Duration::from_secs)
		.map(timepoint_from_now)
		.transpose()?;

	Ok(Session {
		scope: token.scope,
		token_type: token.token_type,
		access_token: token.access_token,
		id_token: token.id_token,
		expires_at,
		refresh_token: token.refresh_token,
		refresh_token_expires_at,
		..session
	})
}

fn chain_next_idp_id(services: &Services, idp_id: &str) -> Option<String> {
	services
		.config
		.identity_provider
		.values()
		.filter(|idp| idp.default || services.config.authentication.login.single_sso)
		.skip_while(|idp| idp.id() != idp_id)
		.nth(1)
		.map(IdentityProvider::id)
		.map(ToOwned::to_owned)
}

fn finalize_login_redirect(
	services: &Services,
	redirect_url: Url,
	user_id: &UserId,
	provider_id: Option<&str>,
	purpose: LoginTokenPurpose,
) -> String {
	let login_token = utils::random_string(TOKEN_LENGTH);
	let _login_token_expires_in = services.users.create_login_token_with_provider(
		user_id,
		&login_token,
		provider_id,
		purpose,
	);

	append_login_token(redirect_url, &login_token)
}

fn append_login_token(mut redirect_url: Url, login_token: &str) -> String {
	redirect_url
		.query_pairs_mut()
		.append_pair("loginToken", login_token)
		.finish();

	redirect_url.into()
}

fn parse_redirect_url(raw: &str) -> Result<Url> {
	let redirect_url: Url = raw.parse().map_err(|e| {
		err!(Request(InvalidParam(debug_warn!(
			?e,
			redirect_url = ?raw,
			"Failed to parse redirect_url.",
		))))
	})?;

	validate_redirect_url(&redirect_url)?;

	Ok(redirect_url)
}

fn validate_redirect_url(redirect_url: &Url) -> Result {
	if !redirect_url.username().is_empty() || redirect_url.password().is_some() {
		return Err!(Request(InvalidParam("redirect_url must not contain userinfo.")));
	}

	if matches!(
		redirect_url.scheme(),
		"javascript" | "vbscript" | "data" | "blob" | "file" | "about"
	) {
		return Err!(Request(InvalidParam("Unsupported redirect_url scheme.")));
	}

	Ok(())
}

fn internal_oidc_callback_purpose(
	services: &Services,
	redirect_url: &Url,
) -> Option<LoginTokenPurpose> {
	services.oauth.get_server().ok()?;
	let client = services.config.well_known.client.as_ref()?;

	if !matches!(client.scheme(), "http" | "https")
		|| !client.username().is_empty()
		|| client.password().is_some()
		|| client.query().is_some()
		|| client.fragment().is_some()
		|| !is_strict_plain_path(client.path())
		|| client.origin() != redirect_url.origin()
		|| !redirect_url.username().is_empty()
		|| redirect_url.password().is_some()
		|| redirect_url.fragment().is_some()
		|| !is_strict_plain_path(redirect_url.path())
		|| redirect_url.path().contains("//")
		|| redirect_url
			.query_pairs()
			.any(|(k, _)| k.eq_ignore_ascii_case("loginToken"))
	{
		return None;
	}

	let base_path = client.path().trim_end_matches('/');
	match redirect_url.path().strip_prefix(base_path)? {
		| "/_tuwunel/oidc/_complete" => Some(LoginTokenPurpose::OidcAuthorize),
		| "/_tuwunel/oidc/account_callback" => Some(LoginTokenPurpose::OidcAccount),
		| "/_tuwunel/oidc/device_callback" => Some(LoginTokenPurpose::OidcDevice),
		| _ => None,
	}
}

fn confirm_login_redirect(
	services: &Services,
	redirect_url: Url,
	user_id: &UserId,
	cookie: &str,
	provider_id: &str,
	purpose: LoginTokenPurpose,
) -> Result<Response> {
	let user = escape_template_value(user_id.as_str());
	let login_target = display_login_target(redirect_url.clone());
	let target = escape_template_value(&login_target);
	let location =
		finalize_login_redirect(services, redirect_url, user_id, Some(provider_id), purpose);
	let location = escape_template_value(&location);
	let html = CONFIRM_HTML
		.replace("{user}", &user)
		.replace("{target}", &target)
		.replace("{location}", &location);

	let cookie = HeaderValue::from_str(cookie)?;
	let headers = [
		(SET_COOKIE, cookie),
		(CACHE_CONTROL, HeaderValue::from_static("no-store")),
		(REFERRER_POLICY, HeaderValue::from_static("no-referrer")),
		(
			CONTENT_SECURITY_POLICY,
			HeaderValue::from_static(
				"default-src 'none'; style-src 'self'; frame-ancestors 'none'; base-uri 'none'",
			),
		),
	];

	Ok((headers, Html(html)).into_response())
}

fn display_login_target(mut target: Url) -> String {
	target.set_query(None);
	target.set_fragment(None);
	target.into()
}

/// Refuse a listed address its provider says is unverified. Only the log names
/// the account: whoever set an unverified copy of the address does not learn it.
fn refuse_unverified<T>(user_id: &UserId) -> Result<T> {
	warn!(%user_id, "Refused an assigned sign-in: the provider says its address is unverified.");

	Err!(Request(Forbidden("The provider says this sign-in's address is unverified.")))
}

/// Refuse a listed address whose sign-in lacks a claim of the provider's
/// `assigned_accounts_claims`, as a personal account holding a work address
/// lacks the organization's `hd`. Only the log names the listed account, the
/// identity's subject and the account the identity is linked to, if any.
fn refuse_unclaimed<T>(user_id: &UserId, sub: &str, linked: Option<&UserId>) -> Result<T> {
	warn!(%user_id, %sub, ?linked, "Refused a sign-in lacking assigned_accounts_claims.");

	Err!(Request(Forbidden(
		"This sign-in lacks the claims this server requires for its address."
	)))
}

/// Refuse a sign-in that matched multiple pending associations. Only the log
/// names the candidate accounts; all of them have already been consumed.
fn refuse_ambiguous_association<T>(provider: &str, associated: &[OwnedUserId]) -> Result<T> {
	warn!(
		provider,
		?associated,
		"Multiple pending associations matched one sign-in; all were consumed."
	);

	Err!(Request(Forbidden(
		"Multiple pending associations matched this sign-in; ask an administrator to re-approve."
	)))
}

/// Map an authenticated SSO/OIDC identity onto a local account and return the
/// resulting user together with the committed session. Shared by the browser
/// SSO callback and the native Apple login endpoint.
async fn complete_sso_session(
	services: &Services,
	provider: &Provider,
	session: Session,
	userinfo: UserInfo,
) -> Result<(OwnedUserId, Session)> {
	let sess_id = session
		.sess_id
		.clone()
		.ok_or_else(|| err!(Request(InvalidParam("Missing SSO session id."))))?;

	let unique_id = unique_id_sub((provider, &userinfo.sub))?;
	let login_session = github_login_session(services, provider, &userinfo).await?;

	let complete_identity = async |old_user_id: Option<OwnedUserId>| {
		let old_user_id = old_user_id.or_else(|| login_session.as_ref()?.user_id.clone());
		let session = Session {
			user_info: Some(userinfo.clone()),
			..session
		};

		let (user_id, mut held, taken) = select_account(
			services,
			provider,
			&userinfo,
			&unique_id,
			session.user_id,
			old_user_id,
		)
		.boxed() // size firewall
		.await?;

		let session = Session {
			user_id: Some(user_id.clone()),
			..session
		};

		// An account already held here (assigned or claimed) is known to exist and
		// holds its password lock; a redundant `exists` read failing on a storage
		// error would enter `register_user` and deadlock on that lock.
		let created = held.is_none() && !services.users.exists(&user_id).await;
		let terms = if created {
			let origin = match provider.registration {
				| true => "sso",
				// Present in LDAP is an existing user to provision, not a new registration.
				| false if ldap_user_exists(services, &user_id).await => "ldap",
				| false =>
					return Err!(Request(Forbidden(
						"Registration from this provider is disabled"
					))),
			};

			register_user(services, provider, &session, &userinfo, &user_id, origin).await?
		} else {
			RegistrationTerms::default()
		};

		// An account a first sign-in takes by name is held from here until its link
		// is stored (creating it takes the same lock), so no assignment links it
		// meanwhile; one that got in first keeps it and this sign-in is refused. A
		// name chosen as free that someone else created since is not this one's.
		// Listed accounts are skipped by name already; the hold also covers one a
		// config reload lists after the name was chosen.
		if let Some(existed) = taken {
			if !existed && !created {
				return Err!(Request(UserInUse(warn!(
					"{user_id} was created after this sign-in chose it."
				))));
			}

			held = Some(
				services
					.users
					.hold_unlinked_account(&user_id)
					.await?,
			);
		}

		Ok((session, (user_id, held, terms)))
	};

	// An assigned account without a password becomes an SSO account in the
	// batch that links it, so no reader finds one without the other.
	let (session, (user_id, held, terms), old_sess_id) = services
		.oauth
		.sessions
		.commit_identity_session_with(&unique_id, complete_identity, |(user_id, held, _), txn| {
			if held.as_ref().is_some_and(at!(1)) {
				services
					.users
					.convert_assigned_account(txn, user_id);
			}
		})
		.await?;

	// The link is stored, so the account is released before the steps below
	// lock it.
	drop(held);

	if services
		.users
		.maybe_repair_legacy_sso_origin(&user_id)
		.await
	{
		info!("Repaired legacy SSO-origin metadata for {user_id}");
	}

	if let Some(old) = old_sess_id
		.as_deref()
		.filter(is_not_equal_to!(&sess_id))
		&& let Err(error) = services.oauth.sessions.delete(old).await
		&& !error.is_missing()
	{
		warn!(%old, %error, "previous OAuth session was kept");
	}

	// Deleting the login-keyed session leaves its index, which then resolves to
	// no session.
	if let Some(login_sess_id) = login_session.and_then(|session| session.sess_id)
		&& let Err(error) = services
			.oauth
			.sessions
			.delete(&login_sess_id)
			.await
		&& !error.is_missing()
	{
		warn!(%login_sess_id, %error, "login-keyed OAuth session was kept");
	}

	if services
		.users
		.maybe_reactivate_deactivated_sso(&user_id)
		.await?
	{
		info!("Reactivated deactivated SSO account {user_id}");
	}

	if !services.users.is_active_local(&user_id).await {
		return Err!(Request(UserDeactivated("This user has been deactivated.")));
	}

	services.users.locked_check(&user_id).await?;

	// The invite is used up only once the sign-in stands, so one that failed
	// before this can be tried again.
	if let Some(email) = &terms.invite {
		services
			.users
			.remove_registration_invite(email)
			.await;
	}

	// Joined only once the sign-in stands, and outside the identity's and the
	// account's locks, which slow joins would otherwise hold.
	join_registration_rooms(services, &user_id, &terms.rooms)
		.boxed() // size firewall
		.await;

	Ok((user_id, session))
}

/// Choose the local account for an authenticated SSO identity, consuming all
/// matching pending admin associations once.
async fn select_account(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
	unique_id: &str,
	carried_user_id: Option<OwnedUserId>,
	old_user_id: Option<OwnedUserId>,
) -> Result<(OwnedUserId, Option<SsoAssignment>, Option<bool>)> {
	// A listed address signs in only with the claims, whatever account it
	// would get: linked, carried, adopted or assigned.
	let assigned_user_id = match assigned_account(services, provider, userinfo) {
		| Some((user_id, false)) =>
			return refuse_unclaimed(&user_id, &userinfo.sub, old_user_id.as_deref()),
		| assigned => assigned.map(|(user_id, _)| user_id),
	};

	let associated = services
		.oauth
		.sessions
		.take_user_associations_pending(provider.id(), userinfo, provider.trusted);

	let unverified = userinfo.email_verified == Some(false);
	match (carried_user_id, old_user_id) {
		// A chained identity without a link of its own takes the carried
		// account, which a listed address must name, verified.
		| (Some(user_id), old_user_id) => match assigned_user_id {
			| Some(assigned) if old_user_id.is_none() && unverified =>
				refuse_unverified(&assigned),
			| Some(assigned) if old_user_id.is_none() && assigned != user_id =>
				Err!(Request(Forbidden(warn!(
					"This sign-in is assigned to {assigned}, not {user_id}, which it carries."
				)))),
			| _ => Ok((user_id, None, None)),
		},
		| (None, Some(user_id)) => {
			if associated.iter().any(|p| p != &user_id) {
				warn!(
					provider = provider.id(),
					%user_id,
					?associated,
					"Pending association was shadowed by an existing link and consumed."
				);
			}

			Ok((user_id, None, None))
		},
		| (None, None) => match assigned_user_id {
			| Some(user_id) if unverified => refuse_unverified(&user_id),
			| Some(user_id) => {
				let assignment = services
					.users
					.assign_sso_account(&user_id)
					.await?;

				info!(
					provider = provider.id(),
					sub = %userinfo.sub,
					%user_id,
					"Linking the assigned account."
				);
				Ok((user_id, Some(assignment), None))
			},
			| None => match associated.as_slice() {
				| [] => first_account(services, provider, userinfo, unique_id).await,
				| [user_id] => {
					debug_info!(
						provider = ?provider.id(),
						?user_id,
						?userinfo,
						"Matched pending association"
					);

					Ok((user_id.clone(), None, None))
				},
				| _ => refuse_ambiguous_association(provider.id(), &associated),
			},
		},
	}
}

/// What the registration rules a new account meets, and the registration
/// invite of its address, give it.
#[derive(Default)]
struct RegistrationTerms {
	/// The rules' rooms, then the invite's, in order and each once.
	rooms: Vec<OwnedRoomOrAliasId>,

	/// Whether any of the rules, or the invite, makes the account external.
	external: bool,

	/// The address whose invite was used, which the sign-in uses up.
	invite: Option<String>,
}

/// The terms of every registration rule of the provider a new account meets,
/// and of the registration invite of the address the provider vouches for.
/// The rules are read from the live config, so a reload applies to the next
/// sign-in; a provider a reload removed keeps the rules it was loaded with. A
/// provider with rules refuses an account that meets none and has no invite.
/// An invite that cannot be read fails the sign-in, so its terms are never
/// skipped.
async fn registration_terms(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Result<RegistrationTerms> {
	let email = userinfo
		.verified_email(provider.trusted)
		.and_then(|email| canonicalize_email(email).ok());

	let invite = match email {
		| Some(email) => services
			.users
			.registration_invite(&email)
			.await?
			.map(|invite| (email, invite)),
		| None => None,
	};

	let rules = services
		.oauth
		.providers
		.find_config(provider.id())
		.map_or(&provider.registration_rules, |config| &config.registration_rules);

	let met = rules
		.iter()
		.filter(|rule| userinfo.meets(&rule.claims, provider.trusted))
		.collect_vec();

	if !rules.is_empty() && met.is_empty() && invite.is_none() {
		info!(
			provider = provider.id(),
			sub = %userinfo.sub,
			"Refused a new account that meets no registration rule and has no invite."
		);

		return Err!(Request(Forbidden(
			"This sign-in may not create an account here; ask an administrator to invite you."
		)));
	}

	let (email, invite) = invite.unzip();
	let invited = invite.iter();

	Ok(RegistrationTerms {
		external: met.iter().any(|rule| rule.external)
			|| invited.clone().any(|invite| invite.external),
		rooms: met
			.into_iter()
			.flat_map(|rule| &rule.rooms)
			.chain(invited.flat_map(|invite| &invite.rooms))
			.cloned()
			.unique()
			.collect(),
		invite: email,
	})
}

/// Join a new account to the rooms of its registration rules and invite. A
/// failed join is logged and never fails the sign-in.
async fn join_registration_rooms(
	services: &Services,
	user_id: &UserId,
	rooms: &[OwnedRoomOrAliasId],
) {
	for room in rooms {
		match services
			.membership
			.join_with_invite(user_id, room)
			.await
		{
			| Ok(room_id) => info!(%user_id, %room_id, "Joined a registration room."),
			| Err(error) => warn!(%user_id, %room, %error, "Could not join a registration room."),
		}
	}
}

/// Find the session an earlier release keyed on the presented GitHub `login`.
///
/// GitHub releases a `login` for anyone to register after a rename or account
/// deletion, so the session is returned only when the avatar URL stored with
/// it, which GitHub serves under the account `id`, names the presented `id`.
async fn github_login_session(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Result<Option<Session>> {
	let Some(login) = userinfo
		.login
		.as_deref()
		.filter(|_| provider.brand == "github")
	else {
		return Ok(None);
	};

	let session = services
		.oauth
		.sessions
		.get_by_unique_id(&unique_id_iss_sub((GITHUB_LOGIN_ISSUER, login))?)
		.await
		.optional()?;

	Ok(session.filter(|session| github_account_id(session) == Some(userinfo.sub.as_str())))
}

/// The GitHub account `id` in the avatar URL stored with a session.
fn github_account_id(session: &Session) -> Option<&str> {
	session
		.user_info
		.as_ref()?
		.avatar_url
		.as_deref()?
		.strip_prefix("https://avatars.githubusercontent.com/u/")?
		.split('?')
		.next()
}

async fn handle_uiaa(
	services: &Services,
	user_id: &UserId,
	cookie: Cow<'static, str>,
	redirect_url: &Url,
) -> Result<sso_callback::unstable::Response> {
	let uiaa_session_id = redirect_url.path();

	// Find the UIAA session by its ID. SECURITY: Ensure the user authenticating via
	// SSO is the owner of the UIAA session
	let (user_id, device_id, mut uiaainfo) = services
		.uiaa
		.get_uiaa_session_by_session_id(uiaa_session_id)
		.await
		.filter(|(db_user_id, ..)| user_id.eq(db_user_id))
		.ok_or_else(|| err!(Request(Forbidden("UIAA session not found."))))?;

	// MSC4312 m.oauth flow → mark OAuth.
	let has_oauth_flow = uiaainfo
		.flows
		.iter()
		.any(|f| f.stages.contains(&AuthType::OAuth));

	// Mark the completed step based on the UIAA session's flow.
	if has_oauth_flow && !uiaainfo.completed.contains(&AuthType::OAuth) {
		// Grant 10-minute bypass for cross-signing key replacement (like Synapse).
		services
			.users
			.allow_cross_signing_replacement(&user_id);

		uiaainfo.completed.push(AuthType::OAuth);
	}

	// Legacy m.login.sso flow → mark Sso.
	let has_sso_flow = uiaainfo
		.flows
		.iter()
		.any(|f| f.stages.contains(&AuthType::Sso));

	if has_sso_flow && !uiaainfo.completed.contains(&AuthType::Sso) {
		uiaainfo.completed.push(AuthType::Sso);
	}

	services
		.uiaa
		.update_uiaa_session(&user_id, &device_id, uiaa_session_id, Some(&uiaainfo));

	// Redirect back to the fallback page to render the success HTML
	let location =
		format!("/_matrix/client/v3/auth/m.login.sso/fallback/web?session={uiaa_session_id}");

	Ok(sso_callback::unstable::Response { location, cookie: Some(cookie) })
}

async fn ldap_user_exists(services: &Services, user_id: &UserId) -> bool {
	cfg!(feature = "ldap")
		&& services.config.ldap.enable
		&& services
			.users
			.search_ldap(user_id)
			.await
			.log_err()
			.is_ok_and(|dns| !dns.is_empty())
}

/// Create the account a sign-in maps to, once the provider's registration
/// rules or a registration invite admit it, and return the terms they give it.
#[tracing::instrument(
	name = "register",
	level = INFO_SPAN_LEVEL,
	skip_all,
	fields(user_id, userinfo)
)]
async fn register_user(
	services: &Services,
	provider: &Provider,
	session: &Session,
	userinfo: &UserInfo,
	user_id: &UserId,
	origin: &str,
) -> Result<RegistrationTerms> {
	services.users.check_signup(user_id)?;

	let terms = registration_terms(services, provider, userinfo).await?;

	debug_info!(%user_id, external = terms.external, "Creating new user account...");

	// An external account is marked as it is created, before the session and
	// its login token are committed, so no session of one exists unmarked. A
	// refusal after this leaves the account, marked, without a link, as one
	// whose name was taken meanwhile is left.
	services
		.users
		.full_register(Register {
			user_id: Some(user_id),
			password: Some(PASSWORD_SENTINEL),
			origin: Some(origin),
			displayname: userinfo.name.as_deref(),
			grant_first_user_admin: true,
			external: terms.external,
			..Default::default()
		})
		.await?;

	if let Some(avatar_url) = userinfo
		.avatar_url
		.as_deref()
		.or(userinfo.picture.as_deref())
	{
		set_avatar(services, provider, session, userinfo, user_id, avatar_url)
			.await
			.ok();
	}

	if let Some(email) = userinfo.verified_email(provider.trusted) {
		bind_email(services, user_id, email)
			.await
			.inspect_err(|error| warn!(%user_id, %error, "Skipping registration email binding"))
			.ok();
	}

	let idp_id = provider.id();
	let idp_name = provider
		.name
		.as_deref()
		.unwrap_or(provider.brand.as_str());

	// log in conduit admin channel if a non-guest user registered
	let notice =
		format!("New user \"{user_id}\" registered on this server via {idp_name} ({idp_id})");

	info!("{notice}");
	services.admin.notify(&notice).await;

	Ok(terms)
}

#[tracing::instrument(level = "debug", skip_all, fields(user_id, avatar_url))]
async fn set_avatar(
	services: &Services,
	_provider: &Provider,
	_session: &Session,
	_userinfo: &UserInfo,
	user_id: &UserId,
	avatar_url: &str,
) -> Result {
	use reqwest::Response;

	let response = services
		.client
		.default
		.get(avatar_url)
		.send()
		.await
		.and_then(Response::error_for_status)?;

	let content_type = response
		.headers()
		.get(CONTENT_TYPE)
		.map(HeaderValue::to_str)
		.flat_ok()
		.map(ToOwned::to_owned);

	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &utils::random_string(MXC_LENGTH),
	};

	let content_disposition = make_content_disposition(None, content_type.as_deref(), None);
	let limit = services
		.server
		.config
		.network
		.http
		.max_response_size;

	let bytes = read_response_capped(response, limit).await?;
	services
		.media
		.create(&mxc, Some(user_id), Some(&content_disposition), content_type.as_deref(), &bytes)
		.await?;

	let mxc_uri: OwnedMxcUri = mxc.to_string().into();
	services
		.profile
		.set_avatar_url(user_id, Some(&mxc_uri), None)
		.await?;

	Ok(())
}

async fn bind_email(services: &Services, user_id: &UserId, email: &str) -> Result {
	let email = canonicalize_email(email)?;

	bind_new_account_email(services, user_id, &email).await
}

/// The account `assigned_accounts` gives the identity's email address, if any,
/// and whether the identity holds every claim of `assigned_accounts_claims`,
/// without which a listed address signs in to no account. An empty
/// `assigned_accounts_claims` always holds.
///
/// Both are read from the live configuration, so a reload applies to the next
/// sign-in. Addresses match ignoring ASCII case only.
fn assigned_account(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Option<(OwnedUserId, bool)> {
	let email = userinfo.email.as_deref()?;
	let config = services
		.oauth
		.providers
		.find_config(provider.id())
		.ok()?;

	let user_id = config
		.assigned_accounts
		.iter()
		.find(|(address, _)| address.eq_ignore_ascii_case(email))
		.map(|(_, user_id)| user_id.clone())?;

	let claims = &config.assigned_accounts_claims;

	Some((user_id, claims.is_empty() || userinfo.meets(claims, provider.trusted)))
}

/// Whether any provider's `assigned_accounts` lists the account, which is then
/// only for its listed address and never given to a sign-in by name.
fn listed(services: &Services, user_id: &UserId) -> bool {
	services
		.config
		.identity_provider
		.values()
		.flat_map(|provider| provider.assigned_accounts.values())
		.any(|listed| listed.as_str() == user_id.as_str())
}

/// The account of a first sign-in that no assignment or pending association
/// names: the one it claims, with its assignment, or else the one chosen by
/// name, with whether it existed then (see `decide_user_id`).
async fn first_account(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
	unique_id: &str,
) -> Result<(OwnedUserId, Option<SsoAssignment>, Option<bool>)> {
	let claimed = claimed_account(services, provider, userinfo)
		.boxed() // size firewall
		.await;

	if let Some((user_id, assignment)) = claimed {
		return Ok((user_id, Some(assignment), None));
	}

	let (user_id, takes) = decide_user_id(services, provider, userinfo, unique_id).await?;

	Ok((user_id, None, takes))
}

/// The account an appservice made ahead that this first sign-in claims, with
/// its assignment, when the provider's live `claim_accounts_of_appservice`
/// names the appservice recorded as registering it. The account is the one
/// named by the first claim of `userid_claims` the identity holds, lowercased
/// in ASCII only, so a non-ASCII lookalike of a name names no account. A
/// refusal is logged with its reason, and the sign-in then gets an account as
/// without the option.
async fn claimed_account(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
) -> Option<(OwnedUserId, SsoAssignment)> {
	let config = services
		.oauth
		.providers
		.find_config(provider.id())
		.ok()?;

	// All that the configuration says is read here, at one point and before
	// anything is awaited, so a reload meanwhile changes none of it. The names
	// are read from it too: the provider is as it was first used, with the
	// `userid_claims` it had then.
	let appservice = config.claim_accounts_of_appservice.clone()?;
	let choices = userid_choices(config, userinfo);
	let (claim, name) = choices
		.iter()
		.enumerate()
		.find_map(|(claim, name)| Some((claim, name.as_ref()?.to_ascii_lowercase())))?;

	let user_id = UserId::parse_with_server_name(&name, services.globals.server_name())
		.ok()
		.filter(|user_id| user_id.validate_strict().is_ok())?;
	let claims = &config.assigned_accounts_claims;
	let unclaimed = !claims.is_empty() && !userinfo.meets(claims, config.trusted);
	let reserved = listed(services, &user_id);
	let forbidden = &services.config.registration.forbidden_usernames;
	let forbidden = forbidden.is_match(user_id.localpart());

	if !services.users.exists(&user_id).await {
		return None;
	}

	// The address is the last choice. One that names the account must be
	// verified; any other name still fails on an address said to be unverified.
	let by_address = claim == choices.len().saturating_sub(1);
	let verified = userinfo.email_verified.unwrap_or(!by_address);

	// Every appservice is loaded before any is asked about.
	services.appservice.loaded().await;

	// Only the record says who made the account: one without a password that
	// anything else made, as a registration may, has none. The appservice must
	// still be registered for the name. A name in any appservice's exclusive
	// namespace is never claimed, as a sign-in never names a new account there:
	// such accounts are the appservice's ghosts. All are read, and the
	// appservices released, before the account is held: registering an
	// appservice holds them while it takes its own user's lock.
	let recorded = services
		.users
		.registering_appservice(&user_id)
		.await;

	let (made, owned, exclusive) = {
		let appservices = services.appservice.read().await;
		let made = recorded.as_deref() == Some(appservice.as_str())
			&& appservices
				.get(&appservice)
				.is_some_and(|info| info.is_user_match(&user_id));

		(
			made,
			appservices
				.values()
				.any(|info| info.sender == user_id),
			appservices
				.values()
				.any(|info| info.is_exclusive_user_match(&user_id)),
		)
	};

	// The account's own checks, and its password lock, which a claim holds
	// until its link is stored; the admin and lock reads below are made under
	// it.
	let assignment = services.users.sso_assignment(&user_id).await;

	let refusals = [
		(reserved, "is listed in an assigned_accounts"),
		(unclaimed, "is claimed without the assigned_accounts_claims"),
		(!verified, "is claimed by an address not known to be verified"),
		(!made, "the appservice did not register, or no longer has in its namespace"),
		(owned, "is an appservice's own user"),
		(exclusive, "is in an appservice's exclusive namespace"),
		(forbidden, "has a forbidden name"),
		(services.admin.user_is_admin(&user_id).await, "is a server admin"),
		(services.users.is_locked(&user_id).await, "is locked"),
	];

	let refusal = refusals
		.into_iter()
		.find_map(|(refused, reason)| refused.then_some(reason));

	let assignment = match (refusal, assignment) {
		| (Some(reason), _) => Err(reason),
		| (None, Ok((_, false))) => Err("has a password or another sign-in system's marker"),
		| (None, assignment) => assignment,
	};

	match assignment {
		| Ok(assignment) => {
			info!(provider = provider.id(), %user_id, "Claiming the account made ahead.");
			Some((user_id, assignment))
		},
		| Err(reason) => {
			warn!(%user_id, "Refused a sign-in's claim of the account, which {reason}.");
			None
		},
	}
}

/// The claims that may name the identity's account, in the order they are
/// tried, as the provider's `userid_claims` allow them; the address's local
/// part is the last.
fn userid_choices<'a>(provider: &Provider, userinfo: &'a UserInfo) -> [Option<&'a str>; 6] {
	let explicit = |claim: &str| provider.userid_claims.contains(claim);

	let allowed = |claim: &str| provider.userid_claims.is_empty() || explicit(claim);

	[
		explicit("sub").then_some(userinfo.sub.as_str()),
		userinfo
			.preferred_username
			.as_deref()
			.filter(|_| allowed("preferred_username")),
		userinfo
			.username
			.as_deref()
			.filter(|_| allowed("username")),
		userinfo
			.nickname
			.as_deref()
			.filter(|_| allowed("nickname")),
		userinfo
			.login
			.as_deref()
			.filter(|_| allowed("login")),
		userinfo
			.email
			.as_deref()
			.and_then(|email| email.split_once('@'))
			.map(at!(0))
			.filter(|_| allowed("email")),
	]
}

/// Returns the user ID, and, for an account taken by name, whether it existed
/// then: the sign-in holds such an account until its link is stored. None when
/// the provider is trusted (it may take linked accounts).
#[tracing::instrument(
	level = "debug",
	ret(level = "debug")
	skip_all,
	fields(user),
)]
async fn decide_user_id(
	services: &Services,
	provider: &Provider,
	userinfo: &UserInfo,
	unique_id: &str,
) -> Result<(OwnedUserId, Option<bool>)> {
	let hold = !provider.trusted;
	let choices = userid_choices(provider, userinfo)
		.into_iter()
		.flatten()
		.map(str::to_lowercase);

	// A listed account is only for its listed address, never for a name.
	for choice in choices {
		if let Some((user_id, existed)) = try_user_id(services, provider, &choice, false).await
			&& !listed(services, &user_id)
		{
			return Ok((user_id, hold.then_some(existed)));
		}
	}

	let localpart = fallback_localpart(unique_id);
	if let Some((user_id, existed)) = try_user_id(services, provider, &localpart, true).await
		&& !listed(services, &user_id)
	{
		return Ok((user_id, hold.then_some(existed)));
	}

	Err!(Request(UserInUse("User ID is not available.")))
}

#[tracing::instrument(level = "debug", skip_all, fields(username))]
async fn try_user_id(
	services: &Services,
	provider: &Provider,
	username: &str,
	unique_id: bool,
) -> Option<(OwnedUserId, bool)> {
	let user_id = services
		.oauth
		.candidate_user_id(username)
		.await
		.inspect_err(|e| debug_warn!(?username, error = %e, "Unavailable username."))
		.ok()?;

	services.users.check_signup(&user_id).ok()?;

	let existed = services.users.exists(&user_id).await;
	if existed {
		if provider.trusted {
			info!(
				?username,
				provider = ?provider.brand,
				"Authorizing trusted provider access to existing account."
			);

			return Some((user_id, existed));
		}

		if services
			.users
			.origin(&user_id)
			.await
			.ok()
			.is_none_or(|origin| origin != "sso")
		{
			debug_warn!(?username, "Existing username has non-sso origin.");
			return None;
		}

		if !unique_id {
			debug_warn!(?username, "Username exists.");
			return None;
		}

		// Only an identity without an account reaches its fallback, so an account
		// linked to any identity belongs to another one. An unreadable link counts.
		if services
			.oauth
			.sessions
			.get_sess_id_by_user(&user_id)
			.ready_any(|sess_id| match sess_id {
				| Ok(_) => true,
				| Err(e) if e.is_missing() => false,
				| Err(e) => {
					warn!(?username, error = %e, "Unreadable identity links.");
					true
				},
			})
			.await
		{
			debug_warn!(?username, "Existing username is linked to another identity.");
			return None;
		}
	} else {
		if unique_id && !provider.unique_id_fallbacks {
			debug_warn!(
				?username,
				provider = ?provider.brand,
				"Unique ID fallbacks disabled.",
			);

			return None;
		}

		// Keep the candidate on other errors because account creation retries the gate.
		if services
			.users
			.check_creation(&user_id)
			.await
			.is_err_and(|error| error.kind() == ErrorKind::UserInUse)
		{
			return None;
		}
	}

	Some((user_id, existed))
}

#[cfg(test)]
mod tests {
	use reqwest::header::{COOKIE, HeaderMap};
	use serde_json::json;

	use super::*;

	const STATE: &str = "sess";
	const NONCE: &str = "nonce";

	#[test]
	fn github_account_id_reads_the_stored_avatar_url() {
		let session = |avatar_url: &str| Session {
			user_info: Some(UserInfo {
				sub: "alice".to_owned(),
				avatar_url: Some(avatar_url.to_owned()),
				..Default::default()
			}),
			..Default::default()
		};

		let owner = session("https://avatars.githubusercontent.com/u/583231?v=4");
		let unrelated = session("https://example.com/u/583231?v=4");

		assert_eq!(github_account_id(&owner), Some("583231"), "GitHub avatar names the id");
		assert_eq!(github_account_id(&unrelated), None, "other hosts name no GitHub id");
		assert_eq!(github_account_id(&Session::default()), None, "no avatar names no id");
	}

	#[test]
	fn grant_session_cookie_is_host_prefixed() {
		let provider = authentik_provider();
		let grant = grant_cookie(&provider, "https://client.example/return");
		let set_cookie = grant_session_cookie(&grant, &provider).expect("grant session cookie");
		let set = Cookie::parse_encoded(set_cookie.as_str()).expect("valid set cookie");

		assert_eq!(set.name(), "__Host-tuwunel_grant_session");
		assert_eq!((set.path(), set.domain()), (Some("/"), None));
		assert_eq!(
			(set.secure(), set.http_only(), set.same_site()),
			(Some(true), Some(true), Some(SameSite::None))
		);
		assert_eq!(set.max_age(), Duration::from_mins(5).try_into().ok());
	}

	#[test]
	fn grant_session_removal_cookie_matches_the_set_cookie() {
		let provider = authentik_provider();
		let grant = grant_cookie(&provider, "https://client.example/return");
		let set_cookie = grant_session_cookie(&grant, &provider).expect("grant session cookie");
		let set = Cookie::parse_encoded(set_cookie.as_str()).expect("valid set cookie");
		let removal = grant_session_removal_cookie();
		let removal = Cookie::parse(removal.as_str()).expect("valid removal cookie");

		assert_eq!(
			(removal.name(), removal.path(), removal.domain()),
			(set.name(), set.path(), set.domain())
		);
		assert_eq!(removal.secure(), Some(true), "a __Host- cookie is only set when Secure");
		assert_eq!(removal.value(), EMPTY);
		assert_eq!(removal.max_age(), Duration::ZERO.try_into().ok());
	}

	#[test]
	fn grant_session_cookie_without_the_prefix_is_refused() {
		let provider = authentik_provider();
		let grant = grant_cookie(&provider, "https://client.example/return");
		let session = Session {
			cookie_nonce: Some(NONCE.to_owned()),
			..Default::default()
		};

		let value =
			Cookie::new("tuwunel_grant_session", to_form_string(&grant).expect("serialize"));
		let header = HeaderValue::from_str(&value.encoded().to_string()).expect("valid header");
		let cookies = CookieJar::from_headers(&HeaderMap::from_iter([(COOKIE, header)]));

		let error = validate_session_cookie(&cookies, &provider, &session, STATE)
			.expect_err("an unprefixed grant cookie is refused");

		assert!(error.to_string().contains("Missing cookie"), "unexpected error: {error}");
	}

	fn authentik_provider() -> Provider {
		serde_json::from_value(json!({
			"brand": "authentik",
			"client_id": "tuwunel_abc",
			"callback_url": "https://matrix.example/_tuwunel/sso/callback/tuwunel_abc",
		}))
		.expect("valid provider")
	}

	fn grant_cookie<'a>(provider: &'a Provider, redirect_uri: &'a str) -> GrantCookie<'a> {
		GrantCookie {
			client_id: provider.client_id.as_str().into(),
			state: STATE.into(),
			nonce: NONCE.into(),
			redirect_uri: redirect_uri.into(),
		}
	}

	#[test]
	fn grant_session_cookie_survives_a_redirect_url_repeating_its_keys() {
		let redirect_uri = "https://client.example/return?next=%2Froom%2B1&state=abc&client_id=x&nonce=y&redirect_uri=z";
		let provider = authentik_provider();
		let grant = grant_cookie(&provider, redirect_uri);
		let session = Session {
			cookie_nonce: Some(NONCE.to_owned()),
			..Default::default()
		};

		let set_cookie = grant_session_cookie(&grant, &provider).expect("grant session cookie");
		let (pair, _) = set_cookie
			.split_once(';')
			.expect("cookie attributes");

		let header = HeaderValue::from_str(pair).expect("valid header value");
		let cookies = CookieJar::from_headers(&HeaderMap::from_iter([(COOKIE, header)]));

		let expected = to_form_string(&grant).expect("serialize");
		let echoed = cookies
			.get(GRANT_SESSION_COOKIE)
			.map(Cookie::value);

		assert_eq!(echoed, Some(expected.as_str()));

		validate_session_cookie(&cookies, &provider, &session, STATE).expect("cookie validates");
	}

	/// The Apple id_token userinfo fallback decodes claims from
	/// `Session::id_token`, so the token response's id_token must be persisted
	/// on the session before `request_userinfo` runs.
	#[test]
	fn apply_token_response_persists_id_token_for_userinfo_fallback() {
		let token = TokenResponse {
			token_type: Some("Bearer".to_owned()),
			access_token: Some("access-token".to_owned()),
			expires_in: Some(3600),
			refresh_token: Some("refresh-token".to_owned()),
			refresh_token_expires_in: Some(86400),
			scope: Some("openid email".to_owned()),
			id_token: Some("header.payload.signature".to_owned()),
		};

		let session =
			apply_token_response(Session::default(), token).expect("token response applies");

		assert_eq!(
			session.id_token.as_deref(),
			Some("header.payload.signature"),
			"id_token must be persisted for the Apple userinfo fallback",
		);
		assert_eq!(session.access_token.as_deref(), Some("access-token"));
		assert_eq!(session.refresh_token.as_deref(), Some("refresh-token"));
		assert!(session.expires_at.is_some());
		assert!(session.refresh_token_expires_at.is_some());
	}

	/// A token response without an id_token (plain OAuth2 provider) must not
	/// invent one.
	#[test]
	fn apply_token_response_leaves_id_token_empty_when_absent() {
		let token: TokenResponse = serde_json::from_value(serde_json::json!({
			"access_token": "access-123",
		}))
		.expect("valid token response");

		let session =
			apply_token_response(Session::default(), token).expect("session updates apply");

		assert_eq!(session.id_token, None);
	}
}
