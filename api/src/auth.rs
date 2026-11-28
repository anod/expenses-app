//! Bearer-token guard for `/api/*`: a port of the former Node API's `auth.ts` together with the
//! parts of `jose` it relies on (`jwtVerify` over a remote JWKS).
//!
//! The Node API validates a Microsoft v2.0 access token with `jose` and then applies its own
//! `ver` / `scp` / `oid` rules. This module reproduces the observable behaviour: the order of the
//! checks, the JWKS cache with its single-flight reload and 30 s cooldown, and the exact messages
//! that end up in the 401 body and the `WWW-Authenticate` header.
//!
//! Signatures are verified with `ring` (RSA PKCS#1 v1.5 and PSS, 2048..=8192 bit moduli). Tokens
//! signed with EC/OKP keys are rejected as unsupported; Microsoft only publishes RSA keys.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use reqwest::header::{ACCEPT, USER_AGENT};
use ring::signature::{self, RsaPublicKeyComponents};
use serde_json::{json, Value};
use tokio::sync::OnceCell;

use crate::clock::Clock;
use crate::error::ApiError;
use crate::jsparse;
use crate::jsval::JsVal;
use crate::zod::{is_js_whitespace, js_trim};

const JWKS_TIMEOUT: Duration = Duration::from_millis(5_000);
const JWKS_COOLDOWN_MS: i64 = 30_000;
const JWKS_CACHE_MAX_AGE_MS: i64 = 600_000;
const JWKS_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const JWKS_USER_AGENT: &str = "jose/v6.2.3";

const MSG_MISSING_BEARER: &str = "Missing Authorization: Bearer <token>";
const MSG_NOT_ALLOWLISTED: &str = "Account is not on the allowlist";
const MSG_GRAPH_TOKEN_MISSING: &str =
    "X-MS-Graph-Token header is required for Microsoft Graph passthrough routes";

/// `https://login.microsoftonline.com/<tenant>/discovery/v2.0/keys`
pub fn default_jwks_url(tenant_id: &str) -> String {
    format!("https://login.microsoftonline.com/{tenant_id}/discovery/v2.0/keys")
}

/// `https://login.microsoftonline.com/<tenant>/v2.0`
pub fn default_issuer(tenant_id: &str) -> String {
    format!("https://login.microsoftonline.com/{tenant_id}/v2.0")
}

// ---------------------------------------------------------------------------------------------
// Results

/// `req.account` after a successful guard run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAccount {
    pub oid: String,
    pub name: Option<String>,
}

/// Why the guard refused a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRejection {
    /// 401 with `WWW-Authenticate` and `{ error: 'UNAUTHENTICATED', message }`.
    Unauthenticated {
        code: &'static str,
        description: String,
    },
    /// 403 `{ error: 'FORBIDDEN', message: 'Account is not on the allowlist' }`.
    Forbidden,
}

impl AuthRejection {
    fn unauthenticated(code: &'static str, description: impl Into<String>) -> Self {
        Self::Unauthenticated {
            code,
            description: description.into(),
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::Unauthenticated { .. } => 401,
            Self::Forbidden => 403,
        }
    }

    pub fn body(&self) -> Value {
        match self {
            Self::Unauthenticated { description, .. } => {
                json!({ "error": "UNAUTHENTICATED", "message": description })
            }
            Self::Forbidden => json!({ "error": "FORBIDDEN", "message": MSG_NOT_ALLOWLISTED }),
        }
    }

    /// The `WWW-Authenticate` value as header bytes. Node sends characters 0x80..=0xFF as
    /// latin1 and refuses to send anything outside `\t`, 0x20..=0x7E and 0x80..=0xFF (the
    /// resulting exception takes the process down); here such characters become `?`.
    pub fn www_authenticate(&self) -> Option<Vec<u8>> {
        match self {
            Self::Unauthenticated { code, description } => {
                let text = format!(
                    "Bearer realm=\"expenses-api\", error=\"{code}\", error_description=\"{description}\""
                );
                Some(header_value_bytes(&text))
            }
            Self::Forbidden => None,
        }
    }
}

fn header_value_bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c {
            '\t' | ' '..='~' => c as u8,
            '\u{80}'..='\u{ff}' => c as u32 as u8,
            _ => b'?',
        })
        .collect()
}

/// `requireGraphToken`: the trimmed `X-MS-Graph-Token` value, or the 400 the Node middleware
/// sends.
pub fn require_graph_token(header: Option<&str>) -> Result<String, ApiError> {
    match header.map(js_trim) {
        Some(token) if !token.is_empty() => Ok(token.to_string()),
        _ => Err(ApiError::coded(
            400,
            "GRAPH_TOKEN_MISSING",
            MSG_GRAPH_TOKEN_MISSING,
        )),
    }
}

// ---------------------------------------------------------------------------------------------
// Failures raised while verifying a token (the classes of `jose` errors the guard tells apart)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    Expired,
    ClaimInvalid,
    NoMatchingKey,
    Other,
}

#[derive(Debug, Clone)]
struct JwtFailure {
    kind: FailureKind,
    message: String,
}

