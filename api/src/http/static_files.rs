//! `express.static` and the SPA fallback (`SERVE_SPA`).
//!
//! A port of what `server.ts` assembles out of `serve-static` 1.16.3,
//! `send` 0.19.2 (also behind Express' `res.sendFile`), `range-parser` 1.2.1,
//! `mime` 1.6.0, `etag`/`fresh` and `finalhandler`:
//!
//! 1. `express.static(spaDir, { index: false, maxAge: '1y', fallthrough: true })`
//!    whose `setHeaders` marks the service-worker files and manifest `no-cache`;
//! 2. a `GET /.*/` fallback that sends `index.html` for extension-less paths.
//!
//! Everything here is blocking file-system work, so callers run [`Spa::serve`]
//! on a blocking thread. Responses are fully buffered.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use serde_json::json;

use super::express::decode_uri_component;
use super::{
    apply_no_store, encode_url, escape_html, is_fresh, not_found_page, parse_token_list, weak_etag,
    Out, Req,
};
use crate::core_bridge::js_date_parse;
use crate::jsfmt;
use crate::zod::is_js_whitespace;

const SLASH: u16 = b'/' as u16;
const DOT: u16 = b'.' as u16;

/// `maxAge: '1y'` as `send` sees it (`ms('1y')` capped at 365 days), in seconds.
const STATIC_MAX_AGE_SECONDS: u64 = 31_536_000;

/// Files `server.ts` serves with `Cache-Control: no-cache`.
const NO_CACHE_FILES: [&str; 5] = [
    "ngsw-worker.js",
    "safety-worker.js",
    "worker-basic.min.js",
    "ngsw.json",
    "manifest.webmanifest",
];

const DEFAULT_MIME: &str = "application/octet-stream";

/// The largest time value a JS `Date` can hold.
const MAX_TIME_MS: f64 = 8.64e15;

#[derive(Debug, Clone)]
pub struct Spa {
    root: String,
}

#[derive(Debug, Clone)]
struct Failure {
    status: u16,
    code: Option<String>,
    message: String,
}

