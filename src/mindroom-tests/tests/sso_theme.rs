mod support;

#[cfg(test)]
mod tests {
	use axum::{Router, body::Body};
	use serde_json::{json, value::to_raw_value};
	use tower::ServiceExt;
	use tuwunel_core::{
		Result,
		http::{Request, StatusCode, header},
		ruma::{
			api::client::uiaa::{AuthFlow, AuthType, UiaaInfo},
			device_id, user_id,
		},
	};

	use super::support::{Harness, api_router};

	#[test]
	fn serves_mindroom_auth_theme() -> Result {
		let harness = Harness::new("mindroom_sso_theme", [])?;

		harness.with_services(async |services| {
			let (state, _guard) = tuwunel_api::router::state::create(services.clone());
			let router = api_router(&services.server).with_state(state);

			let sso = get(&router, "/_tuwunel/sso/sso.css", "text/css").await?;
			let account = get(&router, "/_tuwunel/oidc/account.css", "text/css").await?;
			for (name, css) in [("SSO", sso), ("account", account)] {
				for token in ["#694CCD", "#9B85F0", "prefers-color-scheme: dark"] {
					assert!(css.contains(token), "{name} stylesheet is missing {token}");
				}
				for typo in [". actions", "danger: hover", "# b71c1c"] {
					assert!(!css.contains(typo), "{name} stylesheet contains {typo}");
				}
			}

			let session = "example-auth-session";
			let provider = "example-idp";
			let user = user_id!("@alice:localhost");
			let device = device_id!("ALICEDEVICE");
			let mut uiaa = UiaaInfo {
				session: Some(session.to_owned()),
				flows: vec![AuthFlow { stages: vec![AuthType::Sso] }],
				params: Some(to_raw_value(&json!({
					"m.login.sso": {"identity_providers": [{"id": provider}]},
				}))?),
				..Default::default()
			};
			let path =
				format!("/_matrix/client/v3/auth/m.login.sso/fallback/web?session={session}");

			services
				.uiaa
				.update_uiaa_session(user, device, session, Some(&uiaa));
			let required = get(&router, &path, "text/html").await?;
			assert_fallback_html(&required, "Authentication Required");
			assert!(
				required.contains(&format!(
					r#"href="/_matrix/client/v3/login/sso/redirect/{provider}?redirectUrl=uiaa:{session}""#,
				)),
				"required page should link to its session's provider",
			);
			assert!(!required.contains("<script"), "required page should not load scripts");

			uiaa.completed.push(AuthType::Sso);
			services
				.uiaa
				.update_uiaa_session(user, device, session, Some(&uiaa));
			let complete = get(&router, &path, "text/html").await?;
			assert_fallback_html(&complete, "Authentication Complete");
			assert!(
				complete.contains(r#"<script src="/_tuwunel/sso/complete.js"></script>"#),
				"complete page should load its same-origin script",
			);
			assert_eq!(complete.matches("<script").count(), 1, "unexpected scripts");

			Ok(())
		})
	}

	fn assert_fallback_html(html: &str, title: &str) {
		assert!(html.contains(&format!("<title>{title} · MindRoom</title>")), "wrong title");
		assert!(html.contains(r#"<span class="brand-name">MindRoom</span>"#), "missing brand");
		assert!(!html.contains('💕'), "unexpected legacy emoji");
		assert!(!html.contains("style="), "inline styles are not CSP-safe");
		assert!(
			html.contains(r#"<link rel="stylesheet" href="/_tuwunel/sso/sso.css">"#),
			"missing same-origin stylesheet",
		);
	}

	async fn get(router: &Router, path: &str, content_type: &str) -> Result<String> {
		let request = Request::builder()
			.method("GET")
			.uri(path)
			.header("X-Forwarded-For", "127.0.0.1")
			.body(Body::empty())
			.expect("valid request");
		let response = router
			.clone()
			.oneshot(request)
			.await
			.expect("router response");
		assert_eq!(response.status(), StatusCode::OK, "GET {path}");
		let actual_type = response
			.headers()
			.get(header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.split(';').next());
		assert_eq!(actual_type, Some(content_type), "GET {path}");
		let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
			.await
			.expect("readable response body");
		Ok(std::str::from_utf8(&bytes)?.to_owned())
	}
}
