//! The parts of Express 4 routing this API relies on.
//!
//! `app.use('/api', …)` strips the mount prefix with `path-to-regexp`'s `^\/api\/?(?=\/|$)`
//! (case-insensitive); route patterns such as `/cards/:id` become
//! `^\/cards\/(?:([^\/]+?))\/?$` (case-insensitive, one optional trailing slash); and a router
//! that cannot `decodeURIComponent` a captured parameter remembers the error and refuses to
//! match any later route, so the request ends in the error handler instead of a `404`.

use crate::error::ApiError;

/// `value` with a leading `/` (the `req.url` slash that `trim_prefix` restores).
fn with_leading_slash(value: &str) -> String {
    if value.starts_with('/') {
        value.to_string()
    } else {
        format!("/{value}")
    }
}

/// Matches `path` against the `/api` mount and returns the path the mounted routers see.
///
/// The mount regexp consumes one optional slash when it is followed by another slash or the end of
/// the path, so `/api//account` and `/api/account` both reach the routers as `/account`, while
/// `/api///account` arrives as `//account` and matches no route. `None`: not under `/api`
/// (`/apix`, `/api.json`).
pub fn api_mount(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    if bytes.len() < 4 || !bytes[..4].eq_ignore_ascii_case(b"/api") {
        return None;
    }
    let rest = &path[4..];
    if let Some(after) = rest.strip_prefix('/') {
        if after.is_empty() || after.starts_with('/') {
            return Some(with_leading_slash(after));
        }
    }
    if rest.is_empty() || rest.starts_with('/') {
        return Some(with_leading_slash(rest));
    }
    None
}

