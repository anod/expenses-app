//! `express.json({ limit: '100kb' })`: body-parser 1.20 semantics on top of hyper bodies.
//!
//! The middleware sits in front of every route, so a body is parsed for every method and path
//! (malformed JSON is a `400` even on unknown routes); `OPTIONS` is answered before it runs. The
//! helpers follow the Node modules step by step: `type-is`/`media-typer` decide whether the body
//! is JSON, `content-type` yields the charset, `raw-body` enforces the limit and `iconv-lite`
//! decodes the bytes. Header values are matched as raw bytes (Node exposes them as latin1), so a
//! byte index equals the JS string index the original regular expressions work with.

use crate::error::ApiError;
use crate::http::{latin1, Req};
use crate::jsparse;
use crate::jsval::JsVal;
use axum::body::Body;
use http_body_util::BodyExt;
use regex::bytes::Regex;
use std::sync::OnceLock;
use std::time::Duration;

/// `bytes.parse('100kb')`.
pub const JSON_LIMIT: usize = 102_400;
/// How much of an unread request body is discarded before the response goes out; Node reads
/// the whole request ("dump") so the keep-alive connection stays usable.
const DRAIN_LIMIT: usize = 32 * 1024 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static regular expression"))
}

/// `media-typer` 0.3 type grammar, restricted to what can end up as `application/json` once
/// the structured-syntax suffix is split off (`json` or `json+` with an empty suffix).
fn json_type_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(&RE, r"(?-u)^ *application/json\+? *$")
}

/// `media-typer` 0.3 `paramRegExp`.
fn media_param_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"(?-u); *([!#$%&'*+\-.0-9A-Z^_`a-z|~]+) *= *("(?:[ !\x23-\x5b\x5d-\x7e\x80-\xff]|\\[\x20-\x7e])*"|[!#$%&'*+\-.0-9A-Z^_`a-z|~]+) *"#,
    )
}

/// `content-type` 1.0 `TYPE_REGEXP`.
fn charset_type_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r"(?-u)^[!#$%&'*+.^_`|~0-9A-Za-z\-]+/[!#$%&'*+.^_`|~0-9A-Za-z\-]+$",
    )
}

/// `content-type` 1.0 `PARAM_REGEXP`.
fn charset_param_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    regex(
        &RE,
        r#"(?-u); *([!#$%&'*+.^_`|~0-9A-Za-z\-]+) *= *("(?:[\x0b\x20\x21\x23-\x5b\x5d-\x7e\x80-\xff]|\\[\x0b\x20-\xff])*"|[!#$%&'*+.^_`|~0-9A-Za-z\-]+) *"#,
    )
}

/// `typeis.hasBody`: a `Transfer-Encoding` or a `Content-Length` header (even `0`).
pub fn has_body(req: &Req) -> bool {
    req.headers.contains_key("transfer-encoding") || req.headers.contains_key("content-length")
}

/// `typeis(req, 'application/json')`: parse the header with `media-typer`, drop the parameters,
/// re-format it and compare it with `application/json`. Any parsing error means "not JSON".
pub fn is_json_content_type(header: Option<&[u8]>) -> bool {
    let Some(header) = header.filter(|h| !h.is_empty()) else {
        return false;
    };
    let semicolon = header.iter().position(|b| *b == b';');
    let type_part = &header[..semicolon.unwrap_or(header.len())];
    if !json_type_re().is_match(&type_part.to_ascii_lowercase()) {
        return false;
    }
    let Some(mut index) = semicolon else {
        return true;
    };
    let params = media_param_re();
    while let Some(found) = params.find_at(header, index) {
        if found.start() != index {
            return false;
        }
        index += found.len();
    }
    index == header.len()
}

fn is_js_space(byte: u8) -> bool {
    matches!(byte, 0x09..=0x0D | 0x20 | 0xA0)
}

