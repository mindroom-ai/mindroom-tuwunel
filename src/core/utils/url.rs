//! Hostname and URL matching utilities.
//!
//! These helpers provide reusable matching rules that the URL parser does not
//! expose directly.

use std::{
	borrow::Cow,
	fmt::{self, Display, Write},
	net::{Ipv4Addr, Ipv6Addr},
};

use http::Uri;
use url::{Host, Url, form_urlencoded::Serializer};

use super::string::is_unreserved_byte;

/// Percent-encodes a string for use in a URL component.
///
/// ASCII letters, digits and unreserved punctuation remain unchanged.
/// Other UTF-8 bytes are encoded with uppercase hexadecimal digits.
#[must_use]
pub fn url_encode(s: &str) -> String {
	s.bytes()
		.fold(String::with_capacity(s.len()), |mut out, b| {
			if is_unreserved_byte(b) {
				out.push(b.into());
			} else {
				write!(&mut out, "%{b:02X}").ok();
			}

			out
		})
}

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
			| Some(RedirectRule::Host(entry)) =>
				redirect_web_transport(&url)
					&& url
						.host()
						.is_some_and(|host| host_entry_matches(entry, &host)),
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
	match RedirectRule::parse(entry) {
		| Some(RedirectRule::Host(entry)) =>
			redirect_web_transport(client)
				&& client
					.host()
					.is_some_and(|host| host_entry_matches(entry, &host)),
		| Some(RedirectRule::Path(rule, any_port)) =>
			rule.path() == "/*" && redirect_origin_matches(&rule, client, any_port),
		| _ => false,
	}
}