/// Matches a route pattern made of literal and `:param` segments.
///
/// Literals compare ASCII case-insensitively against the raw path; a parameter needs at least
/// one character and cannot contain `/`; exactly one trailing slash is optional. Returns the raw
/// (still percent-encoded) parameter values in pattern order.
pub fn match_pattern(pattern: &str, path: &str) -> Option<Vec<String>> {
    let path = path.strip_prefix('/')?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let pattern = pattern.strip_prefix('/')?;
    let mut actual = path.split('/');
    let mut params = Vec::new();
    for segment in pattern.split('/') {
        let candidate = actual.next()?;
        if segment.starts_with(':') {
            if candidate.is_empty() {
                return None;
            }
            params.push(candidate.to_string());
        } else if !candidate.eq_ignore_ascii_case(segment) {
            return None;
        }
    }
    if actual.next().is_some() {
        return None;
    }
    Some(params)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `decodeURIComponent`. `None` stands for the `URIError` (a `%` without two hex digits, or
/// escaped bytes that are not valid UTF-8: overlong forms, surrogates, code points above U+10FFFF).
pub fn decode_uri_component(input: &str) -> Option<String> {
    if !input.contains('%') {
        return Some(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut escaped: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let high = hex_value(*bytes.get(i + 1)?)?;
            let low = hex_value(*bytes.get(i + 2)?)?;
            escaped.push((high << 4) | low);
            i += 3;
            continue;
        }
        if !escaped.is_empty() {
            out.push_str(std::str::from_utf8(&escaped).ok()?);
            escaped.clear();
        }
        let next = input[i..]
            .find('%')
            .map_or(input.len(), |offset| i + offset);
        out.push_str(&input[i..next]);
        i = next;
    }
    if !escaped.is_empty() {
        out.push_str(std::str::from_utf8(&escaped).ok()?);
    }
    Some(out)
}

/// Express's `decode_param`: the `400` it raises for an undecodable parameter.
pub fn decode_param(raw: &str) -> Result<String, ApiError> {
    decode_uri_component(raw)
        .ok_or_else(|| ApiError::client(400, format!("Failed to decode param '{raw}'")))
}

/// One `router.<method>(pattern, handler)` registration.
#[derive(Debug, Clone, Copy)]
pub struct RouteDef<H: Copy> {
    /// Lowercase HTTP method.
    pub method: &'static str,
    pub pattern: &'static str,
    pub handler: H,
}

impl<H: Copy> RouteDef<H> {
    /// `Route#_handles_method`: `HEAD` is served by a `GET` route.
    pub fn handles(&self, method: &str) -> bool {
        if method == "HEAD" {
            return self.method == "get";
        }
        self.method.eq_ignore_ascii_case(method)
    }
}

/// What a router did with a request.
#[derive(Debug)]
pub enum RouterOutcome<H> {
    Matched {
        handler: H,
        params: Vec<String>,
    },
    /// A path matched but a parameter could not be decoded; the router skips the rest of the
    /// stack and the error continues to the error handler.
    LayerError(ApiError),
    NoMatch,
}

/// `Router#handle` over route layers registered in `routes` order.
///
/// For each layer: the path pattern is tried first, then the parameters are decoded (the first
/// failure is remembered, whatever the method), and only then, with no error pending, is the
/// method checked.
pub fn route_in_router<H: Copy>(
    routes: &[RouteDef<H>],
    method: &str,
    path: &str,
) -> RouterOutcome<H> {
    let mut layer_error: Option<ApiError> = None;
    for route in routes {
        let Some(raw_params) = match_pattern(route.pattern, path) else {
            continue;
        };
        let mut params = Vec::with_capacity(raw_params.len());
        let mut failure = None;
        for raw in &raw_params {
            match decode_param(raw) {
                Ok(value) => params.push(value),
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = failure {
            layer_error.get_or_insert(err);
            continue;
        }
        if layer_error.is_some() || !route.handles(method) {
            continue;
        }
        return RouterOutcome::Matched {
            handler: route.handler,
            params,
        };
    }
    match layer_error {
        Some(err) => RouterOutcome::LayerError(err),
        None => RouterOutcome::NoMatch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_mount_strips_the_prefix_like_trim_prefix() {
        assert_eq!(api_mount("/api/account").as_deref(), Some("/account"));
        assert_eq!(api_mount("/api//account").as_deref(), Some("/account"));
        assert_eq!(api_mount("/api///account").as_deref(), Some("//account"));
        assert_eq!(api_mount("/api").as_deref(), Some("/"));
        assert_eq!(api_mount("/api/").as_deref(), Some("/"));
        assert_eq!(api_mount("/api//").as_deref(), Some("/"));
        assert_eq!(api_mount("/API/Account").as_deref(), Some("/Account"));
        assert_eq!(api_mount("/aPi/x/").as_deref(), Some("/x/"));
        assert_eq!(api_mount("/apix"), None);
        assert_eq!(api_mount("/api.json"), None);
        assert_eq!(api_mount("/ap"), None);
        assert_eq!(api_mount("/"), None);
        assert_eq!(api_mount("/x/api/account"), None);
        assert_eq!(api_mount("//api/account"), None);
    }

    #[test]
    fn patterns_match_like_path_to_regexp() {
        assert_eq!(match_pattern("/cards", "/cards"), Some(vec![]));
        assert_eq!(match_pattern("/cards", "/cards/"), Some(vec![]));
        assert_eq!(match_pattern("/cards", "/CARDS"), Some(vec![]));
        assert_eq!(match_pattern("/cards", "/cards//"), None);
        assert_eq!(match_pattern("/cards", "/card"), None);
        assert_eq!(match_pattern("/cards", "/cards/x"), None);
        assert_eq!(match_pattern("/cards", "/"), None);
        assert_eq!(match_pattern("/cards", "cards"), None);
        assert_eq!(
            match_pattern("/cards/:id", "/cards/abc"),
            Some(vec!["abc".to_string()])
        );
        assert_eq!(
            match_pattern("/cards/:id", "/Cards/a%2Fb/"),
            Some(vec!["a%2Fb".to_string()])
        );
        assert_eq!(match_pattern("/cards/:id", "/cards/"), None);
        assert_eq!(match_pattern("/cards/:id", "/cards//"), None);
        assert_eq!(match_pattern("/cards/:id", "/cards/a/b"), None);
        assert_eq!(match_pattern("/cards/:id", "/cards"), None);
        assert_eq!(
            match_pattern("/ledger/:id/clear", "/ledger/x/CLEAR/"),
            Some(vec!["x".to_string()])
        );
        assert_eq!(match_pattern("/ledger/:id/clear", "/ledger//clear"), None);
        assert_eq!(
            match_pattern("/ledger/:id/clear", "/ledger/x/clear//"),
            None
        );
        assert_eq!(
            match_pattern(
                "/recurring/:id/skips/:date",
                "/recurring/r1/skips/2026-01-01"
            ),
            Some(vec!["r1".to_string(), "2026-01-01".to_string()])
        );
        assert_eq!(
            match_pattern("/recurring/:id/skips/:date", "/recurring/r1/skips"),
            None
        );
        assert_eq!(
            match_pattern("/recurring/:id/skips/:date", "/recurring/r1/skips/"),
            None
        );
        // Literals fold ASCII only.
        assert_eq!(match_pattern("/ledger", "/LEDGER"), Some(vec![]));
        assert_eq!(match_pattern("/ledger", "/ledg\u{e9}r"), None);
    }

    #[test]
    fn percent_decoding_is_as_strict_as_decode_uri_component() {
        let ok = |s: &str| decode_uri_component(s);
        assert_eq!(ok("abc").as_deref(), Some("abc"));
        assert_eq!(ok("a%20b").as_deref(), Some("a b"));
        assert_eq!(ok("a%2Fb").as_deref(), Some("a/b"));
        assert_eq!(ok("%2f").as_deref(), Some("/"));
        assert_eq!(ok("%00").as_deref(), Some("\0"));
        assert_eq!(ok("%C3%A9x").as_deref(), Some("\u{e9}x"));
        assert_eq!(ok("%F0%9F%98%80").as_deref(), Some("\u{1F600}"));
        assert_eq!(
            ok("virtual%3Ar1%3A2026-02-30").as_deref(),
            Some("virtual:r1:2026-02-30")
        );
        assert_eq!(ok("100%25").as_deref(), Some("100%"));
        for bad in [
            "%",
            "%1",
            "%zz",
            "%a",
            "a%",
            "%C3",
            "%C3%41",
            "%C0%80",
            "%80",
            "%FF",
            "%ED%A0%80",
            "%F4%90%80%80",
            "%E0%A4%A",
            "%C3A",
            "%E2%82",
            "%F0%9F%98",
        ] {
            assert_eq!(ok(bad), None, "{bad} must not decode");
        }
    }

    #[test]
    fn undecodable_params_become_a_400() {
        let err = decode_param("%E0%A4%A").unwrap_err();
        let (status, body) = err.status_and_body();
        assert_eq!(status, 400);
        assert_eq!(
            body,
            serde_json::json!({"error": "BAD_REQUEST", "message": "Failed to decode param '%E0%A4%A'"})
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum H {
        ListCards,
        AddCard,
        PatchCard,
        DeleteCard,
        Clear,
        Skip,
    }

    fn routes() -> Vec<RouteDef<H>> {
        let r = |method, pattern, handler| RouteDef {
            method,
            pattern,
            handler,
        };
        vec![
            r("get", "/cards", H::ListCards),
            r("post", "/cards", H::AddCard),
            r("patch", "/cards/:id", H::PatchCard),
            r("post", "/ledger/:id/clear", H::Clear),
            r("delete", "/cards/:id", H::DeleteCard),
            r("post", "/recurring/:id/skips/:date", H::Skip),
        ]
    }

    fn outcome(method: &str, path: &str) -> String {
        match route_in_router(&routes(), method, path) {
            RouterOutcome::Matched { handler, params } => format!("{handler:?} {params:?}"),
            RouterOutcome::LayerError(err) => format!("error {}", err.status_and_body().0),
            RouterOutcome::NoMatch => "none".to_string(),
        }
    }

    #[test]
    fn routers_dispatch_by_method_and_decode_parameters() {
        assert_eq!(outcome("GET", "/cards"), "ListCards []");
        assert_eq!(outcome("HEAD", "/cards"), "ListCards []");
        assert_eq!(outcome("POST", "/cards/"), "AddCard []");
        assert_eq!(outcome("PATCH", "/cards/a%20b"), r#"PatchCard ["a b"]"#);
        assert_eq!(outcome("DELETE", "/cards/%2F"), r#"DeleteCard ["/"]"#);
        assert_eq!(
            outcome("POST", "/ledger/virtual%3Ax/clear"),
            r#"Clear ["virtual:x"]"#
        );
        assert_eq!(
            outcome("POST", "/recurring/r%2F1/skips/2026-01-01"),
            r#"Skip ["r/1", "2026-01-01"]"#
        );
        // Wrong method or unknown path: nothing matches.
        assert_eq!(outcome("GET", "/cards/x"), "none");
        assert_eq!(outcome("HEAD", "/ledger/x/clear"), "none");
        assert_eq!(outcome("PUT", "/cards"), "none");
        assert_eq!(outcome("GET", "/nothing"), "none");
        assert_eq!(outcome("GET", "//cards"), "none");
    }

    #[test]
    fn a_decode_failure_ends_the_router_whatever_the_method() {
        assert_eq!(outcome("GET", "/cards/%"), "error 400");
        assert_eq!(outcome("PATCH", "/cards/%"), "error 400");
        assert_eq!(outcome("PUT", "/cards/%E0%A4%A"), "error 400");
        assert_eq!(outcome("POST", "/ledger/%/clear"), "error 400");
        assert_eq!(outcome("GET", "/recurring/ok/skips/%"), "error 400");
        // Decoded fine but wrong method: a plain miss, not an error.
        assert_eq!(outcome("GET", "/cards/a%2Fb"), "none");
    }

    #[test]
    fn a_pending_error_blocks_later_matching_routes() {
        // The decode failure on the PATCH layer hides the (decodable) DELETE route? It cannot: both
        // layers see the same raw parameter. Use two patterns with different parameters instead.
        let routes = [
            RouteDef {
                method: "get",
                pattern: "/a/:x/:y",
                handler: 1u8,
            },
            RouteDef {
                method: "get",
                pattern: "/a/ok/:y",
                handler: 2u8,
            },
        ];
        match route_in_router(&routes, "GET", "/a/ok/%") {
            RouterOutcome::LayerError(_) => {}
            other => panic!("expected a layer error, got {other:?}"),
        }
        match route_in_router(&routes, "GET", "/a/ok/fine") {
            RouterOutcome::Matched { handler, .. } => assert_eq!(handler, 1),
            other => panic!("expected the first route, got {other:?}"),
        }
    }
}
