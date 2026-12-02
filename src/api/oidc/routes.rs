use axum::{
	Router,
	middleware::from_fn_with_state,
	routing::{get, post},
};
use tuwunel_api::router::{State, anonymous_body_middleware};

// Aliased to keep the subsystem visible where the sibling routes stay qualified.
use crate::{
	self as oidc, complete_route as oidc_complete, post_complete_route as oidc_post_complete,
};

/// Builds the OpenID Connect endpoint routes.
///
/// Public form and JSON POST routes use anonymous body admission.
pub fn build(state: State) -> Router<State> {
	let admit = from_fn_with_state(state, anonymous_body_middleware);

	// OIDC server endpoints (next-gen auth, MSC2965/2964/2966/2967)
	Router::new()
		.route(
			"/_tuwunel/oidc/registration",
			post(oidc::registration_route).route_layer(admit.clone()),
		)
		.route("/_tuwunel/oidc/authorize", get(oidc::authorize_route))
		.route(
			"/_tuwunel/oidc/_complete",
			get(oidc_complete).merge(post(oidc_post_complete).route_layer(admit.clone())),
		)
		.route(
			"/_tuwunel/oidc/native",
			get(oidc::native_get_route)
				.merge(post(oidc::native_submit_route).route_layer(admit.clone())),
		)
		.route("/_tuwunel/oidc/token", post(oidc::token_route).route_layer(admit.clone()))
		.route(
			"/_tuwunel/oidc/device_authorization",
			post(oidc::device_authorization_route).route_layer(admit.clone()),
		)
		.route("/_tuwunel/oidc/device", get(oidc::get_device_route))
		.route(
			"/_tuwunel/oidc/device_callback",
			get(oidc::get_device_callback_route)
				.merge(post(oidc::post_device_callback_route).route_layer(admit.clone())),
		)
		.route("/_tuwunel/oidc/revoke", post(oidc::revoke_route).route_layer(admit.clone()))
		.route("/_tuwunel/oidc/jwks", get(oidc::jwks_route))
		.route("/_tuwunel/oidc/userinfo", get(oidc::userinfo_route).post(oidc::userinfo_route))
		.route("/_tuwunel/oidc/account.js", get(oidc::account_js_route))
		.route("/_tuwunel/oidc/account.css", get(oidc::account_css_route))
		.route(
			"/_tuwunel/oidc/account_callback",
			get(oidc::get_account_callback_route)
				.merge(post(oidc::post_account_callback_route).route_layer(admit)),
		)
		.route("/_tuwunel/oidc/account", get(oidc::get_account_route))
		.route("/_matrix/client/v1/auth_metadata", get(oidc::openid_configuration_route))
		.route(
			"/_matrix/client/unstable/org.matrix.msc2965/auth_issuer",
			get(oidc::auth_issuer_route),
		)
		.route(
			"/_matrix/client/unstable/org.matrix.msc2965/auth_metadata",
			get(oidc::openid_configuration_route),
		)
		.route("/.well-known/openid-configuration", get(oidc::openid_configuration_route))
}
