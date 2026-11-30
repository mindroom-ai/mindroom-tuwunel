//! Redirect allowlist parsing and matching.

use std::net::{Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

use super::{is_loopback, is_strict_plain_path};

/// Whether a redirect URI matches a bare host, private-use scheme, or scoped URL.
///
/// A bare host allows HTTPS and loopback HTTP on any port. A private-use scheme
/// ends with `:` and only matches hostless, authority-less URIs. Scoped URLs
/// also match scheme and port and require an exact path or a terminal `/*` prefix.
#[must_use]
pub fn redirect_allowlisted(allowed: &[String], uri: &str) -> bool {
	let Ok(url) = Url::parse(uri) else {
		return false;
	};

	if !url.username().is_empty() || url.password().is_some() {
		return false;
	}

	allowed
		.iter()
		.any(|entry| match RedirectRule::parse(entry) {
			| Some(RedirectRule::Host(entry)) => host_rule_matches(entry, &url),
			| Some(RedirectRule::Scheme(scheme)) =>
				!url.has_authority() && scheme.eq_ignore_ascii_case(url.scheme()),
			| Some(RedirectRule::Path(rule, any_port)) =>
				redirect_origin_matches(&rule, &url, any_port)
					&& has_strict_http_redirect_path(uri)
					&& is_strict_plain_path(url.path())
					&& rule.path().strip_suffix('*').map_or_else(
						|| url.path() == rule.path(),
						|prefix| url.path().starts_with(prefix),
					),
			| None => false,
		})
}

/// Whether an allowlist entry can match any redirect.
#[must_use]
pub fn valid_redirect_allowlist_entry(entry: &str) -> bool {
	RedirectRule::parse(entry).is_some()
}

/// Whether this rule allows every path on the given web origin.
#[must_use]
pub fn redirect_allowlist_entry_covers_origin(entry: &str, client: &Url) -> bool {
	RedirectRule::parse(entry).is_some_and(|rule| rule.covers_origin(client))
}

pub(crate) enum RedirectRule<'a> {
	Host(&'a str),
	Scheme(&'a str),
	// True for loopback HTTP rules that permit an ephemeral port.
	Path(Url, bool),
}

impl<'a> RedirectRule<'a> {
	pub(crate) fn parse(entry: &'a str) -> Option<Self> {
		if let Some((authority, path)) = raw_http_authority_and_path(entry) {
			let plain = path.strip_suffix("/*").unwrap_or(path);
			if !path.starts_with('/') || plain.contains('*') || !is_strict_plain_path(plain) {
				return None;
			}

			let url = Url::parse(entry).ok()?;
			if !redirect_web_transport(&url)
				|| url.query().is_some()
				|| url.fragment().is_some()
				|| url.path() != path
				|| authority.ends_with(':')
			{
				return None;
			}

			// Url parsing drops an explicitly specified default port; use the authority.
			let has_port = !authority.ends_with(']') && authority.contains(':');
			let any_port = url.scheme() == "http" && !has_port;
			return Some(Self::Path(url, any_port));
		}

		if entry.parse::<Ipv6Addr>().is_ok() {
			return Some(Self::Host(entry));
		}

		if let Some(scheme) = entry.strip_suffix(':') {
			let mut bytes = scheme.bytes();
			return (scheme.contains('.')
				&& bytes
					.next()
					.is_some_and(|b| b.is_ascii_alphabetic())
				&& bytes.all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)))
			.then_some(Self::Scheme(scheme));
		}

		let host = Host::parse(entry).ok()?;
		(!entry.contains('*') && host_entry_matches(entry, &host)).then_some(Self::Host(entry))
	}

	pub(crate) fn covers_origin(self, client: &Url) -> bool {
		match self {
			| Self::Host(entry) => host_rule_matches(entry, client),
			| Self::Path(rule, any_port) =>
				rule.path() == "/*" && redirect_origin_matches(&rule, client, any_port),
			| Self::Scheme(_) => false,
		}
	}
}

fn host_rule_matches(entry: &str, client: &Url) -> bool {
	redirect_web_transport(client)
		&& client
			.host()
			.is_some_and(|host| host_entry_matches(entry, &host))
}

fn redirect_web_transport(url: &Url) -> bool {
	url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url))
}

fn redirect_origin_matches(rule: &Url, url: &Url, any_port: bool) -> bool {
	rule.scheme() == url.scheme()
		&& rule.host() == url.host()
		&& (any_port || rule.port_or_known_default() == url.port_or_known_default())
}

