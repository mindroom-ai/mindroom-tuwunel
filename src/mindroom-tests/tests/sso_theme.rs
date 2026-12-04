#[cfg(test)]
mod tests {
	use std::{io, net::TcpListener, time::Duration};

	use serde_json::{json, value::to_raw_value};
	use tokio::{
		net::TcpStream,
		time::{sleep, timeout},
	};
	use tuwunel::{Args, Runtime, Server, async_run, async_start, async_stop};
	use tuwunel_core::{
		Result,
		http::{HeaderMap, StatusCode, header},
		ruma::{
			api::client::uiaa::{AuthFlow, AuthType, UiaaInfo},
			device_id, user_id,
		},
	};
	use tuwunel_service::Services;

	#[test]
	fn serves_mindroom_auth_theme() -> Result {
		let listener = TcpListener::bind(("127.0.0.1", 0))?;
		let address = listener.local_addr()?;
		let args = Args::default_test(&["mindroom_sso_theme", "fresh", "cleanup"])
			.with_loopback_listener(address.port())
			.with_option("listening=true");
		let runtime = Runtime::new(Some(&args))?;
		let server = Server::new(Some(&args), Some(&runtime))?;

		// The bare API router omits the production HTML security header layer.
		runtime.block_on(async {
			let services = async_start(&server).await?;
			drop(listener);

			let exercise = async {
				let outcome = async {
					timeout(Duration::from_secs(10), async {
						while TcpStream::connect(address).await.is_err() {
							sleep(Duration::from_millis(20)).await;
						}
					})
					.await
					.map_err(|_| {
						io::Error::new(
							io::ErrorKind::TimedOut,
							"server listener did not become ready",
						)
					})?;
					assert_theme(&services, &format!("http://{address}")).await
				}
				.await;
				let shutdown = server.server.shutdown();
				outcome.and(shutdown)
			};
			let (running, outcome) = tokio::join!(async_run(&server), exercise);

			drop(services);
			async_stop(&server)
				.await
				.and(running)
				.and(outcome)
		})
	}

	async fn assert_theme(services: &Services, base: &str) -> Result {
		let get =
			async |path: &str, content_type: &str| get(services, base, path, content_type).await;
		let (_, sso) = get("/_tuwunel/sso/sso.css", "text/css").await?;
		let (_, account) = get("/_tuwunel/oidc/account.css", "text/css").await?;
		assert!(
			account.contains(r#"background: url("/_tuwunel/oidc/logo.svg")"#),
			"account stylesheet should load the same-origin mark",
		);
		for (name, css) in [("SSO", sso), ("account", account)] {
			for token in [
				"#694CCD",
				"#9B85F0",
				"prefers-color-scheme: dark",
				"background: var(--mr-bg);",
				"background: var(--mr-surface);",
				"color: var(--mr-primary);",
			] {
				assert!(css.contains(token), "{name} stylesheet is missing {token}");
			}
			for typo in [". actions", "danger: hover", "# b71c1c"] {
				assert!(!css.contains(typo), "{name} stylesheet contains {typo}");
			}
		}

		let (sso_headers, sso_logo) = get("/_tuwunel/sso/logo.svg", "image/svg+xml").await?;
		let (account_headers, account_logo) =
			get("/_tuwunel/oidc/logo.svg", "image/svg+xml").await?;
		assert!(sso_logo.as_bytes() == account_logo.as_bytes(), "logo bytes differ");
		assert!(
			sso_logo.contains(r#"<title id="title">MindRoom illuminated glass M</title>"#),
			"expected the canonical MindRoom mark",
		);
		for headers in [sso_headers, account_headers] {
			assert_eq!(
				headers[header::CACHE_CONTROL],
				"public, max-age=86400",
				"logo should be cacheable for one day",
			);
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
		let path = format!("/_matrix/client/v3/auth/m.login.sso/fallback/web?session={session}");

		services
			.uiaa
			.update_uiaa_session(user, device, session, Some(&uiaa));
		let (headers, required) = get(&path, "text/html").await?;
		assert_fallback_html(&headers, &required, "Authentication Required");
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
		let (headers, complete) = get(&path, "text/html").await?;
		assert_fallback_html(&headers, &complete, "Authentication Complete");
		assert!(
			complete.contains(r#"<script src="/_tuwunel/sso/complete.js"></script>"#),
			"complete page should load its same-origin script",
		);
		assert_eq!(complete.matches("<script").count(), 1, "unexpected scripts");

		Ok(())
	}

	fn assert_fallback_html(headers: &HeaderMap, html: &str, title: &str) {
		let csp = headers[header::CONTENT_SECURITY_POLICY]
			.to_str()
			.expect("valid CSP header");
		assert!(
			csp.split(';')
				.any(|directive| directive.trim() == "img-src 'self'"),
			"{title} blocks the logo: {csp}"
		);
		assert!(html.contains(&format!("<title>{title} · MindRoom</title>")), "wrong title");
		assert!(html.contains(r#"<span class="brand-name">MindRoom</span>"#), "missing brand");
		assert!(html.contains(r#"src="/_tuwunel/sso/logo.svg""#), "missing same-origin logo");
		assert!(!html.contains(concat!("M2.25", " 14.5")), "unexpected wireframe logo");
		assert!(!html.contains('💕'), "unexpected legacy emoji");
		assert!(!html.contains("style="), "inline styles are not CSP-safe");
		assert!(
			html.contains(r#"<link rel="stylesheet" href="/_tuwunel/sso/sso.css">"#),
			"missing same-origin stylesheet",
		);
	}

	async fn get(
		services: &Services,
		base: &str,
		path: &str,
		content_type: &str,
	) -> Result<(HeaderMap, String)> {
		let response = services
			.client
			.clients
			.default
			.get(format!("{base}{path}"))
			.send()
			.await?;
		assert_eq!(response.status(), StatusCode::OK, "GET {path}");
		let headers = response.headers().clone();
		let actual_type = headers
			.get(header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.and_then(|value| value.split(';').next());
		assert_eq!(actual_type, Some(content_type), "GET {path}");
		let bytes = response.bytes().await?;
		Ok((headers, std::str::from_utf8(&bytes)?.to_owned()))
	}
}