/// `String.prototype.trim` for a latin1 header value.
fn trim_js(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !is_js_space(*b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_js_space(*b))
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// `content-type.parse(req).parameters.charset`, lowercased; `None` when the header is missing,
/// invalid or has no charset parameter.
fn parse_charset(header: Option<&[u8]>) -> Option<String> {
    let header = header?;
    let semicolon = header.iter().position(|b| *b == b';');
    let type_part = trim_js(&header[..semicolon.unwrap_or(header.len())]);
    if !charset_type_re().is_match(type_part) {
        return None;
    }
    let mut charset: Option<Vec<u8>> = None;
    if let Some(mut index) = semicolon {
        let params = charset_param_re();
        while let Some(caps) = params.captures_at(header, index) {
            let whole = caps.get(0)?;
            if whole.start() != index {
                return None;
            }
            index += whole.len();
            let key = caps[1].to_ascii_lowercase();
            let mut value = caps[2].to_vec();
            if value.first() == Some(&b'"') {
                value = unescape_quoted(&value[1..value.len() - 1]);
            }
            if key == b"charset" {
                charset = Some(value);
            }
        }
        if index != header.len() {
            return None;
        }
    }
    charset.map(|value| latin1(&value).to_lowercase())
}

/// `value.replace(/\\([\u000b\u0020-\u00ff])/g, '$1')`.
fn unescape_quoted(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut i = 0;
    while i < value.len() {
        if value[i] == b'\\'
            && i + 1 < value.len()
            && (value[i + 1] == 0x0b || value[i + 1] >= 0x20)
        {
            out.push(value[i + 1]);
            i += 2;
        } else {
            out.push(value[i]);
            i += 1;
        }
    }
    out
}

/// body-parser's `getCharset(req) || 'utf-8'`.
pub fn charset_of(header: Option<&[u8]>) -> String {
    parse_charset(header)
        .filter(|charset| !charset.is_empty())
        .unwrap_or_else(|| "utf-8".to_string())
}

/// iconv-lite's `_canonicalizeEncoding`: lowercase, then strip `/:\d{4}$|[^0-9a-z]/g`.
pub fn canonical_encoding(name: &str) -> String {
    let lowered: Vec<char> = name.to_lowercase().chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lowered.len() {
        let c = lowered[i];
        if c == ':' && lowered.len() - i == 5 && lowered[i + 1..].iter().all(|d| d.is_ascii_digit())
        {
            break;
        }
        if c.is_ascii_digit() || c.is_ascii_lowercase() {
            out.push(c);
        }
        i += 1;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    Utf8,
    Utf16Le,
    Utf16Be,
    Utf16Auto,
}

/// The `utf-…` codecs iconv-lite 0.4 knows and this port implements (UTF-7 is not ported).
fn codec_for(canonical: &str) -> Option<Codec> {
    match canonical {
        "utf8" => Some(Codec::Utf8),
        "utf16le" => Some(Codec::Utf16Le),
        "utf16be" => Some(Codec::Utf16Be),
        "utf16" => Some(Codec::Utf16Auto),
        _ => None,
    }
}

fn units_le(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect()
}

fn units_be(bytes: &[u8]) -> Vec<u16> {
    bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect()
}

/// iconv-lite's `utf16` heuristic: a BOM wins, otherwise count ASCII-looking code units.
fn detect_utf16(bytes: &[u8]) -> Codec {
    if bytes.len() >= 2 {
        if bytes[0] == 0xFE && bytes[1] == 0xFF {
            return Codec::Utf16Be;
        }
        if bytes[0] == 0xFF && bytes[1] == 0xFE {
            return Codec::Utf16Le;
        }
        let len = (bytes.len() - bytes.len() % 2).min(64);
        let (mut little, mut big) = (0, 0);
        for pair in bytes[..len].chunks_exact(2) {
            if pair[0] == 0 && pair[1] != 0 {
                big += 1;
            }
            if pair[0] != 0 && pair[1] == 0 {
                little += 1;
            }
        }
        if big > little {
            return Codec::Utf16Be;
        }
    }
    Codec::Utf16Le
}

/// Decodes the body to UTF-16 code units (lone surrogates survive, as in a JS string) and strips
/// one leading BOM, like iconv-lite's `StripBOM` wrapper.
fn decode(codec: Codec, bytes: &[u8]) -> Vec<u16> {
    let mut units = match codec {
        Codec::Utf8 => String::from_utf8_lossy(bytes).encode_utf16().collect(),
        Codec::Utf16Le => units_le(bytes),
        Codec::Utf16Be => units_be(bytes),
        Codec::Utf16Auto => match detect_utf16(bytes) {
            Codec::Utf16Be => units_be(bytes),
            _ => units_le(bytes),
        },
    };
    if units.first() == Some(&0xFEFF) {
        units.remove(0);
    }
    units
}

fn unsupported_charset(charset: &str) -> ApiError {
    ApiError::client(
        415,
        format!("unsupported charset \"{}\"", charset.to_uppercase()),
    )
}

fn too_large() -> ApiError {
    ApiError::client(413, "request entity too large")
}

/// Reads and discards what is left of a request body so the response is not lost to a reset
/// connection. Bounded in size and time.
pub async fn drain(mut body: Body) {
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        let mut total = 0usize;
        while let Some(Ok(frame)) = body.frame().await {
            if let Some(data) = frame.data_ref() {
                total += data.len();
                if total > DRAIN_LIMIT {
                    break;
                }
            }
        }
    })
    .await;
}