/// Whether an HTTP(S) redirect's raw path is plain, before URL parsing can
/// normalize it. An absent path means `/`.
#[must_use]
pub fn has_strict_http_redirect_path(uri: &str) -> bool {
	raw_http_authority_and_path(uri)
		.is_some_and(|(_, path)| is_strict_plain_path(if path.is_empty() { "/" } else { path }))
}

fn raw_http_authority_and_path(uri: &str) -> Option<(&str, &str)> {
	let (scheme, rest) = uri.split_once("://")?;
	if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
		return None;
	}

	let (authority, suffix) = rest.split_at(
		rest.find(['/', '\\', '?', '#'])
			.unwrap_or(rest.len()),
	);
	if authority.is_empty()
		|| authority.contains('@')
		|| authority
			.bytes()
			.any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
	{
		return None;
	}

	let path = suffix
		.split_once(['?', '#'])
		.map_or(suffix, |(path, _)| path);
	Some((authority, path))
}

fn host_entry_matches<S: AsRef<str>>(entry: &str, host: &Host<S>) -> bool {
	match host {
		| Host::Domain(domain) => entry.eq_ignore_ascii_case(domain.as_ref()),
		| Host::Ipv4(ip) => entry
			.parse::<Ipv4Addr>()
			.is_ok_and(|addr| addr == *ip),
		| Host::Ipv6(ip) => {
			let raw = entry
				.strip_prefix('[')
				.and_then(|s| s.strip_suffix(']'))
				.unwrap_or(entry);

			raw.parse::<Ipv6Addr>()
				.is_ok_and(|addr| addr == *ip)
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn scoped_redirect_paths_match_exactly_or_at_a_segment_boundary() {
		for (entry, target, matched) in [
			("/", "", true),
			("/", "/#/login", true),
			("/", "/?x=1", true),
			("/", "//", false),
			("/", "/other/example/", false),
			("/login", "/login", true),
			("/login", "/login/", false),
			("/login", "/Login", false),
			("/login/*", "/login/", true),
			("/login/*", "/login/example.test", true),
			("/login/*", "/login", false),
			("/login/*", "/login-elsewhere", false),
			("/*", "/pages/user/", true),
		] {
			let rules = [format!("https://chat.example.com{entry}")];
			assert_eq!(
				redirect_allowlisted(&rules, &format!("https://CHAT.example.com{target}")),
				matched,
				"{entry} vs {target}",
			);
		}
	}

	#[test]
	fn scoped_redirect_path_safety_uses_the_raw_and_parsed_paths() {
		let rules = ["https://chat.example.com/login/*".to_owned()];
		for path in [
			"/pages/../login/example",
			"/login/./example",
			"/login/%2Fexample",
			"/login/a%2eb",
			"/login/%5Cexample",
			"/login/%252e",
			"/login/%00",
			"/login/%",
			"/lo\tgin/example",
			"\\login/example",
		] {
			assert!(
				!redirect_allowlisted(&rules, &format!("https://chat.example.com{path}")),
				"{path}"
			);
		}
		assert!(redirect_allowlisted(&rules, "https://chat.example.com/login/a%20b?q=%2f#%2e"));
	}

	#[test]
	fn scoped_redirects_reject_semicolon_path_parameters() {
		let rules = ["https://example.com/*".to_owned()];
		for path in [
			"/login/..;x/other",
			"/login/.;/other",
			"/login/..%3bx/other",
			"/login/..%3Bx/other",
			"/login;param/other",
		] {
			let uri = format!("https://example.com{path}");
			assert!(!valid_redirect_allowlist_entry(&uri), "{uri}");
			assert!(!redirect_allowlisted(&rules, &uri), "{uri}");
		}
	}

	#[test]
	fn scoped_redirects_match_the_scheme_and_port() {
		for (rule, target, matched) in [
			("HtTpS://example.com/Cb", "hTtPs://example.com/Cb", true),
			("HtTpS://example.com/Cb", "hTtPs://example.com/cb", false),
			("https://chat.example.com/cb", "https://chat.example.com:443/cb", true),
			("https://chat.example.com/cb", "https://chat.example.com:8443/cb", false),
			("https://chat.example.com:8443/cb", "https://chat.example.com:8443/cb", true),
			("http://localhost/cb", "https://localhost/cb", false),
			("HtTp://localhost/cb", "hTtP://localhost:49152/cb", true),
			("http://127.0.0.1/cb", "http://127.0.0.1:49152/cb", true),
			("http://[::1]/cb", "http://[::1]:49152/cb", true),
			("http://[::1]:80/cb", "http://[::1]:49152/cb", false),
			("http://localhost:49152/cb", "http://localhost:49152/cb", true),
			("http://localhost/cb", "http://[::1]:49152/cb", false),
		] {
			assert_eq!(
				redirect_allowlisted(&[rule.to_owned()], target),
				matched,
				"{rule} vs {target}"
			);
		}
	}

	#[test]
	fn redirect_allowlist_entries_and_origin_overlap() {
		for entry in [
			"",
			"chat.example.com:443",
			"*.example.com",
			"https://chat.example.com",
			"https:///chat.example.com/",
			"https://user@chat.example.com/",
			"https://chat.example.com/?",
			"https://chat.example.com/#",
			"https://chat.example.com/login*",
			"https://chat.example.com/*/cb",
			"https://chat.example.com/a/../login/*",
			"https://chat.example.com/login/%5c",
			"http://chat.example.com/",
			"https:",
			"io.example.app:/cb",
		] {
			assert!(!valid_redirect_allowlist_entry(entry), "{entry}");
		}

		let client = Url::parse("https://chat.example.com:8443/base").unwrap();
		for (entry, covers) in [
			("CHAT.example.com", true),
			("https://chat.example.com:8443/*", true),
			("https://chat.example.com/*", false),
			("https://chat.example.com:8443/base/*", false),
			("https://chat.example.com:8443/", false),
			("io.example.app:", false),
			("other.example.com", false),
		] {
			assert!(valid_redirect_allowlist_entry(entry), "{entry}");
			assert_eq!(redirect_allowlist_entry_covers_origin(entry, &client), covers, "{entry}");
		}
	}

	#[test]
	fn redirect_allowlisted_separates_hosts_and_private_use_schemes() {
		let allowed = [
			"element.io".to_owned(),
			"io.element.android:".to_owned(),
			"localhost".to_owned(),
			"127.0.0.1".to_owned(),
			"::1".to_owned(),
		];

		// HTTPS hosts match bare entries case-insensitively.
		assert!(redirect_allowlisted(&allowed, "https://element.io/oauth/ios/x"));
		assert!(redirect_allowlisted(&["Element.IO".to_owned()], "https://element.io/cb"));

		// Loopback hosts allow http and https (with any port) and both IPv6 forms.
		assert!(redirect_allowlisted(&allowed, "http://localhost:8080/cb"));
		assert!(redirect_allowlisted(&allowed, "http://127.0.0.1:49152/cb"));
		assert!(redirect_allowlisted(&allowed, "http://[::1]:8080/cb"));
		assert!(redirect_allowlisted(&allowed, "https://[::1]/cb"));
		assert!(redirect_allowlisted(&["[::1]".to_owned()], "http://[::1]:8080/cb"));

		// Colon-suffixed entries match dotted hostless private-use schemes only.
		assert!(redirect_allowlisted(&allowed, "io.element.android:/callback"));
		assert!(redirect_allowlisted(
			&["IO.Element.Android:".to_owned()],
			"io.element.android:/callback"
		));

		// Bare host entries must never match private-use schemes, non-loopback http,
		// or arbitrary schemes carrying that host.
		assert!(!redirect_allowlisted(&allowed, "element.io:/callback"));
		assert!(!redirect_allowlisted(&allowed, "http://element.io/callback"));
		assert!(!redirect_allowlisted(&allowed, "evil://element.io/callback"));
		assert!(!redirect_allowlisted(&allowed, "evil://localhost/callback"));
		assert!(!redirect_allowlisted(&allowed, "https://user@element.io/callback"));
		assert!(!redirect_allowlisted(&allowed, "http://user:pass@localhost/callback"));

		// Colon-suffixed scheme entries must never match HTTPS hosts or URIs with an
		// authority, and undotted schemes never match.
		assert!(!redirect_allowlisted(&allowed, "https://io.element.android/callback"));
		assert!(!redirect_allowlisted(&allowed, "io.element.android://callback"));
		assert!(!redirect_allowlisted(&allowed, "io.element.android:///callback"));
		assert!(!redirect_allowlisted(&["element:".to_owned()], "element:/callback"));
		assert!(!redirect_allowlisted(&["http:".to_owned()], "http:/callback"));
		assert!(!redirect_allowlisted(&["https:".to_owned()], "https:/callback"));

		// Subdomains, empty lists, and malformed URIs never match.
		assert!(!redirect_allowlisted(&allowed, "https://app.element.io/cb"));
		assert!(!redirect_allowlisted(&[], "https://element.io/cb"));
		assert!(!redirect_allowlisted(&allowed, "not a uri"));
	}
}
