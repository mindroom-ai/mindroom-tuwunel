mod args;
pub(crate) mod auth;
mod body;
mod client_ip;
mod handler;
pub mod html;
mod proxy;
mod request;
mod response;
pub mod state;

pub use client_ip::{ConfiguredIpSource, TrustedPeerSubnets};

#[cfg(feature = "jwt_login")]
pub use self::auth::jwt::validate_user;
pub use self::{
	args::{Args as Ruma, ArgsAdmin as RumaAdmin, MasAuthenticated, check_anonymous_json_tokens},
	auth::{admin::require_admin, auth_uiaa},
	body::{
		AnonymousBody, anonymous_body, anonymous_body_with_error, read_anonymous_body,
		read_authenticated_body,
	},
	client_ip::{ClientIp, RateLimitIp},
	handler::{RouterExt, RumaHandler},
	html::ACCOUNT_HEAD,
	proxy::proxy,
	response::RumaResponse,
	state::State,
};
