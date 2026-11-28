//! Express-compatible HTTP plumbing on top of hyper.
//!
//! The Node API is an Express 4 app; its observable HTTP behaviour (header names and values,
//! weak ETags, `304` handling, the finalhandler `404` page, `HEAD` semantics, CORS and
//! `no-store` headers) is part of the contract. hyper/axum only move bytes; everything else
//! lives here and in `express.rs`/`body.rs`.

pub mod body;
pub mod express;
pub mod qs;
pub mod static_files;

use crate::core_bridge;
use crate::jsfmt;
use crate::zod::js_trim;
use axum::body::Body;
use axum::http::{request::Parts, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use serde_json::Value;

/// Request headers Node keeps only the first value of when they are repeated.
const DISCARD_DUPLICATES: &[&str] = &[
    "age",
    "authorization",
    "content-length",
    "content-type",
    "etag",
    "expires",
    "from",
    "host",
    "if-modified-since",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "referer",
    "retry-after",
    "server",
    "user-agent",
];

/// The parts of a request the dispatcher needs (the body travels separately).
#[derive(Debug, Clone)]
pub struct Req {
    pub method: String,
    /// Raw (still percent-encoded) pathname, as `parseurl` sees it.
    pub path: String,
    /// Raw query string without the leading `?`.
    pub query: String,
    pub headers: HeaderMap,
}

impl Req {
    pub fn from_parts(parts: &Parts) -> Self {
        Self {
            method: parts.method.as_str().to_string(),
            path: parts.uri.path().to_string(),
            query: parts.uri.query().unwrap_or("").to_string(),
            headers: parts.headers.clone(),
        }
    }

    pub fn is_head(&self) -> bool {
        self.method == "HEAD"
    }

    /// The raw bytes of `req.headers[name]`: repeated headers are joined the way Node does
    /// (`, `, or `; ` for cookies; the first value only for the "discard duplicates" set).
    pub fn header_bytes(&self, name: &str) -> Option<Vec<u8>> {
        let lower = name.to_ascii_lowercase();
        let mut values = self.headers.get_all(lower.as_str()).iter();
        let mut out = values.next()?.as_bytes().to_vec();
        if DISCARD_DUPLICATES.contains(&lower.as_str()) {
            return Some(out);
        }
        let separator: &[u8] = if lower == "cookie" { b"; " } else { b", " };
        for value in values {
            out.extend_from_slice(separator);
            out.extend_from_slice(value.as_bytes());
        }
        Some(out)
    }

    /// `req.headers[name]` as Node exposes it (bytes decoded as latin1).
    pub fn header(&self, name: &str) -> Option<String> {
        self.header_bytes(name).map(|bytes| latin1(&bytes))
    }
}

pub fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|b| char::from(*b)).collect()
}

/// A response under construction. Header assignment has `res.setHeader` semantics (replace).
#[derive(Debug, Clone, Default)]
pub struct Out {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Out {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }
    }

    pub fn set(&mut self, name: &str, value: &str) -> &mut Self {
        self.set_bytes(name, value.as_bytes())
    }

    pub fn set_bytes(&mut self, name: &str, value: &[u8]) -> &mut Self {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value),
        ) {
            self.headers.insert(name, value);
        }
        self
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn remove(&mut self, name: &str) -> &mut Self {
        self.headers.remove(name);
        self
    }

    /// `res.status(status).json(value)`: JSON text, `Content-Length` and a weak ETag.
    pub fn json(status: u16, value: &Value) -> Self {
        let body = jsfmt::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
        Self::json_bytes(status, body)
    }

    pub fn json_bytes(status: u16, body: Vec<u8>) -> Self {
        let mut out = Self::new(status);
        out.set("content-type", "application/json; charset=utf-8");
        out.set("content-length", &body.len().to_string());
        out.set("etag", &weak_etag(&body));
        out.body = body;
        out
    }

    /// Overlay `other`'s headers (replacing same-named ones) and take its status and body.
    pub fn merge_onto(self, mut base: HeaderMap) -> Out {
        let mut current: Option<HeaderName> = None;
        let mut seen: Vec<HeaderName> = Vec::new();
        for (name, value) in self.headers {
            if let Some(name) = name {
                current = Some(name);
            }
            if let Some(name) = &current {
                if seen.contains(name) {
                    base.append(name.clone(), value);
                } else {
                    seen.push(name.clone());
                    base.insert(name.clone(), value);
                }
            }
        }
        Out {
            status: self.status,
            headers: base,
            body: self.body,
        }
    }

    /// Turns the answer into a hyper response. `HEAD` and `204`/`304` carry no body; `HEAD`
    /// keeps the headers (including `Content-Length`) of the matching `GET`.
    pub fn into_response(self, head: bool) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let empty = head || self.status == 204 || self.status == 304;
        let mut response = Response::new(if empty {
            Body::empty()
        } else {
            Body::from(self.body)
        });
        *response.status_mut() = status;
        *response.headers_mut() = self.headers;
        response
    }
}