impl Failure {
    /// An `http-errors` error created without a cause: no `code`.
    fn client(status: u16, message: &str) -> Self {
        Self {
            status,
            code: None,
            message: message.to_string(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Static,
    Fallback,
}

enum Piped {
    Sent,
    Directory,
    /// `after_file` mirrors serve-static's `forwardError`: once `send` emitted
    /// its `file` event every error goes to the error handler.
    Fail {
        failure: Failure,
        after_file: bool,
    },
}

#[derive(Debug, PartialEq)]
enum Ranges {
    /// range-parser's `-1`.
    Unsatisfiable,
    /// range-parser's `-2`, or a stale `If-Range`: serve the whole file.
    Malformed,
    List(Vec<(u64, u64)>),
}

impl Spa {
    /// `root` is `resolve(repoRoot, SPA_DIR)`; it is normalised again the way
    /// `send` does (`path.resolve`).
    pub fn new(root: &str) -> Self {
        let absolute = if root.starts_with('/') {
            root.to_string()
        } else {
            let cwd = std::env::current_dir()
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/".to_string());
            format!("{cwd}/{root}")
        };
        let normalized = from_utf16(&posix_normalize(&to_utf16(&absolute)));
        let trimmed = if normalized.len() > 1 {
            normalized.trim_end_matches('/')
        } else {
            normalized.as_str()
        };
        Self {
            root: if trimmed.is_empty() {
                "/".to_string()
            } else {
                trimmed.to_string()
            },
        }
    }

    /// Answers one GET/HEAD request that no earlier route claimed.
    /// `mounted` is true for requests under the `/api` mount, which strips the
    /// conditional request headers and presets the no-store response headers.
    pub fn serve(&self, req: &Req, mounted: bool) -> Out {
        if req.method != "GET" && req.method != "HEAD" {
            return not_found_page(&req.method, &req.path);
        }
        let mut effective = req.clone();
        let mut base = Out::new(200);
        if mounted {
            effective.headers.remove("if-none-match");
            effective.headers.remove("if-modified-since");
            apply_no_store(&mut base);
        }

        let mut out = base.clone();
        let forwarded = match self.pipe(&effective, &mut out, &req.path, Layer::Static) {
            Piped::Sent => return out,
            Piped::Directory if !req.path.ends_with('/') => {
                return redirect_directory(out, &req.path, &req.query);
            }
            Piped::Directory => None,
            Piped::Fail {
                failure,
                after_file,
            } => (after_file || failure.status >= 500).then_some(failure),
        };
        if let Some(failure) = forwarded {
            render_failure(&mut out, &failure);
            return out;
        }

        if req.path.starts_with("/api/") || req.path == "/healthz" || has_extension(&req.path) {
            return not_found_page(&req.method, &req.path);
        }
        let mut out = base;
        out.set("cache-control", "no-cache");
        match self.pipe(&effective, &mut out, "index.html", Layer::Fallback) {
            Piped::Sent => out,
            Piped::Directory => {
                let failure = Failure {
                    status: 500,
                    code: Some("EISDIR".to_string()),
                    message: "EISDIR, read".to_string(),
                };
                render_failure(&mut out, &failure);
                out
            }
            Piped::Fail { failure, .. } => {
                render_failure(&mut out, &failure);
                out
            }
        }
    }

    /// `normalize(join(root, rel))`.
    fn join_normalized(&self, rel: &str) -> String {
        let joined = if rel.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{}", self.root, rel)
        };
        from_utf16(&posix_normalize(&to_utf16(&joined)))
    }

    /// `SendStream.prototype.pipe` plus `sendFile`/`send` for one raw
    /// (still percent-encoded) path.
    fn pipe(&self, req: &Req, out: &mut Out, raw_path: &str, layer: Layer) -> Piped {
        let pre = |failure: Failure| Piped::Fail {
            failure,
            after_file: false,
        };
        let Some(decoded) = decode_uri_component(raw_path) else {
            return pre(Failure::client(400, "Bad Request"));
        };
        if decoded.contains('\0') {
            return pre(Failure::client(400, "Bad Request"));
        }
        let rel = if decoded.is_empty() {
            String::new()
        } else {
            relative_path(&decoded)
        };
        if up_path(&rel) {
            return pre(Failure::client(403, "Forbidden"));
        }
        if dot_ignored(&rel) {
            return pre(Failure::client(404, "Not Found"));
        }

        let full = self.join_normalized(&rel);
        let meta = match fs::metadata(&full) {
            Ok(meta) => meta,
            Err(err) => return pre(fs_failure(Some(&full), &err, "stat")),
        };
        if meta.is_dir() {
            return Piped::Directory;
        }
        if full.ends_with('/') {
            return pre(Failure::client(404, "Not Found"));
        }
        let max_age = match layer {
            Layer::Static => STATIC_MAX_AGE_SECONDS,
            Layer::Fallback => 0,
        };
        match send_file(req, out, &full, &meta, max_age, layer) {
            Ok(()) => Piped::Sent,
            Err(failure) => Piped::Fail {
                failure,
                after_file: true,
            },
        }
    }
}

/// `SendStream.prototype.send` from the `file` event on.
fn send_file(
    req: &Req,
    out: &mut Out,
    path: &str,
    meta: &fs::Metadata,
    max_age: u64,
    layer: Layer,
) -> Result<(), Failure> {
    if layer == Layer::Static {
        apply_static_headers(out, path);
    }
    let size = meta.len();
    let time = stat_time(meta);
    if is_blank(out, "accept-ranges") {
        out.set("accept-ranges", "bytes");
    }
    if is_blank(out, "cache-control") {
        out.set("cache-control", &format!("public, max-age={max_age}"));
    }
    if is_blank(out, "last-modified") {
        out.set("last-modified", &last_modified_text(time));
    }
    if is_blank(out, "etag") {
        out.set("etag", &stat_etag(size, time));
    }
    if is_blank(out, "content-type") {
        out.set("content-type", &content_type_for(path));
    }

    let etag = out.get("etag").map(str::to_string);
    let last_modified = out.get("last-modified").map(str::to_string);

    let conditional = [
        "if-match",
        "if-unmodified-since",
        "if-none-match",
        "if-modified-since",
    ]
    .iter()
    .any(|name| header_value(req, name).is_some());
    if conditional {
        if is_precondition_failure(req, etag.as_deref(), last_modified.as_deref()) {
            return Err(Failure::client(412, "Precondition Failed"));
        }
        if is_fresh(req, etag.as_deref(), last_modified.as_deref()) {
            let content_headers: Vec<String> = out
                .headers
                .keys()
                .map(|name| name.as_str().to_string())
                .filter(|name| name.starts_with("content-"))
                .collect();
            for name in content_headers {
                out.remove(&name);
            }
            out.status = 304;
            out.body.clear();
            return Ok(());
        }
    }

    let mut len = size;
    let mut offset = 0u64;
    if let Some(range) = req.header("range") {
        if range.trim_start_matches(' ').starts_with("bytes=") {
            let mut parsed = parse_range(len, &range);
            if !is_range_fresh(req, etag.as_deref(), last_modified.as_deref()) {
                parsed = Ranges::Malformed;
            }
            match parsed {
                Ranges::Unsatisfiable => {
                    out.set("content-range", &format!("bytes */{len}"));
                    return Err(Failure::client(416, "Range Not Satisfiable"));
                }
                Ranges::List(ranges) if ranges.len() == 1 => {
                    let (start, end) = ranges[0];
                    out.status = 206;
                    out.set("content-range", &format!("bytes {start}-{end}/{len}"));
                    offset += start;
                    len = end - start + 1;
                }
                _ => {}
            }
        }
    }

    out.set("content-length", &len.to_string());
    if req.is_head() {
        return Ok(());
    }
    let bytes = read_range(path, offset, len)?;
    if bytes.len() as u64 != len {
        out.set("content-length", &bytes.len().to_string());
    }
    out.body = bytes;
    Ok(())
}

/// serve-static's `setHeaders` from `server.ts`.
fn apply_static_headers(out: &mut Out, path: &str) {
    let base = path
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or_default();
    if NO_CACHE_FILES.contains(&base) {
        out.set("cache-control", "no-cache");
    }
    if base == "manifest.webmanifest" {
        out.set("content-type", "application/manifest+json; charset=utf-8");
    }
}

/// `!res.getHeader(name)`.
fn is_blank(out: &Out, name: &str) -> bool {
    out.get(name).map_or(true, str::is_empty)
}

/// A request header only when it is truthy in JS (present and non-empty).
fn header_value(req: &Req, name: &str) -> Option<String> {
    req.header(name).filter(|value| !value.is_empty())
}

/// `parseHttpDate`: `NaN` for a missing, empty or unparsable date.
fn parse_http_date(value: Option<&str>) -> f64 {
    match value {
        Some(text) if !text.is_empty() => js_date_parse(text).unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

fn is_precondition_failure(req: &Req, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    if let Some(matches) = header_value(req, "if-match") {
        let Some(etag) = etag.filter(|tag| !tag.is_empty()) else {
            return true;
        };
        if matches == "*" {
            return false;
        }
        let weak = format!("W/{etag}");
        return parse_token_list(&matches)
            .iter()
            .all(|token| token != etag && *token != weak && format!("W/{token}") != etag);
    }
    let unmodified_since = parse_http_date(header_value(req, "if-unmodified-since").as_deref());
    if !unmodified_since.is_nan() {
        let modified = parse_http_date(last_modified);
        return modified.is_nan() || modified > unmodified_since;
    }
    false
}

fn is_range_fresh(req: &Req, etag: Option<&str>, last_modified: Option<&str>) -> bool {
    let Some(if_range) = header_value(req, "if-range") else {
        return true;
    };
    if if_range.contains('"') {
        return etag.is_some_and(|tag| !tag.is_empty() && if_range.contains(tag));
    }
    parse_http_date(last_modified) <= parse_http_date(Some(&if_range))
}

/// `range-parser` 1.2.1 with `{ combine: true }`.
fn parse_range(size: u64, header: &str) -> Ranges {
    let Some(equals) = header.find('=') else {
        return Ranges::Malformed;
    };
    let size = size as f64;
    let mut ranges: Vec<(f64, f64)> = Vec::new();
    for item in header[equals + 1..].split(',') {
        let mut pieces = item.split('-');
        let mut start = parse_int10(pieces.next().unwrap_or(""));
        let mut end = pieces.next().map_or(f64::NAN, parse_int10);
        if start.is_nan() {
            start = size - end;
            end = size - 1.0;
        } else if end.is_nan() {
            end = size - 1.0;
        }
        if end > size - 1.0 {
            end = size - 1.0;
        }
        if start.is_nan() || end.is_nan() || start > end || start < 0.0 {
            continue;
        }
        ranges.push((start, end));
    }
    if ranges.is_empty() {
        return Ranges::Unsatisfiable;
    }

    let mut ordered: Vec<(f64, f64, usize)> = ranges
        .iter()
        .enumerate()
        .map(|(index, (start, end))| (*start, *end, index))
        .collect();
    ordered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut last = 0;
    for next in 1..ordered.len() {
        let range = ordered[next];
        let current = ordered[last];
        if range.0 > current.1 + 1.0 {
            last += 1;
            ordered[last] = range;
        } else if range.1 > current.1 {
            ordered[last].1 = range.1;
            ordered[last].2 = current.2.min(range.2);
        }
    }
    ordered.truncate(last + 1);
    ordered.sort_by_key(|range| range.2);
    Ranges::List(
        ordered
            .iter()
            .map(|(start, end, _)| (*start as u64, *end as u64))
            .collect(),
    )
}

/// `parseInt(text, 10)`.
fn parse_int10(text: &str) -> f64 {
    let trimmed = text.trim_start_matches(is_js_whitespace);
    let (negative, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .map_or(rest, |end| &rest[..end]);
    if digits.is_empty() {
        return f64::NAN;
    }
    let value = digits.parse::<f64>().unwrap_or(f64::INFINITY);
    if negative {
        -value
    } else {
        value
    }
}

fn read_range(path: &str, offset: u64, len: u64) -> Result<Vec<u8>, Failure> {
    let mut file = fs::File::open(path).map_err(|err| fs_failure(Some(path), &err, "open"))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|err| fs_failure(None, &err, "read"))?;
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(|err| fs_failure(None, &err, "read"))?;
    Ok(bytes)
}

/// libuv's name and message for the errno values a static server can meet.
fn errno_info(errno: i32) -> Option<(&'static str, &'static str)> {
    Some(match errno {
        1 => ("EPERM", "operation not permitted"),
        2 => ("ENOENT", "no such file or directory"),
        5 => ("EIO", "i/o error"),
        6 => ("ENXIO", "no such device or address"),
        9 => ("EBADF", "bad file descriptor"),
        12 => ("ENOMEM", "not enough memory"),
        13 => ("EACCES", "permission denied"),
        16 => ("EBUSY", "resource busy or locked"),
        19 => ("ENODEV", "no such device"),
        20 => ("ENOTDIR", "not a directory"),
        21 => ("EISDIR", "illegal operation on a directory"),
        22 => ("EINVAL", "invalid argument"),
        23 => ("ENFILE", "file table overflow"),
        24 => ("EMFILE", "too many open files"),
        28 => ("ENOSPC", "no space left on device"),
        30 => ("EROFS", "read-only file system"),
        36 => ("ENAMETOOLONG", "name too long"),
        40 => ("ELOOP", "too many symbolic links encountered"),
        75 => ("EOVERFLOW", "value too large for defined data type"),
        _ => return None,
    })
}

/// `send`'s `onStatError`: a missing path is 404, anything else 500; the
/// message and `code` are Node's.
fn fs_failure(path: Option<&str>, err: &std::io::Error, syscall: &str) -> Failure {
    let (code, description) = err
        .raw_os_error()
        .and_then(errno_info)
        .unwrap_or(("UNKNOWN", "unknown error"));
    let status = match code {
        "ENOENT" | "ENAMETOOLONG" | "ENOTDIR" => 404,
        _ => 500,
    };
    let message = match path {
        Some(path) => format!("{code}: {description}, {syscall} '{path}'"),
        None => format!("{code}: {description}, {syscall}"),
    };
    Failure {
        status,
        code: Some(code.to_string()),
        message,
    }
}

/// `errorHandler.ts` for an error raised below the SPA layers: the headers set
/// so far stay, and the JSON body gets Express' `res.send` treatment.
fn render_failure(out: &mut Out, failure: &Failure) {
    let client_error = (400..500).contains(&failure.status);
    let (status, code) = if client_error {
        let code = failure
            .code
            .as_deref()
            .filter(|code| !code.is_empty())
            .unwrap_or("BAD_REQUEST");
        (failure.status, code.to_string())
    } else {
        tracing::error!(status = failure.status, error = %failure.message, "request failed");
        (500, "INTERNAL_ERROR".to_string())
    };
    let body =
        jsfmt::to_vec(&json!({ "error": code, "message": failure.message })).unwrap_or_default();
    let content_type = match out.get("content-type") {
        Some(existing) if !existing.is_empty() => set_charset(existing),
        _ => "application/json; charset=utf-8".to_string(),
    };
    out.status = status;
    out.set("content-type", &content_type);
    out.set("content-length", &body.len().to_string());
    if is_blank(out, "etag") {
        out.set("etag", &weak_etag(&body));
    }
    out.body = body;
}

/// `setCharset(type, 'utf-8')` from Express' `res.send`.
fn set_charset(content_type: &str) -> String {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    format!("{media}; charset=utf-8")
}

/// serve-static's directory listener for a path without a trailing slash.
fn redirect_directory(mut out: Out, path: &str, query: &str) -> Out {
    let pathname = collapse_leading_slashes(&format!("{path}/"));
    let target = if query.is_empty() {
        pathname
    } else {
        format!("{pathname}?{query}")
    };
    let location = encode_url(&target);
    let document = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>Redirecting</title>\n</head>\n<body>\n<pre>Redirecting to {}</pre>\n\
         </body>\n</html>\n",
        escape_html(&location)
    );
    out.status = 301;
    out.set("content-type", "text/html; charset=UTF-8");
    out.set("content-length", &document.len().to_string());
    out.set("content-security-policy", "default-src 'none'");
    out.set("x-content-type-options", "nosniff");
    out.set("location", &location);
    out.body = document.into_bytes();
    out
}

fn collapse_leading_slashes(text: &str) -> String {
    let slashes = text.bytes().take_while(|&byte| byte == b'/').count();
    if slashes > 1 {
        format!("/{}", &text[slashes..])
    } else {
        text.to_string()
    }
}

/// The fallback's `/\.[a-zA-Z0-9]{1,8}$/` test on the raw path.
fn has_extension(path: &str) -> bool {
    path.rfind('.').is_some_and(|dot| {
        let tail = &path[dot + 1..];
        (1..=8).contains(&tail.len()) && tail.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// `normalize('./' + path)`: the form `send` matches against its root.
fn relative_path(decoded: &str) -> String {
    let mut units = vec![DOT, SLASH];
    units.extend(decoded.encode_utf16());
    from_utf16(&posix_normalize(&units))
}

/// `/(?:^|[\\/])\.\.(?:[\\/]|$)/`.
fn up_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_separator = |byte: u8| byte == b'/' || byte == b'\\';
    (0..bytes.len().saturating_sub(1)).any(|at| {
        bytes[at] == b'.'
            && bytes[at + 1] == b'.'
            && (at == 0 || is_separator(bytes[at - 1]))
            && (at + 2 == bytes.len() || is_separator(bytes[at + 2]))
    })
}

/// send's legacy dotfile rule: a dot segment only hides the file when it is
/// the last segment.
fn dot_ignored(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    parts
        .iter()
        .any(|part| part.len() > 1 && part.starts_with('.'))
        && parts.last().is_some_and(|part| part.starts_with('.'))
}

fn to_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn from_utf16(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// Node's `path.posix.normalize`, on UTF-16 code units like Node's.
fn posix_normalize(path: &[u16]) -> Vec<u16> {
    if path.is_empty() {
        return vec![DOT];
    }
    let absolute = path[0] == SLASH;
    let trailing = path[path.len() - 1] == SLASH;
    let mut normalized = normalize_string(path, !absolute);
    if normalized.is_empty() {
        if absolute {
            return vec![SLASH];
        }
        return if trailing {
            vec![DOT, SLASH]
        } else {
            vec![DOT]
        };
    }
    if trailing {
        normalized.push(SLASH);
    }
    if absolute {
        let mut prefixed = vec![SLASH];
        prefixed.extend(normalized);
        prefixed
    } else {
        normalized
    }
}

/// Node's `normalizeString(path, allowAboveRoot, '/', isPosixPathSeparator)`.
fn normalize_string(path: &[u16], allow_above_root: bool) -> Vec<u16> {
    let mut res: Vec<u16> = Vec::new();
    let mut last_segment_length: i64 = 0;
    let mut last_slash: i64 = -1;
    let mut dots: i64 = 0;
    let mut code: u16 = 0;
    let mut i = 0usize;
    while i <= path.len() {
        if i < path.len() {
            code = path[i];
        } else if code == SLASH {
            break;
        } else {
            code = SLASH;
        }

        if code == SLASH {
            if last_slash == i as i64 - 1 || dots == 1 {
                // collapse repeated separators and `.` segments
            } else if dots == 2 {
                let mut handled = false;
                let ends_with_dots =
                    res.len() >= 2 && res[res.len() - 1] == DOT && res[res.len() - 2] == DOT;
                if res.len() < 2 || last_segment_length != 2 || !ends_with_dots {
                    if res.len() > 2 {
                        match res.iter().rposition(|&unit| unit == SLASH) {
                            None => {
                                res.clear();
                                last_segment_length = 0;
                            }
                            Some(slash) => {
                                res.truncate(slash);
                                let previous = res
                                    .iter()
                                    .rposition(|&unit| unit == SLASH)
                                    .map_or(-1, |at| at as i64);
                                last_segment_length = res.len() as i64 - 1 - previous;
                            }
                        }
                        last_slash = i as i64;
                        dots = 0;
                        handled = true;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i as i64;
                        dots = 0;
                        handled = true;
                    }
                }
                if handled {
                    i += 1;
                    continue;
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(SLASH);
                    }
                    res.push(DOT);
                    res.push(DOT);
                    last_segment_length = 2;
                }
            } else {
                if !res.is_empty() {
                    res.push(SLASH);
                }
                res.extend_from_slice(&path[(last_slash + 1) as usize..i]);
                last_segment_length = i as i64 - last_slash - 1;
            }
            last_slash = i as i64;
            dots = 0;
        } else if code == DOT && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        i += 1;
    }
    res
}

/// `mime.lookup(path)` plus `send`'s charset rule.
fn content_type_for(path: &str) -> String {
    let mime = mime_lookup(path);
    if mime.starts_with("text/")
        || mime.starts_with("application/javascript")
        || mime.starts_with("application/json")
    {
        format!("{mime}; charset=UTF-8")
    } else {
        mime.to_string()
    }
}

/// `mime.lookup`: `path.replace(/^.*[\.\/\\]/, '').toLowerCase()`, where the
/// greedy `.*` cannot cross a line terminator.
fn mime_lookup(path: &str) -> &'static str {
    let terminator = path
        .find(|c: char| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
        .unwrap_or(path.len());
    let start = path[..terminator]
        .rfind(|c: char| matches!(c, '.' | '/' | '\\'))
        .map_or(0, |at| at + 1);
    let extension = path[start..].to_lowercase();
    mime_table()
        .get(extension.as_str())
        .copied()
        .unwrap_or(DEFAULT_MIME)
}

/// The `mime` 1.6.0 table, generated from the real module (see the header of
/// `mime_types.txt`).
fn mime_table() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| {
        include_str!("mime_types.txt")
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
            .collect()
    })
}

/// `stat.mtime.getTime()` from the file's modification time.
fn stat_time(meta: &fs::Metadata) -> f64 {
    let (sec, nsec) = match meta.modified().map(|time| time.duration_since(UNIX_EPOCH)) {
        Ok(Ok(since)) => (since.as_secs() as i64, since.subsec_nanos()),
        Ok(Err(before)) => {
            let before = before.duration();
            if before.subsec_nanos() > 0 {
                (
                    -(before.as_secs() as i64) - 1,
                    1_000_000_000 - before.subsec_nanos(),
                )
            } else {
                (-(before.as_secs() as i64), 0)
            }
        }
        Err(_) => (0, 0),
    };
    time_value(mtime_ms(sec, nsec))
}

/// libuv/Node's `mtimeMs`.
fn mtime_ms(sec: i64, nsec: u32) -> f64 {
    (sec as f64) * 1000.0 + f64::from(nsec) / 1_000_000.0
}

/// `new Date(Math.round(ms)).getTime()`; `NaN` outside the Date range.
fn time_value(ms: f64) -> f64 {
    let rounded = js_round(ms);
    if rounded.abs() > MAX_TIME_MS {
        f64::NAN
    } else {
        rounded
    }
}

/// JS `Math.round`: halves round towards +Infinity.
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `Number.prototype.toString(16)` of an integral time value.
fn time_hex(time: f64) -> String {
    if time.is_nan() {
        return "NaN".to_string();
    }
    let magnitude = time.abs() as u64;
    if time < 0.0 {
        format!("-{magnitude:x}")
    } else {
        format!("{magnitude:x}")
    }
}

/// `etag(stats)`: weak, `size-mtime` in hex.
fn stat_etag(size: u64, time: f64) -> String {
    format!("W/\"{size:x}-{}\"", time_hex(time))
}

fn last_modified_text(time: f64) -> String {
    if time.is_nan() {
        "Invalid Date".to_string()
    } else {
        format_utc(time as i64)
    }
}

/// `Date.prototype.toUTCString`.
fn format_utc(ms: i64) -> String {
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = ms.div_euclid(86_400_000);
    let day_ms = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let year_text = if year < 0 {
        format!("{year:06}")
    } else {
        format!("{year:04}")
    };
    format!(
        "{}, {day:02} {} {year_text} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days + 4).rem_euclid(7) as usize],
        MONTHS[month as usize - 1],
        day_ms / 3_600_000,
        day_ms % 3_600_000 / 60_000,
        day_ms % 60_000 / 1000,
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn golden(text: &str) -> Value {
        serde_json::from_str(text).expect("golden file parses")
    }

    fn cases(doc: &Value) -> &Vec<Value> {
        doc["cases"].as_array().expect("golden has cases")
    }

    #[test]
    fn path_handling_matches_node() {
        let doc = golden(include_str!("../../tests/golden/path-normalize.json"));
        let spa = Spa::new(doc["root"].as_str().unwrap());
        assert!(cases(&doc).len() > 900);
        for row in cases(&doc) {
            let decoded = row[0].as_str().unwrap();
            let rel = if decoded.is_empty() {
                String::new()
            } else {
                relative_path(decoded)
            };
            assert_eq!(rel, row[1].as_str().unwrap(), "rel of {decoded:?}");
            assert_eq!(
                u64::from(up_path(&rel)),
                row[2].as_u64().unwrap(),
                "up of {decoded:?}"
            );
            assert_eq!(
                u64::from(dot_ignored(&rel)),
                row[3].as_u64().unwrap(),
                "dotfile of {decoded:?}"
            );
            assert_eq!(
                spa.join_normalized(&rel),
                row[4].as_str().unwrap(),
                "full path of {decoded:?}"
            );
        }
    }

    #[test]
    fn range_parser_matches_node() {
        let doc = golden(include_str!("../../tests/golden/range-parser.json"));
        assert!(cases(&doc).len() > 2000);
        for row in cases(&doc) {
            let size = row[0].as_u64().unwrap();
            let header = row[1].as_str().unwrap();
            let expected = match &row[2] {
                Value::Array(list) => Ranges::List(
                    list.iter()
                        .map(|pair| (pair[0].as_u64().unwrap(), pair[1].as_u64().unwrap()))
                        .collect(),
                ),
                other => match other.as_i64() {
                    Some(-1) => Ranges::Unsatisfiable,
                    Some(-2) => Ranges::Malformed,
                    _ => panic!("unexpected golden result {other}"),
                },
            };
            assert_eq!(
                parse_range(size, header),
                expected,
                "size {size} header {header:?}"
            );
        }
    }

    #[test]
    fn mime_lookup_matches_node() {
        let doc = golden(include_str!("../../tests/golden/mime-cases.json"));
        assert_eq!(doc["defaultType"].as_str().unwrap(), DEFAULT_MIME);
        assert!(cases(&doc).len() > 200);
        for row in cases(&doc) {
            let path = row[0].as_str().unwrap();
            assert_eq!(
                content_type_for(path),
                row[1].as_str().unwrap(),
                "content type of {path:?}"
            );
        }
    }

    #[test]
    fn stat_times_match_node() {
        let doc = golden(include_str!("../../tests/golden/mtime-cases.json"));
        assert!(cases(&doc).len() > 100);
        for row in cases(&doc) {
            let sec = row[0].as_i64().unwrap();
            let nsec = row[1].as_u64().unwrap() as u32;
            let ms = mtime_ms(sec, nsec);
            assert_eq!(ms, row[2].as_f64().unwrap(), "mtimeMs of {sec}.{nsec}");
            let time = time_value(ms);
            assert_eq!(time, row[3].as_f64().unwrap(), "getTime of {sec}.{nsec}");
            assert_eq!(
                time_hex(time),
                row[4].as_str().unwrap(),
                "hex of {sec}.{nsec}"
            );
            assert_eq!(
                last_modified_text(time),
                row[5].as_str().unwrap(),
                "toUTCString of {sec}.{nsec}"
            );
        }
    }

    /// Express throws for a Content-Type that `content-type` cannot parse, so
    /// every table entry has to be a valid media type.
    #[test]
    fn mime_table_holds_valid_media_types() {
        let token = |text: &str| {
            !text.is_empty()
                && text
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c))
        };
        assert!(mime_table().len() > 1000);
        for (extension, media) in mime_table() {
            let (kind, subtype) = media.split_once('/').expect("media type has a slash");
            assert!(
                token(kind) && token(subtype),
                "{extension} -> {media} is not a valid media type"
            );
        }
        assert_eq!(mime_lookup("/spa/app.woff2"), "font/woff2");
        assert_eq!(mime_lookup("/spa/APP.CSS"), "text/css");
        assert_eq!(mime_lookup("/spa/README"), DEFAULT_MIME);
        assert_eq!(mime_lookup("noext"), DEFAULT_MIME);
        assert_eq!(mime_lookup("a.b\\c"), mime_lookup("c"));
        // the greedy `.*` stops at a line terminator, so only the dot before
        // it can split the path
        assert_eq!(mime_lookup("x.js\ny"), mime_lookup("js\ny"));
        assert_eq!(mime_lookup("x\ny.js"), mime_lookup("x\ny.js"));
    }

    #[test]
    fn extension_test_looks_at_the_last_dot_only() {
        for (path, expected) in [
            ("/a.js", true),
            ("/a.12345678", true),
            ("/a.123456789", false),
            ("/a.", false),
            ("/a.j-s", false),
            ("/a.%C3%BC", false),
            ("/x.y.z", true),
            ("/forecast", false),
            ("/dir.with.dot/", false),
            ("/.hidden", true),
        ] {
            assert_eq!(has_extension(path), expected, "{path}");
        }
    }

    #[test]
    fn redirect_target_collapses_leading_slashes() {
        assert_eq!(collapse_leading_slashes("//a/"), "/a/");
        assert_eq!(collapse_leading_slashes("///"), "/");
        assert_eq!(collapse_leading_slashes("/a/"), "/a/");
        assert_eq!(collapse_leading_slashes("a/"), "a/");
    }

    #[test]
    fn parse_int_follows_js() {
        assert_eq!(parse_int10(" 12abc"), 12.0);
        assert_eq!(parse_int10("+7"), 7.0);
        assert_eq!(parse_int10("0x10"), 0.0);
        assert!(parse_int10("").is_nan());
        assert!(parse_int10("abc").is_nan());
        assert_eq!(parse_int10(&"9".repeat(400)), f64::INFINITY);
    }

    #[test]
    fn formats_times_like_v8() {
        assert_eq!(last_modified_text(0.0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(last_modified_text(f64::NAN), "Invalid Date");
        assert_eq!(time_hex(-255.0), "-ff");
        assert_eq!(time_hex(f64::NAN), "NaN");
        assert_eq!(stat_etag(255, 4096.0), "W/\"ff-1000\"");
        assert_eq!(js_round(-0.5), 0.0);
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0);
    }
}