enum RedirectRule<'a> {
	Host(&'a str),
	Scheme(&'a str),
	// True for loopback HTTP rules that permit an ephemeral port.
	Path(Url, bool),
}

impl<'a> RedirectRule<'a> {
	fn parse(entry: &'a str) -> Option<Self> {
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
		let host = match &host {
			| Host::Domain(domain) => Host::Domain(domain.as_str()),
			| Host::Ipv4(ip) => Host::Ipv4(*ip),
			| Host::Ipv6(ip) => Host::Ipv6(*ip),
		};
		(!entry.contains('*') && host_entry_matches(entry, &host)).then_some(Self::Host(entry))
	}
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

fn host_entry_matches(entry: &str, host: &Host<&str>) -> bool {
	match host {
		| Host::Domain(domain) => entry.eq_ignore_ascii_case(domain),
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

/// Reports whether a hostname is equal to or beneath a domain name.
///
/// Matching is ASCII case-insensitive and accepts a domain with an optional
/// leading dot. A suffix only matches at a DNS label boundary. A single dot
/// matches only a hostname with a trailing dot.
#[must_use]
pub fn hostname_matches_domain(hostname: &str, domain: &str) -> bool {
	if domain == "." {
		return hostname.ends_with('.');
	}

	let domain = domain.strip_prefix('.').unwrap_or(domain);

	if domain.is_empty() {
		return false;
	}

	if hostname.eq_ignore_ascii_case(domain) {
		return true;
	}

	let Some(separator) = hostname
		.len()
		.checked_sub(domain.len())
		.and_then(|index| index.checked_sub(1))
	else {
		return false;
	};

	let Some(suffix_start) = separator.checked_add(1) else {
		return false;
	};

	hostname.as_bytes().get(separator) == Some(&b'.')
		&& hostname
			.get(suffix_start..)
			.is_some_and(|suffix| suffix.eq_ignore_ascii_case(domain))
}

/// Whether a URL's host names the loopback interface.
///
/// That is any IPv4 or IPv6 loopback address (RFC 8252 §7.3) or the domain
/// `localhost` (§8.3), compared without regard to case.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
	match url.host() {
		| Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
		| Some(Host::Ipv4(ip)) => ip.is_loopback(),
		| Some(Host::Ipv6(ip)) => ip.is_loopback(),
		| None => false,
	}
}

/// Whether a raw URL path survives URL parsing as written.
///
/// It holds only RFC 3986 path bytes and no dot segment, even once
/// percent-decoded. A URL parser rewrites anything else: it turns a backslash
/// into a separator and resolves dot segments, so a path failing this can
/// land elsewhere than it reads.
#[must_use]
pub fn is_plain_path(path: &str) -> bool {
	path.bytes().all(is_path_byte) && !has_dot_segment(path)
}

/// Whether a plain path stays within its path scope after proxy decoding.
///
/// Some proxies strip semicolon path parameters before routing.
#[must_use]
pub fn is_strict_plain_path(path: &str) -> bool {
	is_plain_path(path)
		&& !path.contains(';')
		&& path.split('%').skip(1).all(|encoded| {
			encoded.get(..2).is_some_and(|octet| {
				octet.bytes().all(|b| b.is_ascii_hexdigit())
					&& !["2f", "5c", "2e", "25", "00", "3b"]
						.iter()
						.any(|forbidden| octet.eq_ignore_ascii_case(forbidden))
			})
		})
}

/// Whether a byte may appear unencoded in a URL path (RFC 3986).
///
/// That is an unreserved character, a sub-delimiter, `:`, `@`, `/`, or the
/// `%` opening a percent-encoded octet. A query or fragment delimiter does
/// not qualify, nor does a space, a backslash or a control byte.
#[must_use]
pub fn is_path_byte(byte: u8) -> bool {
	is_unreserved_byte(byte) || b"%!$&'()*+,;=:@/".contains(&byte)
}

/// Appends form-encoded query pairs to a path.
///
/// With no pairs the path comes back borrowed and unchanged, without a `?`.
#[must_use]
pub fn with_query<Pairs, Key, Value>(path: &str, pairs: Pairs) -> Cow<'_, str>
where
	Pairs: ExactSizeIterator<Item = (Key, Value)>,
	Key: AsRef<str>,
	Value: AsRef<str>,
{
	match pairs.len() {
		| 0 => Cow::Borrowed(path),
		| _ => Serializer::for_suffix(format!("{path}?"), path.len().saturating_add(1))
			.extend_pairs(pairs)
			.finish()
			.into(),
	}
}

/// Drops one trailing slash, if present.
///
/// Only one goes, so `a//` becomes `a/`.
#[must_use]
pub fn strip_trailing_slash(value: &str) -> &str { value.strip_suffix('/').unwrap_or(value) }

/// Whether a URL path holds a `.` or `..` segment once percent-decoded.
///
/// An encoded slash separates segments as a literal one does, so `%2e%2E`
/// and `a%2F..` both count. Only one level of encoding is decoded.
#[must_use]
pub fn has_dot_segment(path: &str) -> bool {
	path.split('/')
		.flat_map(|part| part.split("%2F"))
		.flat_map(|part| part.split("%2f"))
		.any(is_dot_segment)
}

fn is_dot_segment(segment: &str) -> bool {
	strip_dot(segment).is_some_and(|rest| rest.is_empty() || strip_dot(rest) == Some(""))
}

fn strip_dot(segment: &str) -> Option<&str> {
	segment.strip_prefix('.').or_else(|| {
		segment
			.get(..3)
			.filter(|unit| unit.eq_ignore_ascii_case("%2e"))
			.and_then(|_| segment.get(3..))
	})
}

/// Formats a request URI without exposing sensitive components.
///
/// Query values are always replaced. A matched route template can replace
/// concrete path parameters when the caller has one.
pub struct SanitizedUri<'a> {
	uri: &'a Uri,
	path: Option<&'a str>,
}

impl<'a> SanitizedUri<'a> {
	/// Creates a redacted display wrapper for a request URI.
	///
	/// The original path is retained, while any query value is replaced.
	#[must_use]
	pub const fn new(uri: &'a Uri) -> Self { Self { uri, path: None } }

	/// Uses a route template instead of concrete path parameters.
	///
	/// Query values remain replaced when the URI contains a query.
	#[must_use]
	pub const fn with_path(uri: &'a Uri, path: &'a str) -> Self { Self { uri, path: Some(path) } }
}

impl Display for SanitizedUri<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let path = self.path.unwrap_or_else(|| self.uri.path());

		match self.uri.query() {
			| Some(_) => write!(f, "{path}?<redacted>"),
			| None => f.write_str(path),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dot_segments_are_found_through_one_encoding() {
		for path in [
			"/a/./b",
			"/a/../b",
			"/a/..",
			"..",
			"/a/%2e%2e/b",
			"/a/%2E./b",
			"/a/.%2e",
			"/a/%2e/b",
			"/a%2F..%2Fb",
			"/a%2f.",
		] {
			assert!(has_dot_segment(path), "{path}");
		}

		for path in [
			"/a/b",
			"/a/.../b",
			"/a/.b/c",
			"/a/b.",
			"/a/%252e%252e/b",
			"/a/%2e%2e%2e",
			"/a/%2",
			"",
			"/",
		] {
			assert!(!has_dot_segment(path), "{path}");
		}
	}

	#[test]
	fn path_bytes_exclude_query_fragment_and_whitespace() {
		assert!(
			"/_matrix/federation/v1/a%20b:c@d!$&'()*+,;=-._~"
				.bytes()
				.all(is_path_byte)
		);

		for byte in [b'?', b'#', b' ', b'\\', b'"', b'<', b'^', b'`', b'{', b'|', 0, 0x7F, 0x80] {
			assert!(!is_path_byte(byte), "{byte:#x}");
		}
	}

	#[test]
	fn plain_paths_hold_no_rewritable_byte_or_segment() {
		assert!(is_plain_path("/_matrix/client/v1/rtc/livekit/get_token"));
		assert!(is_plain_path("/a/%2Fb/.c"));

		for path in ["/a/../b", "/a/%2e%2e/b", "/a/x\\..\\..\\b", "/a b", "/a?b", "/a#b"] {
			assert!(!is_plain_path(path), "{path}");
		}
	}

	#[test]
	fn query_pairs_are_form_encoded_onto_the_path() {
		let none: [(&str, &str); 0] = [];

		assert!(matches!(with_query("/p", none.into_iter()), Cow::Borrowed("/p")));
		assert_eq!(
			with_query("/p", [("a", "1 2"), ("b&", "=")].into_iter()),
			"/p?a=1+2&b%26=%3D"
		);
	}

	#[test]
	fn one_trailing_slash_is_stripped() {
		for (value, expected) in [("a", "a"), ("a/", "a"), ("a//", "a/"), ("/", ""), ("", "")] {
			assert_eq!(strip_trailing_slash(value), expected, "{value}");
		}
	}

	#[test]
	fn redacts_query() {
		let uri: Uri = "/_matrix/client/v3/sync?access_token=syt_realtoken"
			.parse()
			.expect("valid uri");

		let out = SanitizedUri::new(&uri).to_string();

		assert_eq!(out, "/_matrix/client/v3/sync?<redacted>");
		assert!(!out.contains("access_token"));
		assert!(!out.contains("syt_realtoken"));
	}

	#[test]
	fn preserves_path_without_query() {
		let uri: Uri = "/_matrix/client/v3/sync"
			.parse()
			.expect("valid uri");

		assert_eq!(SanitizedUri::new(&uri).to_string(), "/_matrix/client/v3/sync");
	}

	#[test]
	fn replaces_concrete_path_parameters() {
		let uri = Uri::builder()
			.path_and_query(
				"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/secret?action=send",
			)
			.build()
			.expect("valid uri");

		let out = SanitizedUri::with_path(
			&uri,
			"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delay_id}",
		)
		.to_string();

		assert_eq!(
			out,
			"/_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delay_id}?<redacted>"
		);
		assert!(!out.contains("secret"));
	}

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