/// `etag` 1.8 (weak): `W/"<byte length in hex>-<first 27 chars of base64(sha1(body))>"`.
pub fn weak_etag(body: &[u8]) -> String {
    if body.is_empty() {
        return "W/\"0-2jmj7l5rSw0yVb/vlWAYkK/YBwk\"".to_string();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(sha1_digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &encoded[..27])
}

/// SHA-1 of `body`. Every response is hashed and a forecast is over a megabyte, so the SHA-NI
/// implementation is used where the CPU has it (about 3.5 times faster than ring's assembly on
/// the development machine); ring hashes everywhere else.
fn sha1_digest(body: &[u8]) -> [u8; 20] {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("sha") && std::is_x86_feature_detected!("sse4.1") {
            return sha1_native(body);
        }
    }
    sha1_ring(body)
}

fn sha1_ring(body: &[u8]) -> [u8; 20] {
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, body);
    let mut out = [0; 20];
    out.copy_from_slice(digest.as_ref());
    out
}

#[cfg(target_arch = "x86_64")]
fn sha1_native(body: &[u8]) -> [u8; 20] {
    use sha1::Digest;
    sha1::Sha1::digest(body).into()
}

/// The CORS headers `server.ts` sets on every response.
pub fn apply_cors(out: &mut Out, origin: &str) {
    out.set("access-control-allow-origin", origin);
    out.set("access-control-allow-methods", "GET,POST,PATCH,OPTIONS");
    out.set(
        "access-control-allow-headers",
        "Content-Type,Authorization,X-MS-Graph-Token",
    );
    out.set("vary", "Origin");
}

/// The cache headers of the `/api` mount.
pub fn apply_no_store(out: &mut Out) {
    out.set("cache-control", "no-store, no-cache, must-revalidate");
    out.set("pragma", "no-cache");
    out.set("expires", "0");
}

/// `fresh` 0.5.2 against a request's conditional headers.
pub fn is_fresh(req: &Req, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    let modified_since = req.header("if-modified-since").filter(|v| !v.is_empty());
    let none_match = req.header("if-none-match").filter(|v| !v.is_empty());
    if modified_since.is_none() && none_match.is_none() {
        return false;
    }
    if let Some(cache_control) = req.header("cache-control") {
        if has_no_cache_directive(&cache_control) {
            return false;
        }
    }
    if let Some(none_match) = &none_match {
        if none_match != "*" {
            let Some(etag) = etag.filter(|e| !e.is_empty()) else {
                return false;
            };
            let weak = format!("W/{etag}");
            let matched = parse_token_list(none_match)
                .iter()
                .any(|m| m == etag || *m == weak || format!("W/{m}") == etag);
            if !matched {
                return false;
            }
        }
    }
    if let Some(modified_since) = &modified_since {
        let stale = match last_modified.filter(|v| !v.is_empty()) {
            None => true,
            Some(last_modified) => {
                match (
                    core_bridge::js_date_parse(last_modified),
                    core_bridge::js_date_parse(modified_since),
                ) {
                    (Some(modified), Some(since)) => !(modified <= since),
                    _ => true,
                }
            }
        };
        if stale {
            return false;
        }
    }
    true
}