impl JwtFailure {
    fn other(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Other,
            message: message.into(),
        }
    }

    fn claim(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::ClaimInvalid,
            message: message.into(),
        }
    }

    fn expired(message: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Expired,
            message: message.into(),
        }
    }

    fn no_matching_key() -> Self {
        Self {
            kind: FailureKind::NoMatchingKey,
            message: "no applicable key found in the JSON Web Key Set".to_string(),
        }
    }

    fn code(&self) -> &'static str {
        match self.kind {
            FailureKind::Expired => "token_expired",
            FailureKind::ClaimInvalid => "invalid_claims",
            FailureKind::NoMatchingKey | FailureKind::Other => "invalid_token",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Encoding helpers

/// `atob` after jose's `-`→`+`, `_`→`/` replacement (the forgiving-base64 decoder of the WHATWG
/// infra standard): ASCII whitespace is dropped, up to two trailing `=` are removed when the
/// length is a multiple of four, a remainder of one is an error, and only the standard alphabet
/// is accepted.
pub fn b64u_decode(input: &str) -> Option<Vec<u8>> {
    let mut symbols: Vec<u8> = Vec::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\t' | '\n' | '\u{000c}' | '\r' | ' ' => {}
            '-' => symbols.push(b'+'),
            '_' => symbols.push(b'/'),
            c if c.is_ascii() => symbols.push(c as u8),
            _ => return None,
        }
    }
    if symbols.len() % 4 == 0 {
        for _ in 0..2 {
            if symbols.last() == Some(&b'=') {
                symbols.pop();
            }
        }
    }
    if symbols.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(symbols.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &symbol in &symbols {
        let value = match symbol {
            b'A'..=b'Z' => symbol - b'A',
            b'a'..=b'z' => symbol - b'a' + 26,
            b'0'..=b'9' => symbol - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Node's `Buffer.from(text, 'base64')` as used for the `n`/`e` members of a JWK: both alphabets
/// are accepted, unknown characters are skipped and decoding stops at the first `=`.
fn lenient_b64_decode(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in input.chars() {
        let value = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            '=' => break,
            _ => continue,
        };
        acc = (acc << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

/// `new TextDecoder().decode` + `JSON.parse`: lossy UTF-8 with one leading BOM removed.
fn parse_json_bytes(bytes: &[u8]) -> Option<JsVal> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let units: Vec<u16> = text.encode_utf16().collect();
    jsparse::parse(&units).ok()
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The capture group of `/^Bearer\s+(.+)$/i`, including the way the regular expression backtracks
/// when the header ends in whitespace.
pub fn parse_bearer(header: &str) -> Option<String> {
    let mut chars = header.chars();
    for expected in "bearer".chars() {
        let c = chars.next()?;
        if !c.eq_ignore_ascii_case(&expected) {
            return None;
        }
    }
    let rest: Vec<char> = chars.collect();
    let len = rest.len();
    let run = rest.iter().take_while(|c| is_js_whitespace(**c)).count();
    if run == 0 {
        return None;
    }
    // `\s+` is greedy but must leave at least one character for `.+`.
    let start = run.min(len - 1);
    if start == 0 {
        return None;
    }
    if let Some(last_terminator) = rest.iter().rposition(|c| is_line_terminator(*c)) {
        if last_terminator >= start {
            return None;
        }
    }
    Some(rest[start..].iter().collect())
}

// ---------------------------------------------------------------------------------------------
// Compact JWS: protected header

struct ProtectedHeader {
    alg: String,
    kid: Option<String>,
    /// The `b64` extension parameter (true unless `crit: ['b64']` and `b64: false`).
    b64: bool,
    crit_has_b64: bool,
}

fn invalid_header() -> JwtFailure {
    JwtFailure::other("JWS Protected Header is invalid")
}

/// Everything `flattenedVerify` checks before it asks for a key.
fn parse_protected(segment: &str) -> Result<ProtectedHeader, JwtFailure> {
    let parsed = if segment.is_empty() {
        JsVal::empty_object()
    } else {
        let bytes = b64u_decode(segment).ok_or_else(invalid_header)?;
        parse_json_bytes(&bytes).ok_or_else(invalid_header)?
    };

    // validateCrit: only `b64` is understood.
    let mut crit_has_b64 = false;
    if let Some(crit) = parsed.get("crit") {
        let entries = match crit {
            JsVal::Arr(items)
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|item| matches!(item, JsVal::Str(text) if !text.is_empty())) =>
            {
                items
            }
            _ => {
                return Err(JwtFailure::other(
                    "\"crit\" (Critical) Header Parameter MUST be an array of non-empty strings when present",
                ))
            }
        };
        for entry in entries {
            let name = entry.as_str().unwrap_or_default();
            if name != "b64" {
                return Err(JwtFailure::other(format!(
                    "Extension Header Parameter \"{name}\" is not recognized"
                )));
            }
            if !parsed.has_own("b64") {
                return Err(JwtFailure::other(
                    "Extension Header Parameter \"b64\" is missing",
                ));
            }
            crit_has_b64 = true;
        }
    }

    let mut b64 = true;
    if crit_has_b64 {
        match parsed.get("b64") {
            Some(JsVal::Bool(value)) => b64 = *value,
            _ => {
                return Err(JwtFailure::other(
                    "The \"b64\" (base64url-encode payload) Header Parameter must be a boolean",
                ))
            }
        }
    }

    let alg = match parsed.get("alg") {
        Some(JsVal::Str(alg)) if !alg.is_empty() => alg.clone(),
        _ => {
            return Err(JwtFailure::other(
                "JWS \"alg\" (Algorithm) Header Parameter missing or invalid",
            ))
        }
    };
    let kid = parsed
        .get("kid")
        .and_then(JsVal::as_str)
        .map(str::to_string);
    Ok(ProtectedHeader {
        alg,
        kid,
        b64,
        crit_has_b64,
    })
}

// ---------------------------------------------------------------------------------------------
// Claims

fn validate_claims(
    payload: &[u8],
    issuer: &str,
    audiences: &[String],
    now: i64,
) -> Result<JsVal, JwtFailure> {
    let claims = parse_json_bytes(payload)
        .filter(JsVal::is_object)
        .ok_or_else(|| JwtFailure::other("JWT Claims Set must be a top-level JSON object"))?;

    for claim in ["iss", "aud"] {
        if !claims.has_own(claim) {
            return Err(JwtFailure::claim(format!(
                "missing required \"{claim}\" claim"
            )));
        }
    }
    if claims.get("iss").and_then(JsVal::as_str) != Some(issuer) {
        return Err(JwtFailure::claim("unexpected \"iss\" claim value"));
    }
    let audience_ok = match claims.get("aud") {
        Some(JsVal::Str(aud)) => audiences.iter().any(|expected| expected == aud),
        Some(JsVal::Arr(items)) => audiences
            .iter()
            .any(|expected| items.iter().any(|item| item.as_str() == Some(expected))),
        _ => false,
    };
    if !audience_ok {
        return Err(JwtFailure::claim("unexpected \"aud\" claim value"));
    }

    let now = now as f64;
    if let Some(iat) = claims.get("iat") {
        if iat.as_f64().is_none() {
            return Err(JwtFailure::claim("\"iat\" claim must be a number"));
        }
    }
    if let Some(nbf) = claims.get("nbf") {
        let Some(nbf) = nbf.as_f64() else {
            return Err(JwtFailure::claim("\"nbf\" claim must be a number"));
        };
        if nbf > now {
            return Err(JwtFailure::claim("\"nbf\" claim timestamp check failed"));
        }
    }
    if let Some(exp) = claims.get("exp") {
        let Some(exp) = exp.as_f64() else {
            return Err(JwtFailure::claim("\"exp\" claim must be a number"));
        };
        if exp <= now {
            return Err(JwtFailure::expired("\"exp\" claim timestamp check failed"));
        }
    }
    Ok(claims)
}

// ---------------------------------------------------------------------------------------------
// Keys

/// A public RSA key ready for `ring`.
#[derive(Debug, Clone)]
struct RsaKey {
    n: Vec<u8>,
    e: Vec<u8>,
    bits: usize,
}

fn strip_leading_zeros(mut bytes: Vec<u8>) -> Vec<u8> {
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    bytes.drain(..zeros);
    bytes
}

fn bit_length(bytes: &[u8]) -> usize {
    match bytes.first() {
        Some(first) => bytes.len() * 8 - first.leading_zeros() as usize,
        None => 0,
    }
}

fn rsa_parameters(alg: &str) -> Option<&'static signature::RsaParameters> {
    Some(match alg {
        "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
        "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
        "RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
        "PS256" => &signature::RSA_PSS_2048_8192_SHA256,
        "PS384" => &signature::RSA_PSS_2048_8192_SHA384,
        "PS512" => &signature::RSA_PSS_2048_8192_SHA512,
        _ => return None,
    })
}

fn kty_from_alg(alg: &str) -> Result<&'static str, JwtFailure> {
    let prefix: String = alg.chars().take(2).collect();
    match prefix.as_str() {
        "RS" | "PS" => Ok("RSA"),
        "ES" => Ok("EC"),
        "Ed" => Ok("OKP"),
        "ML" => Ok("AKP"),
        _ => Err(JwtFailure::other(
            "Unsupported \"alg\" value for a JSON Web Key Set",
        )),
    }
}

/// `importJWK` + WebCrypto `importKey` for the RSA verification algorithms, including the
/// failures a malformed JWK produces (their texts are best-effort, the outcome is always
/// `invalid_token`).
fn import_rsa_jwk(jwk: &JsVal, alg: &str) -> Result<RsaKey, JwtFailure> {
    if jwk.has_own("oth") {
        return Err(JwtFailure::other(
            "RSA JWK \"oth\" (Other Primes Info) Parameter value is not supported",
        ));
    }
    let Some(_) = rsa_parameters(alg) else {
        return Err(JwtFailure::other(
            "Invalid or unsupported JWK \"alg\" (Algorithm) Parameter value",
        ));
    };
    let key_name = if alg.starts_with("PS") {
        "RSA-PSS"
    } else {
        "RSASSA-PKCS1-v1_5"
    };
    let usage_error = || JwtFailure::other(format!("Unsupported key usage for an {key_name} key"));

    let key_ops = jwk.get("key_ops");
    if let Some(ops) = key_ops {
        if !matches!(ops, JsVal::Arr(_)) {
            return Err(JwtFailure::other(
                "Failed to execute 'importKey' on 'SubtleCrypto': 'key_ops' of 'JsonWebKey' (2nd argument) can not be converted to sequence.",
            ));
        }
    }
    let has_d = jwk.has_own("d");
    let d_truthy = match jwk.get("d") {
        None | Some(JsVal::Null) => false,
        Some(JsVal::Bool(value)) => *value,
        Some(JsVal::Num(value)) => *value != 0.0 && !value.is_nan(),
        Some(JsVal::Str(text)) => !text.is_empty(),
        Some(JsVal::Arr(_)) | Some(JsVal::Obj(_)) => true,
    };
    // `jwk.key_ops ?? (jwk.d ? ['sign'] : ['verify'])` must be acceptable for a public key
    // unless a private member is present.
    let usages_ok = match key_ops {
        Some(JsVal::Arr(ops)) => ops
            .iter()
            .all(|op| op.as_str() == Some(if has_d { "sign" } else { "verify" })),
        _ => !has_d || d_truthy,
    };
    if !usages_ok {
        return Err(usage_error());
    }

    let text_member = |name: &str| -> Option<String> {
        jwk.get(name).map(|value| match value {
            JsVal::Str(text) => text.clone(),
            _ => String::new(),
        })
    };
    let invalid_key_data = || JwtFailure::other("Invalid keyData");
    if has_d {
        let private_members = ["n", "e", "d", "p", "q", "dp", "dq", "qi"];
        if private_members.iter().any(|name| !jwk.has_own(name)) {
            return Err(invalid_key_data());
        }
        return Err(JwtFailure::other(
            "JSON Web Key Set members must be public keys",
        ));
    }
    let n = text_member("n").ok_or_else(invalid_key_data)?;
    let e = text_member("e").ok_or_else(invalid_key_data)?;
    let n = strip_leading_zeros(lenient_b64_decode(&n));
    let e = strip_leading_zeros(lenient_b64_decode(&e));
    let bits = bit_length(&n);
    Ok(RsaKey { n, e, bits })
}

impl RsaKey {
    /// `checkKeyLength` followed by `crypto.subtle.verify`.
    fn verify(&self, alg: &str, data: &[u8], signature: &[u8]) -> Result<(), JwtFailure> {
        if self.bits < 2048 {
            return Err(JwtFailure::other(format!(
                "{alg} requires key modulusLength to be 2048 bits or larger"
            )));
        }
        let verified = rsa_parameters(alg).is_some_and(|parameters| {
            RsaPublicKeyComponents {
                n: &self.n[..],
                e: &self.e[..],
            }
            .verify(parameters, data, signature)
            .is_ok()
        });
        if verified {
            Ok(())
        } else {
            Err(JwtFailure::other("signature verification failed"))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// JWKS (createLocalJWKSet)

struct LocalJwks {
    jwks: JsVal,
}

impl LocalJwks {
    fn new(jwks: JsVal) -> Result<Self, JwtFailure> {
        let well_formed = match jwks.get("keys") {
            Some(JsVal::Arr(keys)) => keys.iter().all(|key| matches!(key, JsVal::Obj(_))),
            _ => false,
        };
        if well_formed {
            Ok(Self { jwks })
        } else {
            Err(JwtFailure::other("JSON Web Key Set malformed"))
        }
    }

    fn keys(&self) -> &[JsVal] {
        match self.jwks.get("keys") {
            Some(JsVal::Arr(keys)) => keys,
            _ => &[],
        }
    }

    /// `LocalJWKSet.getKey`: choose the single JWK that applies to this header and import it.
    fn key_for(&self, alg: &str, kid: Option<&str>) -> Result<RsaKey, JwtFailure> {
        let kty = kty_from_alg(alg)?;
        let candidates: Vec<&JsVal> = self
            .keys()
            .iter()
            .filter(|jwk| {
                let mut candidate = jwk.get("kty").and_then(JsVal::as_str) == Some(kty);
                if candidate {
                    if let Some(kid) = kid {
                        candidate = jwk.get("kid").and_then(JsVal::as_str) == Some(kid);
                    }
                }
                if candidate {
                    if let Some(JsVal::Str(jwk_alg)) = jwk.get("alg") {
                        candidate = jwk_alg == alg;
                    } else if kty == "AKP" {
                        candidate = false;
                    }
                }
                if candidate {
                    if let Some(JsVal::Str(usage)) = jwk.get("use") {
                        candidate = usage == "sig";
                    }
                }
                if candidate {
                    if let Some(JsVal::Arr(ops)) = jwk.get("key_ops") {
                        candidate = ops.iter().any(|op| op.as_str() == Some("verify"));
                    }
                }
                if candidate {
                    let curve = jwk.get("crv").and_then(JsVal::as_str);
                    match alg {
                        "ES256" => candidate = curve == Some("P-256"),
                        "ES384" => candidate = curve == Some("P-384"),
                        "ES512" => candidate = curve == Some("P-521"),
                        "Ed25519" | "EdDSA" => candidate = curve == Some("Ed25519"),
                        _ => {}
                    }
                }
                candidate
            })
            .collect();
        match candidates.as_slice() {
            [] => Err(JwtFailure::no_matching_key()),
            [jwk] => {
                if kty == "RSA" {
                    import_rsa_jwk(jwk, alg)
                } else {
                    Err(JwtFailure::other(format!(
                        "alg {alg} is not supported by this server (only RSA signatures are verified)"
                    )))
                }
            }
            _ => Err(JwtFailure::other(
                "multiple matching keys found in the JSON Web Key Set",
            )),
        }
    }
}

/// Tunables of the remote JWKS client (jose defaults unless a test overrides them).
#[derive(Debug, Clone, Copy)]
pub struct JwksOptions {
    pub timeout: Duration,
    pub cooldown_ms: i64,
    pub cache_max_age_ms: i64,
}

impl Default for JwksOptions {
    fn default() -> Self {
        Self {
            timeout: JWKS_TIMEOUT,
            cooldown_ms: JWKS_COOLDOWN_MS,
            cache_max_age_ms: JWKS_CACHE_MAX_AGE_MS,
        }
    }
}

struct Pending {
    outcome: OnceCell<Result<(), JwtFailure>>,
}

#[derive(Default)]
struct JwksState {
    local: Option<Arc<LocalJwks>>,
    timestamp_ms: Option<i64>,
    pending: Option<Arc<Pending>>,
}

/// `createRemoteJWKSet`: fetches the key set on demand, caches it for ten minutes and refetches
/// at most once per cooldown when a token names a key it does not contain. Concurrent callers
/// share a single in-flight request.
pub struct RemoteJwks {
    url: reqwest::Url,
    client: reqwest::Client,
    clock: Clock,
    options: JwksOptions,
    state: Mutex<JwksState>,
}

impl RemoteJwks {
    pub fn new(url: &str, clock: Clock) -> Result<Self, String> {
        Self::with_options(url, clock, JwksOptions::default())
    }

    pub fn with_options(url: &str, clock: Clock, options: JwksOptions) -> Result<Self, String> {
        let url = reqwest::Url::parse(url).map_err(|err| format!("invalid JWKS URL: {err}"))?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|err| format!("cannot build the JWKS HTTP client: {err}"))?;
        Ok(Self {
            url,
            client,
            clock,
            options,
            state: Mutex::new(JwksState::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, JwksState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now_ms(&self) -> i64 {
        (self.clock)().timestamp_millis()
    }

    fn fresh(&self, state: &JwksState) -> bool {
        state
            .timestamp_ms
            .is_some_and(|ts| self.now_ms() < ts + self.options.cache_max_age_ms)
    }

    fn cooling_down(&self) -> bool {
        let state = self.lock();
        state
            .timestamp_ms
            .is_some_and(|ts| self.now_ms() < ts + self.options.cooldown_ms)
    }

    async fn fetch(&self) -> Result<JsVal, JwtFailure> {
        let deadline = tokio::time::Instant::now() + self.options.timeout;
        let request = self
            .client
            .get(self.url.clone())
            .header(USER_AGENT, JWKS_USER_AGENT)
            .header(ACCEPT, "application/json, application/jwk-set+json");
        let mut response = match tokio::time::timeout_at(deadline, request.send()).await {
            Err(_) => return Err(JwtFailure::other("request timed out")),
            Ok(Err(_)) => return Err(JwtFailure::other("fetch failed")),
            Ok(Ok(response)) => response,
        };
        if response.status().as_u16() != 200 {
            return Err(JwtFailure::other(
                "Expected 200 OK from the JSON Web Key Set HTTP response",
            ));
        }
        let parse_failure =
            || JwtFailure::other("Failed to parse the JSON Web Key Set HTTP response as JSON");
        let mut body: Vec<u8> = Vec::new();
        loop {
            match tokio::time::timeout_at(deadline, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    if body.len() + chunk.len() > JWKS_MAX_BODY_BYTES {
                        return Err(parse_failure());
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) | Err(_) => return Err(parse_failure()),
            }
        }
        parse_json_bytes(&body).ok_or_else(parse_failure)
    }

    /// Fetches, validates and stores the key set, then clears the in-flight marker. A failure
    /// leaves the previous set and timestamp untouched.
    async fn fetch_and_store(&self) -> Result<(), JwtFailure> {
        let result = self.fetch().await.and_then(LocalJwks::new);
        let mut state = self.lock();
        state.pending = None;
        match result {
            Ok(local) => {
                state.local = Some(Arc::new(local));
                state.timestamp_ms = Some(self.now_ms());
                Ok(())
            }
            Err(failure) => Err(failure),
        }
    }

    async fn reload(&self) -> Result<(), JwtFailure> {
        let pending = {
            let mut state = self.lock();
            state
                .pending
                .get_or_insert_with(|| {
                    Arc::new(Pending {
                        outcome: OnceCell::new(),
                    })
                })
                .clone()
        };
        pending
            .outcome
            .get_or_init(|| self.fetch_and_store())
            .await
            .clone()
    }

    fn key_from_local(&self, alg: &str, kid: Option<&str>) -> Result<RsaKey, JwtFailure> {
        let local = self.lock().local.clone();
        match local {
            Some(local) => local.key_for(alg, kid),
            None => Err(JwtFailure::other("JSON Web Key Set is not loaded")),
        }
    }

    /// `RemoteJWKSet.getKey`.
    async fn get_key(&self, alg: &str, kid: Option<&str>) -> Result<RsaKey, JwtFailure> {
        let needs_reload = {
            let state = self.lock();
            state.local.is_none() || !self.fresh(&state)
        };
        if needs_reload {
            self.reload().await?;
        }
        match self.key_from_local(alg, kid) {
            Err(failure) if failure.kind == FailureKind::NoMatchingKey && !self.cooling_down() => {
                self.reload().await?;
                self.key_from_local(alg, kid)
            }
            other => other,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The guard

/// `buildBearerGuard`.
pub struct BearerGuard {
    issuer: String,
    audiences: Vec<String>,
    allowed_oids: HashSet<String>,
    jwks: Arc<RemoteJwks>,
    clock: Clock,
}

impl BearerGuard {
    pub fn new(
        issuer: String,
        audiences: Vec<String>,
        allowed_oids: HashSet<String>,
        jwks: Arc<RemoteJwks>,
        clock: Clock,
    ) -> Self {
        Self {
            issuer,
            audiences,
            allowed_oids,
            jwks,
            clock,
        }
    }

    /// `jwtVerify(token, jwks, { issuer, audience })` including the ordering of jose's checks.
    async fn verify_jwt(&self, token: &str) -> Result<JsVal, JwtFailure> {
        let mut parts = token.split('.');
        let (Some(protected), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(JwtFailure::other("Invalid Compact JWS"));
        };
        let header = parse_protected(protected)?;

        // The key is resolved (and the JWKS fetched) before any signature work.
        let key = self
            .jwks
            .get_key(&header.alg, header.kid.as_deref())
            .await?;

        let mut data: Vec<u8> = protected.as_bytes().to_vec();
        data.push(b'.');
        if header.b64 && !payload.is_ascii() {
            return Err(JwtFailure::other(
                "non-ASCII string encountered in encode()",
            ));
        }
        data.extend_from_slice(payload.as_bytes());
        let signature = b64u_decode(signature)
            .ok_or_else(|| JwtFailure::other("Failed to base64url decode the signature"))?;
        key.verify(&header.alg, &data, &signature)?;

        let payload_bytes = if header.b64 {
            b64u_decode(payload)
                .ok_or_else(|| JwtFailure::other("Failed to base64url decode the payload"))?
        } else {
            payload.as_bytes().to_vec()
        };
        if header.crit_has_b64 && !header.b64 {
            return Err(JwtFailure::other("JWTs MUST NOT use unencoded payload"));
        }
        let now = (self.clock)().timestamp();
        validate_claims(&payload_bytes, &self.issuer, &self.audiences, now)
    }

    /// Runs the guard on the raw `Authorization` header (latin1-decoded). `Ok` carries what Node
    /// stores in `req.account`.
    pub async fn verify(&self, authorization: Option<&str>) -> Result<AuthAccount, AuthRejection> {
        let token = authorization
            .filter(|header| !header.is_empty())
            .and_then(parse_bearer);
        let Some(token) = token else {
            return Err(AuthRejection::unauthenticated(
                "invalid_request",
                MSG_MISSING_BEARER,
            ));
        };
        let claims = match self.verify_jwt(&token).await {
            Ok(claims) => claims,
            Err(failure) => {
                return Err(AuthRejection::unauthenticated(
                    failure.code(),
                    failure.message,
                ))
            }
        };

        if claims.get("ver").and_then(JsVal::as_str) != Some("2.0") {
            return Err(AuthRejection::unauthenticated(
                "invalid_token",
                "Only v2.0 tokens are accepted",
            ));
        }
        let scope = claims.get("scp").and_then(JsVal::as_str).unwrap_or("");
        if !scope.split(is_js_whitespace).any(|part| part == "access") {
            return Err(AuthRejection::unauthenticated(
                "insufficient_scope",
                "Token is missing the 'access' scope",
            ));
        }
        let oid = claims.get("oid").and_then(JsVal::as_str).unwrap_or("");
        if oid.is_empty() || !self.allowed_oids.contains(oid) {
            log_rejection(&claims, oid);
            return Err(AuthRejection::Forbidden);
        }
        Ok(AuthAccount {
            oid: oid.to_string(),
            name: claims
                .get("name")
                .and_then(JsVal::as_str)
                .map(str::to_string),
        })
    }
}

/// `console.warn` in Node: stderr, independent of the log level. Control characters are
/// neutralised so a token cannot forge log lines.
fn log_rejection(claims: &JsVal, oid: &str) {
    use std::io::Write;

    let text = |key: &str| claims.get(key).and_then(JsVal::as_str).map(str::to_string);
    let line = format!(
        "[auth] rejected: oid={} tid={} name={}",
        if oid.is_empty() { "(missing)" } else { oid },
        text("tid").unwrap_or_else(|| "(missing)".to_string()),
        text("name").unwrap_or_else(|| "(missing)".to_string()),
    );
    let line: String = line
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    let _ = writeln!(std::io::stderr(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn js(text: &str) -> JsVal {
        let units: Vec<u16> = text.encode_utf16().collect();
        jsparse::parse(&units).expect("valid JSON")
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn base64_matches_atob_after_url_alphabet_mapping() {
        let ok = |input: &str, expected: &str| {
            assert_eq!(
                b64u_decode(input).map(|bytes| hex(&bytes)),
                Some(expected.to_string()),
                "{input:?}"
            )
        };
        let err = |input: &str| assert_eq!(b64u_decode(input), None, "{input:?}");
        ok("", "");
        err("Y");
        ok("YQ", "61");
        ok("YR", "61");
        err("YQ=");
        ok("YQ==", "61");
        err("YQ===");
        err("YQ====");
        err("=YQ=");
        err("Y=Q=");
        err("YQ=A");
        ok("YWJj", "616263");
        ok("YWJjZA", "61626364");
        err("YWJjZA=");
        ok("YWJjZA==", "61626364");
        err("YWJjZA===");
        err("YWJj====");
        err("====");
        err("==");
        err("=");
        ok("YWJjZGU", "6162636465");
        ok("YWJjZGU=", "6162636465");
        err("YWJjZGU==");
        ok("Y Q", "61");
        ok("Y\tQ", "61");
        ok("Y\nQ", "61");
        ok("Y\rQ", "61");
        ok("Y\u{000c}Q", "61");
        err("Y\u{000b}Q");
        err("Y\u{00a0}Q");
        err("Y\u{2028}Q");
        err("Y\u{0000}Q");
        ok("YQ= =", "61");
        err("YQ=\n");
        ok(" ", "");
        ok("\n", "");
        ok("  ", "");
        err("\u{000b}");
        ok("-_8", "fbff");
        ok("+/8", "fbff");
        ok("-_8=", "fbff");
        ok("-_-_", "fbffbf");
        ok("+/+/", "fbffbf");
        ok("-_", "fb");
        ok("-_-", "fbff");
        ok("ab-c", "69bf9c");
        ok("ab_c", "69bfdc");
        err("+");
        err("/");
        err("_");
        err("-");
        err("A");
        ok("AA", "00");
        ok("AAA", "0000");
        ok("AAAA", "000000");
        err("AAAAA");
        err("AAAAAAAA=");
        err("AAAAAAAAA");
        err("YQ.");
        err("YQ,");
        err("YQ*");
        err("YQ%3D");
        err("YQ#");
        err("a.b");
        err("Y\u{0085}Q");
        ok("eyJhbGciOiJSUzI1NiJ9", "7b22616c67223a225253323536227d");
        err("eyJhbGciOiJSUzI1NiJ9=");
        err("eyJhbGciOiJSUzI1NiJ9==");
        err("eyJhbGciOiJSUzI1NiJ9===");
        ok("ZZ", "65");
        ok("ZZ==", "65");
        ok("AB", "00");
        ok("AC", "00");
        ok("AQ", "01");
        ok("ABC", "0010");
        ok("ABE", "0011");
    }

    #[test]
    fn jwk_members_use_the_lenient_node_decoder() {
        assert_eq!(lenient_b64_decode("AQAB"), vec![1, 0, 1]);
        assert_eq!(lenient_b64_decode("AQ"), vec![1]);
        assert_eq!(lenient_b64_decode("-_8="), vec![0xfb, 0xff]);
        assert_eq!(lenient_b64_decode("+/8"), vec![0xfb, 0xff]);
        assert_eq!(lenient_b64_decode("A Q*A#B"), vec![1, 0, 1]);
        assert_eq!(lenient_b64_decode("AQ==AQAB"), vec![1]);
        assert!(lenient_b64_decode("").is_empty());
        assert_eq!(bit_length(&[0x01, 0x00]), 9);
        assert_eq!(bit_length(&[]), 0);
        assert_eq!(strip_leading_zeros(vec![0, 0, 5, 0]), vec![5, 0]);
    }

    #[test]
    fn bearer_header_follows_the_javascript_regular_expression() {
        let some = |text: &str| Some(text.to_string());
        assert_eq!(parse_bearer("Bearer x"), some("x"));
        assert_eq!(parse_bearer("bearer x"), some("x"));
        assert_eq!(parse_bearer("BEARER\tx y"), some("x y"));
        assert_eq!(
            parse_bearer("Bearer    token.with.dots"),
            some("token.with.dots")
        );
        assert_eq!(parse_bearer("Bearer  "), some(" "));
        assert_eq!(parse_bearer("Bearer "), None);
        assert_eq!(parse_bearer("Bearer"), None);
        assert_eq!(parse_bearer("Bearer\n\n"), None);
        assert_eq!(parse_bearer("Bearer \nx"), some("x"));
        assert_eq!(parse_bearer("Bearer x\ny"), None);
        assert_eq!(parse_bearer("Bearer x\u{2028}"), None);
        assert_eq!(parse_bearer("Bearerx"), None);
        assert_eq!(parse_bearer("Basic abc"), None);
        assert_eq!(parse_bearer("Bearer\u{00a0}x"), some("x"));
        assert_eq!(parse_bearer(" Bearer x"), None);
        assert_eq!(parse_bearer("Béarer x"), None);
        assert_eq!(parse_bearer(""), None);
    }

    fn protected(text: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bytes = text.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let mut value = 0u32;
            for (i, byte) in chunk.iter().enumerate() {
                value |= u32::from(*byte) << (16 - 8 * i);
            }
            let symbols = chunk.len() + 1;
            for i in 0..symbols {
                out.push(ALPHABET[((value >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }

    fn header_error(json: &str) -> String {
        parse_protected(&protected(json))
            .err()
            .map(|failure| failure.message)
            .unwrap_or_else(|| "accepted".to_string())
    }

    #[test]
    fn protected_header_checks_follow_jose_order() {
        assert_eq!(
            parse_protected("").err().unwrap().message,
            "JWS \"alg\" (Algorithm) Header Parameter missing or invalid"
        );
        assert_eq!(
            parse_protected("%%%").err().unwrap().message,
            "JWS Protected Header is invalid"
        );
        assert_eq!(header_error("not json"), "JWS Protected Header is invalid");
        for non_object in ["[]", "\"RS256\"", "null", "5", "true"] {
            assert_eq!(
                header_error(non_object),
                "JWS \"alg\" (Algorithm) Header Parameter missing or invalid",
                "{non_object}"
            );
        }
        assert_eq!(
            header_error("{\"alg\":5}"),
            "JWS \"alg\" (Algorithm) Header Parameter missing or invalid"
        );
        assert_eq!(
            header_error("{\"alg\":\"\"}"),
            "JWS \"alg\" (Algorithm) Header Parameter missing or invalid"
        );
        let parsed = parse_protected(&protected("{\"alg\":\"RS256\",\"kid\":\"k1\"}")).unwrap();
        assert_eq!(parsed.alg, "RS256");
        assert_eq!(parsed.kid.as_deref(), Some("k1"));
        assert!(parsed.b64 && !parsed.crit_has_b64);
        let numeric_kid = parse_protected(&protected("{\"alg\":\"RS256\",\"kid\":7}")).unwrap();
        assert_eq!(numeric_kid.kid, None);

        let crit_shape =
            "\"crit\" (Critical) Header Parameter MUST be an array of non-empty strings when present";
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":\"b64\"}"),
            crit_shape
        );
        assert_eq!(header_error("{\"alg\":\"RS256\",\"crit\":[]}"), crit_shape);
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":null}"),
            crit_shape
        );
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":[\"\"]}"),
            crit_shape
        );
        assert_eq!(header_error("{\"alg\":\"RS256\",\"crit\":[1]}"), crit_shape);
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":[\"exp\"],\"exp\":1}"),
            "Extension Header Parameter \"exp\" is not recognized"
        );
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":[\"b64\"]}"),
            "Extension Header Parameter \"b64\" is missing"
        );
        assert_eq!(
            header_error("{\"alg\":\"RS256\",\"crit\":[\"b64\"],\"b64\":\"no\"}"),
            "The \"b64\" (base64url-encode payload) Header Parameter must be a boolean"
        );
        let unencoded = parse_protected(&protected(
            "{\"alg\":\"RS256\",\"crit\":[\"b64\"],\"b64\":false}",
        ))
        .unwrap();
        assert!(!unencoded.b64 && unencoded.crit_has_b64);
    }

    const ISSUER: &str = "https://login.test.local/tenant/v2.0";

    fn claims_error(payload: &str, now: i64) -> (String, &'static str) {
        let audiences = vec!["api://app".to_string(), "app".to_string()];
        match validate_claims(payload.as_bytes(), ISSUER, &audiences, now) {
            Ok(_) => ("accepted".to_string(), "ok"),
            Err(failure) => (failure.message.clone(), failure.code()),
        }
    }

    #[test]
    fn claims_are_validated_in_jose_order() {
        let base = |extra: &str| format!("{{\"iss\":\"{ISSUER}\",\"aud\":\"api://app\"{extra}}}");
        assert_eq!(
            claims_error(&base(",\"exp\":2000,\"nbf\":900,\"iat\":900"), 1000).1,
            "ok"
        );
        assert_eq!(claims_error(&base(""), 1000).1, "ok");
        assert_eq!(
            claims_error("[1]", 0),
            (
                "JWT Claims Set must be a top-level JSON object".to_string(),
                "invalid_token"
            )
        );
        assert_eq!(
            claims_error("null", 0).0,
            "JWT Claims Set must be a top-level JSON object"
        );
        assert_eq!(
            claims_error("{oops", 0).0,
            "JWT Claims Set must be a top-level JSON object"
        );
        assert_eq!(
            claims_error("{\"aud\":\"api://app\"}", 0),
            (
                "missing required \"iss\" claim".to_string(),
                "invalid_claims"
            )
        );
        assert_eq!(
            claims_error(&format!("{{\"iss\":\"{ISSUER}\"}}"), 0).0,
            "missing required \"aud\" claim"
        );
        // iss is reported before aud when both are missing
        assert_eq!(claims_error("{}", 0).0, "missing required \"iss\" claim");
        assert_eq!(
            claims_error("{\"iss\":null,\"aud\":\"api://app\"}", 0).0,
            "unexpected \"iss\" claim value"
        );
        assert_eq!(
            claims_error("{\"iss\":\"https://evil\",\"aud\":\"api://app\"}", 0).0,
            "unexpected \"iss\" claim value"
        );
        let with_aud = |aud: &str| format!("{{\"iss\":\"{ISSUER}\",\"aud\":{aud}}}");
        assert_eq!(claims_error(&with_aud("[\"x\",\"app\"]"), 0).1, "ok");
        assert_eq!(claims_error(&with_aud("\"app\""), 0).1, "ok");
        assert_eq!(
            claims_error(&with_aud("[\"x\"]"), 0).0,
            "unexpected \"aud\" claim value"
        );
        assert_eq!(
            claims_error(&with_aud("5"), 0).0,
            "unexpected \"aud\" claim value"
        );
        assert_eq!(
            claims_error(&with_aud("null"), 0).0,
            "unexpected \"aud\" claim value"
        );
        assert_eq!(
            claims_error(&with_aud("[]"), 0).0,
            "unexpected \"aud\" claim value"
        );
        assert_eq!(
            claims_error(&base(",\"iat\":null"), 0).0,
            "\"iat\" claim must be a number"
        );
        assert_eq!(
            claims_error(&base(",\"nbf\":\"1\""), 0).0,
            "\"nbf\" claim must be a number"
        );
        assert_eq!(
            claims_error(&base(",\"nbf\":1001"), 1000),
            (
                "\"nbf\" claim timestamp check failed".to_string(),
                "invalid_claims"
            )
        );
        assert_eq!(claims_error(&base(",\"nbf\":1000"), 1000).1, "ok");
        assert_eq!(
            claims_error(&base(",\"exp\":null"), 0).0,
            "\"exp\" claim must be a number"
        );
        assert_eq!(
            claims_error(&base(",\"exp\":1000"), 1000),
            (
                "\"exp\" claim timestamp check failed".to_string(),
                "token_expired"
            )
        );
        assert_eq!(claims_error(&base(",\"exp\":1001"), 1000).1, "ok");
        assert_eq!(claims_error(&base(",\"exp\":1e999"), 1000).1, "ok");
        assert_eq!(
            claims_error(&base(",\"nbf\":5000,\"exp\":1"), 1000).0,
            "\"nbf\" claim timestamp check failed"
        );
    }

    #[test]
    fn selects_the_single_applicable_key() {
        let jwks = LocalJwks::new(js(r#"{"keys":[
                {"kty":"RSA","kid":"a","n":"AQAB","e":"AQAB"},
                {"kty":"RSA","kid":"b","use":"enc","n":"AQAB","e":"AQAB"},
                {"kty":"RSA","kid":"c","alg":"RS512","n":"AQAB","e":"AQAB"},
                {"kty":"RSA","kid":"d","key_ops":["sign"],"n":"AQAB","e":"AQAB"},
                {"kty":"EC","kid":"e","crv":"P-256","x":"AA","y":"AA"}
            ]}"#))
        .unwrap();
        let outcome = |alg: &str, kid: Option<&str>| match jwks.key_for(alg, kid) {
            Ok(_) => "key".to_string(),
            Err(failure) => failure.message,
        };
        assert_eq!(outcome("RS256", Some("a")), "key");
        assert_eq!(
            outcome("RS256", Some("b")),
            "no applicable key found in the JSON Web Key Set"
        );
        assert_eq!(
            outcome("RS256", Some("c")),
            "no applicable key found in the JSON Web Key Set"
        );
        assert_eq!(outcome("RS512", Some("c")), "key");
        assert_eq!(
            outcome("RS256", Some("d")),
            "no applicable key found in the JSON Web Key Set"
        );
        assert_eq!(
            outcome("RS256", Some("missing")),
            "no applicable key found in the JSON Web Key Set"
        );
        // no kid in the header: only the keys usable for RS256 signatures are candidates
        assert_eq!(outcome("RS256", None), "key");
        let twins = LocalJwks::new(js(r#"{"keys":[
                {"kty":"RSA","kid":"a","n":"AQAB","e":"AQAB"},
                {"kty":"RSA","kid":"b","use":"sig","n":"AQAB","e":"AQAB"}
            ]}"#))
        .unwrap();
        assert_eq!(
            twins.key_for("RS256", None).err().map(|f| f.message),
            Some("multiple matching keys found in the JSON Web Key Set".to_string())
        );
        assert!(twins.key_for("RS256", Some("b")).is_ok());
        assert_eq!(
            outcome("HS256", Some("a")),
            "Unsupported \"alg\" value for a JSON Web Key Set"
        );
        assert_eq!(
            outcome("none", None),
            "Unsupported \"alg\" value for a JSON Web Key Set"
        );
        assert_eq!(
            outcome("ES256", Some("e")),
            "alg ES256 is not supported by this server (only RSA signatures are verified)"
        );
        assert_eq!(
            outcome("ES384", Some("e")),
            "no applicable key found in the JSON Web Key Set"
        );
    }

    #[test]
    fn malformed_key_sets_are_rejected() {
        let malformed = |text: &str| {
            LocalJwks::new(js(text))
                .err()
                .map(|failure| failure.message)
        };
        assert_eq!(
            malformed("{}").as_deref(),
            Some("JSON Web Key Set malformed")
        );
        assert_eq!(
            malformed("{\"keys\":[1]}").as_deref(),
            Some("JSON Web Key Set malformed")
        );
        assert_eq!(
            malformed("{\"keys\":[[]]}").as_deref(),
            Some("JSON Web Key Set malformed")
        );
        assert_eq!(
            malformed("[]").as_deref(),
            Some("JSON Web Key Set malformed")
        );
        assert_eq!(malformed("{\"keys\":[]}"), None);
    }

    fn import_error(jwk: &str, alg: &str) -> String {
        match import_rsa_jwk(&js(jwk), alg) {
            Ok(key) => format!("ok:{}", key.bits),
            Err(failure) => failure.message,
        }
    }

    #[test]
    fn exotic_jwks_fail_like_the_webcrypto_import() {
        let modulus: String = "A".repeat(342);
        let good = format!("{{\"kty\":\"RSA\",\"n\":\"{modulus}\",\"e\":\"AQAB\"}}");
        // 342 base64 characters of "A" decode to all zeros
        assert_eq!(import_error(&good, "RS256"), "ok:0");
        let real = format!(
            "{{\"kty\":\"RSA\",\"n\":\"_{}\",\"e\":\"AQAB\"}}",
            "A".repeat(341)
        );
        assert_eq!(import_error(&real, "RS256"), "ok:2048");
        assert_eq!(
            import_error(&real, "RS999"),
            "Invalid or unsupported JWK \"alg\" (Algorithm) Parameter value"
        );
        assert_eq!(
            import_error(&real, "RSA-OAEP"),
            "Invalid or unsupported JWK \"alg\" (Algorithm) Parameter value"
        );
        assert_eq!(
            import_error("{\"kty\":\"RSA\",\"e\":\"AQAB\"}", "RS256"),
            "Invalid keyData"
        );
        assert_eq!(
            import_error("{\"kty\":\"RSA\",\"n\":\"AQAB\"}", "PS256"),
            "Invalid keyData"
        );
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"oth\":[]}",
                "RS256"
            ),
            "RSA JWK \"oth\" (Other Primes Info) Parameter value is not supported"
        );
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"d\":\"AQAB\"}",
                "RS256"
            ),
            "Invalid keyData"
        );
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"d\":\"AQAB\",\"p\":\"A\",\"q\":\"A\",\"dp\":\"A\",\"dq\":\"A\",\"qi\":\"A\"}",
                "RS256"
            ),
            "JSON Web Key Set members must be public keys"
        );
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"d\":\"\"}",
                "RS256"
            ),
            "Unsupported key usage for an RSASSA-PKCS1-v1_5 key"
        );
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"key_ops\":[\"verify\",\"sign\"]}",
                "PS256"
            ),
            "Unsupported key usage for an RSA-PSS key"
        );
        assert!(import_error(
            "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"key_ops\":\"verify\"}",
            "RS256"
        )
        .starts_with("Failed to execute 'importKey' on 'SubtleCrypto': 'key_ops'"));
        assert_eq!(
            import_error(
                "{\"kty\":\"RSA\",\"n\":\"AQAB\",\"e\":\"AQAB\",\"key_ops\":[\"verify\"]}",
                "RS256"
            ),
            "ok:17"
        );
    }

    #[test]
    fn short_moduli_are_refused_before_verifying() {
        let key = RsaKey {
            n: vec![0xff; 128],
            e: vec![1, 0, 1],
            bits: 1024,
        };
        assert_eq!(
            key.verify("RS256", b"data", &[0; 128]).unwrap_err().message,
            "RS256 requires key modulusLength to be 2048 bits or larger"
        );
        let wide = RsaKey {
            n: vec![0xff; 256],
            e: vec![1, 0, 1],
            bits: 2048,
        };
        assert_eq!(
            wide.verify("RS256", b"data", &[0; 256])
                .unwrap_err()
                .message,
            "signature verification failed"
        );
        assert_eq!(
            wide.verify("PS256", b"data", &[]).unwrap_err().message,
            "signature verification failed"
        );
    }

    #[test]
    fn www_authenticate_is_sanitised_but_the_body_keeps_the_text() {
        let rejection = AuthRejection::unauthenticated("invalid_token", "bad \u{0100} token\nx é");
        let header = rejection.www_authenticate().unwrap();
        assert_eq!(
            header,
            "Bearer realm=\"expenses-api\", error=\"invalid_token\", error_description=\"bad ? token?x \u{e9}\""
                .chars()
                .map(|c| c as u32 as u8)
                .collect::<Vec<u8>>()
        );
        assert_eq!(rejection.status(), 401);
        assert_eq!(
            rejection.body(),
            json!({"error": "UNAUTHENTICATED", "message": "bad \u{0100} token\nx é"})
        );
        assert_eq!(AuthRejection::Forbidden.status(), 403);
        assert_eq!(
            AuthRejection::Forbidden.body(),
            json!({"error": "FORBIDDEN", "message": "Account is not on the allowlist"})
        );
        assert!(AuthRejection::Forbidden.www_authenticate().is_none());
    }

    #[test]
    fn graph_token_header_is_trimmed_and_required() {
        assert_eq!(require_graph_token(Some("  abc\t")).unwrap(), "abc");
        assert_eq!(
            require_graph_token(Some("\u{00a0}tok\u{feff}")).unwrap(),
            "tok"
        );
        for missing in [None, Some(""), Some("   "), Some("\u{00a0}")] {
            let err = require_graph_token(missing).unwrap_err();
            assert_eq!(
                err.status_and_body(),
                (
                    400,
                    json!({
                        "error": "GRAPH_TOKEN_MISSING",
                        "message": "X-MS-Graph-Token header is required for Microsoft Graph passthrough routes"
                    })
                )
            );
        }
    }

    #[test]
    fn default_urls_name_the_tenant() {
        assert_eq!(
            default_jwks_url("t1"),
            "https://login.microsoftonline.com/t1/discovery/v2.0/keys"
        );
        assert_eq!(
            default_issuer("t1"),
            "https://login.microsoftonline.com/t1/v2.0"
        );
    }
}