/// `express.json({ limit: '100kb' })` followed by `req.body = req.body || {}`.
///
/// `Ok` carries `req.body` (an empty object when the body is absent or not JSON); `Err` is what
/// body-parser passes to the error handler.
pub async fn read_json_body(req: &Req, mut body: Body) -> Result<JsVal, ApiError> {
    if !has_body(req) {
        return Ok(JsVal::empty_object());
    }
    let content_type = req.header_bytes("content-type");
    if !is_json_content_type(content_type.as_deref()) {
        drain(body).await;
        return Ok(JsVal::empty_object());
    }

    let charset = charset_of(content_type.as_deref());
    if !charset.starts_with("utf-") {
        drain(body).await;
        return Err(unsupported_charset(&charset));
    }

    let content_encoding = req
        .header("content-encoding")
        .filter(|value| !value.is_empty())
        .map_or_else(|| "identity".to_string(), |value| value.to_lowercase());
    if content_encoding != "identity" {
        drain(body).await;
        return Err(ApiError::client(
            415,
            format!("unsupported content encoding \"{content_encoding}\""),
        ));
    }

    let declared = req
        .header("content-length")
        .and_then(|value| value.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > JSON_LIMIT as u64) {
        drain(body).await;
        return Err(too_large());
    }

    let Some(codec) = codec_for(&canonical_encoding(&charset)) else {
        drain(body).await;
        return Err(unsupported_charset(&charset));
    };

    let mut received: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            return Err(ApiError::client(400, "request aborted"));
        };
        if let Some(data) = frame.data_ref() {
            if received.len() + data.len() > JSON_LIMIT {
                drain(body).await;
                return Err(too_large());
            }
            received.extend_from_slice(data);
        }
    }
    if declared.is_some_and(|length| length != received.len() as u64) {
        return Err(ApiError::client(
            400,
            "request size did not match content length",
        ));
    }

    jsparse::parse_body_text(&decode(codec, &received))
        .map_err(|message| ApiError::client(400, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    fn req(headers: &[(&str, &str)]) -> Req {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_bytes(value.as_bytes()).unwrap(),
            );
        }
        Req {
            method: "PATCH".into(),
            path: "/api/account".into(),
            query: String::new(),
            headers: map,
        }
    }

    fn json_req(extra: &[(&str, &str)], length: usize) -> Req {
        let length = length.to_string();
        let mut headers = vec![
            ("content-type", "application/json"),
            ("content-length", length.as_str()),
        ];
        headers.extend_from_slice(extra);
        req(&headers)
    }

    async fn read(req: &Req, bytes: Vec<u8>) -> Result<JsVal, ApiError> {
        read_json_body(req, Body::from(bytes)).await
    }

    fn message_of(err: ApiError) -> (u16, String) {
        let (status, body) = err.status_and_body();
        (status, body["message"].as_str().unwrap_or("").to_string())
    }

    #[test]
    fn json_type_follows_type_is() {
        let json = |v: &str| is_json_content_type(Some(v.as_bytes()));
        assert!(json("application/json"));
        assert!(json("Application/JSON"));
        assert!(json("application/json; charset=utf-8"));
        assert!(json("application/json;charset=utf-8"));
        assert!(json("application/json ; charset=utf-8"));
        assert!(json("application/json; charset=\"utf-8\"; x=y"));
        assert!(json(" application/json"));
        assert!(json("application/json+"));
        assert!(!json("application/json;"));
        assert!(!json("application/json; charset"));
        assert!(!json("application/json; ; charset=utf-8"));
        assert!(!json("application/json; charset=utf-8; bad"));
        assert!(!json("application/json\t"));
        assert!(!json("application/vnd.api+json"));
        assert!(!json("application/ld+json"));
        assert!(!json("application/json++"));
        assert!(!json("text/plain"));
        assert!(!json("garbage"));
        assert!(!json(""));
        assert!(!is_json_content_type(None));
    }

    #[test]
    fn charset_follows_content_type() {
        let charset = |v: &str| charset_of(Some(v.as_bytes()));
        assert_eq!(charset("application/json"), "utf-8");
        assert_eq!(charset("application/json; charset=UTF-8"), "utf-8");
        assert_eq!(charset("application/json; charset=latin1"), "latin1");
        assert_eq!(charset("application/json; charset=\"UTF-16\""), "utf-16");
        assert_eq!(charset("application/json; charset=\"\""), "utf-8");
        assert_eq!(
            charset("application/json; a=b; charset=x; charset=utf-16"),
            "utf-16"
        );
        assert_eq!(charset("application/json; charset=\"u\\tf-8\""), "utf-8");
        // A malformed header is ignored, not rejected.
        assert_eq!(charset("application/json; charset"), "utf-8");
        assert_eq!(charset("application/json; charset=latin1;"), "utf-8");
        assert_eq!(charset_of(None), "utf-8");
    }

    #[test]
    fn encodings_are_canonicalised_like_iconv_lite() {
        assert_eq!(canonical_encoding("utf-8"), "utf8");
        assert_eq!(canonical_encoding("utf-16-le"), "utf16le");
        assert_eq!(canonical_encoding("utf-8:2022"), "utf8");
        assert_eq!(canonical_encoding("utf-8:20221"), "utf820221");
        assert_eq!(canonical_encoding("utf-8 "), "utf8");
        assert_eq!(codec_for("utf8"), Some(Codec::Utf8));
        assert_eq!(codec_for("utf16"), Some(Codec::Utf16Auto));
        assert_eq!(codec_for("utf7"), None);
        assert_eq!(codec_for("utf32"), None);
    }

    #[test]
    fn utf16_is_detected_from_the_bom_or_the_ascii_pattern() {
        let le = |s: &str| {
            s.encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect::<Vec<u8>>()
        };
        let be = |s: &str| {
            s.encode_utf16()
                .flat_map(|u| u.to_be_bytes())
                .collect::<Vec<u8>>()
        };
        let text = |units: Vec<u16>| String::from_utf16(&units).unwrap();
        let mut bom_le = vec![0xFF, 0xFE];
        bom_le.extend(le("{}"));
        assert_eq!(text(decode(Codec::Utf16Auto, &bom_le)), "{}");
        let mut bom_be = vec![0xFE, 0xFF];
        bom_be.extend(be("{}"));
        assert_eq!(text(decode(Codec::Utf16Auto, &bom_be)), "{}");
        assert_eq!(
            text(decode(Codec::Utf16Auto, &be("{\"a\":1}"))),
            "{\"a\":1}"
        );
        assert_eq!(
            text(decode(Codec::Utf16Auto, &le("{\"a\":1}"))),
            "{\"a\":1}"
        );
        // No evidence either way: little endian, as in iconv-lite.
        assert_eq!(decode(Codec::Utf16Auto, &[0x41]), Vec::<u16>::new());
        // A trailing odd byte is dropped; a BOM is stripped once.
        assert_eq!(
            decode(Codec::Utf16Le, &[0xFF, 0xFE, 0x41, 0x00, 0x42]),
            vec![0x41]
        );
        assert_eq!(
            decode(Codec::Utf8, &[0xEF, 0xBB, 0xBF, b'{', b'}']),
            vec![b'{' as u16, b'}' as u16]
        );
        assert_eq!(decode(Codec::Utf8, &[0xFF]), vec![0xFFFD]);
        // Lone surrogates survive.
        assert_eq!(decode(Codec::Utf16Le, &[0x00, 0xD8]), vec![0xD800]);
    }

    #[tokio::test]
    async fn requests_without_a_body_or_json_type_get_an_empty_object() {
        let none = read(&req(&[]), b"ignored".to_vec()).await.unwrap();
        assert_eq!(none.to_value(), serde_json::json!({}));
        let text = read(
            &req(&[("content-type", "text/plain"), ("content-length", "5")]),
            b"{bad!".to_vec(),
        )
        .await
        .unwrap();
        assert_eq!(text.to_value(), serde_json::json!({}));
        let empty = read(&json_req(&[], 0), Vec::new()).await.unwrap();
        assert_eq!(empty.to_value(), serde_json::json!({}));
    }

    #[tokio::test]
    async fn json_bodies_are_parsed_strictly() {
        let ok = read(&json_req(&[], 7), br#"{"a":1}"#.to_vec())
            .await
            .unwrap();
        assert_eq!(ok.to_value(), serde_json::json!({"a": 1.0}));
        let arr = read(&json_req(&[], 2), b"[]".to_vec()).await.unwrap();
        assert_eq!(arr.to_value(), serde_json::json!([]));
        let bad = read(&json_req(&[], 4), b"{bad".to_vec()).await.unwrap_err();
        assert_eq!(
            message_of(bad),
            (
                400,
                "Expected property name or '}' in JSON at position 1 (line 1 column 2)".to_string()
            )
        );
        let scalar = read(&json_req(&[], 4), b"null".to_vec()).await.unwrap_err();
        assert_eq!(
            message_of(scalar),
            (
                400,
                "Unexpected token 'n', \"null\" is not valid JSON".to_string()
            )
        );
        let truncated = read(&json_req(&[], 1), b"{".to_vec()).await.unwrap_err();
        assert_eq!(message_of(truncated).0, 400);
    }

    #[tokio::test]
    async fn charset_and_encoding_are_checked_before_the_body_is_read() {
        let latin = req(&[
            ("content-type", "application/json; charset=latin1"),
            ("content-length", "2"),
        ]);
        assert_eq!(
            message_of(read(&latin, b"{}".to_vec()).await.unwrap_err()),
            (415, "unsupported charset \"LATIN1\"".to_string())
        );
        let no_dash = req(&[
            ("content-type", "application/json; charset=utf8"),
            ("content-length", "2"),
        ]);
        assert_eq!(
            message_of(read(&no_dash, b"{}".to_vec()).await.unwrap_err()).0,
            415
        );
        let utf32 = req(&[
            ("content-type", "application/json; charset=utf-32"),
            ("content-length", "2"),
        ]);
        assert_eq!(
            message_of(read(&utf32, b"{}".to_vec()).await.unwrap_err()),
            (415, "unsupported charset \"UTF-32\"".to_string())
        );
        let brotli = json_req(&[("content-encoding", "br")], 2);
        assert_eq!(
            message_of(read(&brotli, b"{}".to_vec()).await.unwrap_err()),
            (415, "unsupported content encoding \"br\"".to_string())
        );
        let identity = json_req(&[("content-encoding", "Identity")], 2);
        assert!(read(&identity, b"{}".to_vec()).await.is_ok());
    }

    #[tokio::test]
    async fn utf16_bodies_are_decoded_before_parsing() {
        let units: Vec<u8> = "{\"a\":1}"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let request = req(&[
            ("content-type", "application/json; charset=utf-16le"),
            ("content-length", &units.len().to_string()),
        ]);
        assert_eq!(
            read(&request, units).await.unwrap().to_value(),
            serde_json::json!({"a": 1.0})
        );
        // A UTF-8 body read as UTF-16 is garbage, reported with the decoded text (golden `ct:json-charset-utf16`).
        let garbage = req(&[
            ("content-type", "application/json; charset=utf-16"),
            ("content-length", "19"),
        ]);
        let err = read(&garbage, br#"{"bankBalance":"x"}"#.to_vec())
            .await
            .unwrap_err();
        assert_eq!(
            message_of(err),
            (
                400,
                "Unexpected token '≻', \"≻慢歮慂慬据≥∺≸\" is not valid JSON".to_string()
            )
        );
    }

    #[tokio::test]
    async fn the_limit_applies_to_declared_and_streamed_sizes() {
        let too_big = vec![b' '; JSON_LIMIT + 1];
        let declared = json_req(&[], too_big.len());
        assert_eq!(
            message_of(read(&declared, too_big.clone()).await.unwrap_err()),
            (413, "request entity too large".to_string())
        );
        // Chunked: no Content-Length, so the size is only known while reading.
        let chunked = req(&[
            ("content-type", "application/json"),
            ("transfer-encoding", "chunked"),
        ]);
        assert_eq!(
            message_of(read(&chunked, too_big).await.unwrap_err()),
            (413, "request entity too large".to_string())
        );
        let mut exact = vec![b' '; JSON_LIMIT];
        exact[0] = b'[';
        exact[JSON_LIMIT - 1] = b']';
        assert_eq!(
            read(&chunked, exact).await.unwrap().to_value(),
            serde_json::json!([])
        );
    }

    #[tokio::test]
    async fn a_short_body_does_not_match_its_declared_length() {
        let request = json_req(&[], 10);
        assert_eq!(
            message_of(read(&request, b"{}".to_vec()).await.unwrap_err()),
            (400, "request size did not match content length".to_string())
        );
    }
}