/// `/(?:^|,)\s*?no-cache\s*?(?:,|$)/`: some comma separated directive is exactly `no-cache`.
fn has_no_cache_directive(value: &str) -> bool {
    value.split(',').any(|part| js_trim(part) == "no-cache")
}

/// `fresh`'s `parseTokenList` (splits on commas, trims only spaces).
pub fn parse_token_list(value: &str) -> Vec<String> {
    let chars: Vec<char> = value.chars().collect();
    let mut list = Vec::new();
    let (mut start, mut end) = (0usize, 0usize);
    for (i, c) in chars.iter().enumerate() {
        match c {
            ' ' => {
                if start == end {
                    start = i + 1;
                    end = i + 1;
                }
            }
            ',' => {
                list.push(chars[start..end].iter().collect());
                start = i + 1;
                end = i + 1;
            }
            _ => end = i + 1,
        }
    }
    list.push(chars[start..end].iter().collect());
    list
}

/// `encodeurl` 2.0.0 (the version express, finalhandler, send and serve-static install):
/// percent-encodes what `encodeURI` would, without double encoding well-formed `%XX` sequences.
pub fn encode_url(url: &str) -> String {
    let chars: Vec<char> = url.chars().collect();
    let mut out = String::with_capacity(url.len());
    let mut i = 0;
    while i < chars.len() {
        match run_unit_len(&chars, i) {
            None => {
                out.push(chars[i]);
                i += 1;
            }
            Some(_) => {
                let start = i;
                while let Some(len) = run_unit_len(&chars, i) {
                    i += len;
                }
                encode_uri_run(&chars[start..i], &mut out);
            }
        }
    }
    out
}

/// Length of the `ENCODE_CHARS_REGEXP` unit starting at `i`, if there is one.
fn run_unit_len(chars: &[char], i: usize) -> Option<usize> {
    let c = *chars.get(i)?;
    if c != '%' && !is_plain_url_char(c) {
        return Some(1);
    }
    if c != '%' {
        return None;
    }
    match chars.get(i + 1) {
        None => Some(1),
        Some(next) if !next.is_ascii_hexdigit() => Some(2),
        Some(_) => match chars.get(i + 2) {
            Some(after) if !after.is_ascii_hexdigit() => Some(3),
            _ => None,
        },
    }
}

/// The characters `encodeurl` leaves alone: `[\x21\x23-\x3B\x3D\x3F-\x5F\x61-\x7A\x7C\x7E]`.
fn is_plain_url_char(c: char) -> bool {
    matches!(c as u32,
        0x21 | 0x23..=0x3B | 0x3D | 0x3F..=0x5F | 0x61..=0x7A | 0x7C | 0x7E)
}

fn encode_uri_run(run: &[char], out: &mut String) {
    for &c in run {
        let keep = c.is_ascii_alphanumeric()
            || matches!(
                c,
                ';' | ','
                    | '/'
                    | '?'
                    | ':'
                    | '@'
                    | '&'
                    | '='
                    | '+'
                    | '$'
                    | '-'
                    | '_'
                    | '.'
                    | '!'
                    | '~'
                    | '*'
                    | '\''
                    | '('
                    | ')'
                    | '#'
            );
        if keep {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for byte in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
}

/// `escape-html` 1.0.3.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("&quot;"),
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// finalhandler's `createHtmlDocument`.
pub fn html_document(message: &str) -> String {
    let body = escape_html(message)
        .replace('\n', "<br>")
        .replace("  ", " &nbsp;");
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n</head>\n<body>\n<pre>{body}</pre>\n</body>\n</html>\n"
    )
}

/// The finalhandler `404` for an unmatched request.
pub fn not_found_page(method: &str, original_pathname: &str) -> Out {
    let message = format!("Cannot {method} {}", encode_url(original_pathname));
    let body = html_document(&message).into_bytes();
    let mut out = Out::new(404);
    out.set("content-security-policy", "default-src 'none'");
    out.set("x-content-type-options", "nosniff");
    out.set("content-type", "text/html; charset=utf-8");
    out.set("content-length", &body.len().to_string());
    out.body = body;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req_with(headers: &[(&str, &str)]) -> Req {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        Req {
            method: "GET".into(),
            path: "/".into(),
            query: String::new(),
            headers: map,
        }
    }

    #[test]
    fn weak_etag_matches_the_express_golden() {
        let body = br#"{"status":"ok","uptime":1.304365695,"source":"dump","demo":false}"#;
        assert_eq!(body.len(), 65);
        assert_eq!(weak_etag(body), "W/\"41-ic5bbnGfgMJhitbMjpNUuySPMYk\"");
        assert_eq!(weak_etag(b""), "W/\"0-2jmj7l5rSw0yVb/vlWAYkK/YBwk\"");
    }

    #[test]
    fn every_sha1_implementation_gives_the_same_digest() {
        let abc = [
            0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
            0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
        ];
        assert_eq!(sha1_ring(b"abc"), abc);
        assert_eq!(sha1_digest(b"abc"), abc);

        let mut body = Vec::new();
        for len in (0..=600).chain([4096, 65_536, 1_274_873]) {
            body.clear();
            body.extend((0..len).map(|i: usize| (i.wrapping_mul(31) ^ (i >> 3)) as u8));
            let expected = sha1_ring(&body);
            assert_eq!(sha1_digest(&body), expected, "{len} bytes");
            #[cfg(target_arch = "x86_64")]
            assert_eq!(sha1_native(&body), expected, "{len} bytes (sha1 crate)");
        }
    }

    #[test]
    fn json_responses_carry_length_and_etag() {
        let out = Out::json(200, &json!({"a": 1}));
        assert_eq!(out.body, br#"{"a":1}"#);
        assert_eq!(out.get("content-length"), Some("7"));
        assert_eq!(
            out.get("content-type"),
            Some("application/json; charset=utf-8")
        );
        assert!(out.get("etag").unwrap().starts_with("W/\"7-"));
    }

    #[test]
    fn repeated_request_headers_are_joined_like_node() {
        let req = req_with(&[
            ("x-ms-graph-token", "a"),
            ("x-ms-graph-token", "b"),
            ("authorization", "first"),
            ("authorization", "second"),
            ("cookie", "x=1"),
            ("cookie", "y=2"),
        ]);
        assert_eq!(req.header("x-ms-graph-token").as_deref(), Some("a, b"));
        assert_eq!(req.header("Authorization").as_deref(), Some("first"));
        assert_eq!(req.header("cookie").as_deref(), Some("x=1; y=2"));
        assert_eq!(req.header("missing"), None);
    }

    #[test]
    fn freshness_follows_the_fresh_module() {
        let etag = "W/\"7-abc\"";
        let fresh = |headers: &[(&str, &str)], etag: Option<&str>, lm: Option<&str>| {
            is_fresh(&req_with(headers), etag, lm)
        };
        assert!(!fresh(&[], Some(etag), None));
        assert!(fresh(&[("if-none-match", "*")], None, None));
        assert!(fresh(&[("if-none-match", etag)], Some(etag), None));
        assert!(fresh(&[("if-none-match", "\"7-abc\"")], Some(etag), None));
        assert!(fresh(
            &[("if-none-match", "\"x\", W/\"7-abc\"")],
            Some(etag),
            None
        ));
        assert!(!fresh(&[("if-none-match", "\"x\"")], Some(etag), None));
        assert!(!fresh(&[("if-none-match", "\"7-abc\"")], None, None));
        assert!(!fresh(
            &[
                ("if-none-match", "*"),
                ("cache-control", "max-age=0, no-cache")
            ],
            None,
            None
        ));
        assert!(fresh(
            &[("if-none-match", "*"), ("cache-control", "no-cache-x")],
            None,
            None
        ));
        let lm = "Wed, 01 Jan 2020 00:00:00 GMT";
        assert!(fresh(
            &[("if-modified-since", "Thu, 02 Jan 2020 00:00:00 GMT")],
            None,
            Some(lm)
        ));
        assert!(!fresh(
            &[("if-modified-since", "Tue, 31 Dec 2019 00:00:00 GMT")],
            None,
            Some(lm)
        ));
        assert!(!fresh(&[("if-modified-since", "garbage")], None, Some(lm)));
        // JSON responses have no Last-Modified, so If-Modified-Since never yields a 304.
        assert!(!fresh(
            &[("if-modified-since", "Thu, 02 Jan 2020 00:00:00 GMT")],
            Some(etag),
            None
        ));
        assert!(!fresh(
            &[
                ("if-none-match", etag),
                ("if-modified-since", "Thu, 02 Jan 2020 00:00:00 GMT")
            ],
            Some(etag),
            None
        ));
    }

    #[test]
    fn token_lists_split_on_commas() {
        assert_eq!(parse_token_list("a, b ,c"), vec!["a", "b", "c"]);
        assert_eq!(
            parse_token_list("W/\"x\" , \"y\""),
            vec!["W/\"x\"", "\"y\""]
        );
        assert_eq!(parse_token_list(" "), vec![""]);
        assert_eq!(parse_token_list(""), vec![""]);
    }

    #[test]
    fn encode_url_matches_encodeurl() {
        assert_eq!(encode_url("/api/nothing"), "/api/nothing");
        assert_eq!(encode_url("/a b"), "/a%20b");
        assert_eq!(encode_url("/a|b\\c^d`e{f}g"), "/a|b\\c^d%60e%7Bf%7Dg");
        assert_eq!(encode_url("/a \\b"), "/a%20\\b");
        assert_eq!(encode_url("/a<b>c\"d"), "/a%3Cb%3Ec%22d");
        assert_eq!(encode_url("/a#b$c"), "/a#b$c");
        assert_eq!(encode_url("/a%41b"), "/a%41b");
        assert_eq!(encode_url("/%%41"), "/%25%2541");
        assert_eq!(encode_url("/%zz"), "/%25zz");
        assert_eq!(encode_url("/%4z"), "/%254z");
        assert_eq!(encode_url("/50%"), "/50%25");
        assert_eq!(encode_url("/50%a"), "/50%a");
        assert_eq!(encode_url("/é"), "/%C3%A9");
        assert_eq!(encode_url("/[x]"), "/[x]");
    }

    #[test]
    fn not_found_page_matches_finalhandler() {
        let out = not_found_page("GET", "/.hidden");
        assert_eq!(out.status, 404);
        assert_eq!(out.body.len(), 146);
        assert_eq!(out.get("content-length"), Some("146"));
        assert_eq!(out.get("content-type"), Some("text/html; charset=utf-8"));
        assert_eq!(
            out.get("content-security-policy"),
            Some("default-src 'none'")
        );
        assert_eq!(out.get("x-content-type-options"), Some("nosniff"));
        assert!(String::from_utf8(out.body)
            .unwrap()
            .contains("<pre>Cannot GET /.hidden</pre>"));
        let amp = not_found_page("PUT", "/a&b'c");
        assert!(String::from_utf8(amp.body)
            .unwrap()
            .contains("<pre>Cannot PUT /a&amp;b&#39;c</pre>"));
    }

    #[test]
    fn merge_overlays_headers_and_keeps_repeats() {
        let mut base = HeaderMap::new();
        base.insert("vary", HeaderValue::from_static("Origin"));
        base.insert("cache-control", HeaderValue::from_static("no-store"));
        let mut out = Out::new(200);
        out.set("cache-control", "no-cache");
        out.headers
            .append("x-test", HeaderValue::from_static("one"));
        out.headers
            .append("x-test", HeaderValue::from_static("two"));
        let merged = out.merge_onto(base);
        assert_eq!(merged.headers.get("vary").unwrap(), "Origin");
        assert_eq!(merged.headers.get("cache-control").unwrap(), "no-cache");
        assert_eq!(merged.headers.get_all("x-test").iter().count(), 2);
    }
}
