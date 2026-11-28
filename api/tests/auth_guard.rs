//! The bearer guard end to end: tokens signed with real RSA keys, a JWKS served over loopback,
//! the ten minute key cache, the 30 s reload cooldown and the `ver` / `scp` / allowlist rules of
//! the former Node API's `auth.ts`. Expected codes and messages are the ones the Node API answered
//! with.
//!
//! The two RSA keys in `golden/auth-test-keys.json` are throwaway test keys that protect nothing.

#[path = "../src/testkit.rs"]
mod testkit;

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use chrono::{TimeZone, Utc};
use expenses_api::auth::{AuthAccount, AuthRejection, BearerGuard, RemoteJwks};
use expenses_api::clock::Clock;
use ring::rand::SystemRandom;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde_json::{json, Value};
use testkit::{MockResponse, MockServer};

const ISSUER: &str = "https://login.microsoftonline.com/test-tenant/v2.0";
const AUD_API: &str = "api://00000000-0000-0000-0000-000000000abc";
const AUD_GUID: &str = "00000000-0000-0000-0000-000000000abc";
const OID_OK: &str = "user-allowed-oid";
const OID_BAD: &str = "user-blocked-oid";
const NOW: i64 = 1_800_000_000;
const COOLDOWN: i64 = 30;
const CACHE_MAX_AGE: i64 = 600;

const MSG_MISSING_BEARER: &str = "Missing Authorization: Bearer <token>";
const MSG_NO_KEY: &str = "no applicable key found in the JSON Web Key Set";
const MSG_BAD_SIGNATURE: &str = "signature verification failed";
const MSG_NOT_200: &str = "Expected 200 OK from the JSON Web Key Set HTTP response";

struct TestKey {
    pkcs8: Vec<u8>,
    n: String,
}

fn test_keys() -> Vec<TestKey> {
    let file: Value = serde_json::from_str(include_str!("golden/auth-test-keys.json")).unwrap();
    file["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| TestKey {
            pkcs8: STANDARD.decode(key["pkcs8"].as_str().unwrap()).unwrap(),
            n: key["n"].as_str().unwrap().to_string(),
        })
        .collect()
}

fn jwk(kid: &str, key: &TestKey) -> Value {
    json!({ "kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid, "n": key.n, "e": "AQAB" })
}

fn sign_with(key: &TestKey, kid: &str, claims: &Value) -> String {
    let header = json!({ "alg": "RS256", "typ": "JWT", "kid": kid });
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let pair = RsaKeyPair::from_pkcs8(&key.pkcs8).expect("test key");
    let mut signature = vec![0u8; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .expect("sign");
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// A v2.0 token for an allowed account; `null` in `patch` removes a claim.
fn claims(patch: Value) -> Value {
    let mut claims = json!({
        "iss": ISSUER,
        "aud": AUD_API,
        "ver": "2.0",
        "scp": "access",
        "oid": OID_OK,
        "name": "Alice",
        "iat": NOW - 60,
        "nbf": NOW - 60,
        "exp": NOW + 3600,
    });
    for (name, value) in patch.as_object().unwrap() {
        if value.is_null() {
            claims.as_object_mut().unwrap().remove(name);
        } else {
            claims[name.as_str()] = value.clone();
        }
    }
    claims
}

fn unauthenticated(code: &'static str, description: &str) -> AuthRejection {
    AuthRejection::Unauthenticated {
        code,
        description: description.to_string(),
    }
}

struct Served {
    status: u16,
    body: String,
    delay_ms: u64,
}

struct Harness {
    guard: Arc<BearerGuard>,
    server: MockServer,
    served: Arc<Mutex<Served>>,
    now: Arc<AtomicI64>,
    keys: Vec<TestKey>,
}

impl Harness {
    /// A guard whose JWKS endpoint serves the first key as `kid-a`.
    async fn new() -> Self {
        let keys = test_keys();
        let served = Arc::new(Mutex::new(Served {
            status: 200,
            body: json!({ "keys": [jwk("kid-a", &keys[0])] }).to_string(),
            delay_ms: 0,
        }));
        let script = served.clone();
        let server = MockServer::start(move |_| {
            let served = script.lock().unwrap();
            MockResponse::text(served.status, &served.body)
                .with_header("content-type", "application/json")
                .with_delay_ms(served.delay_ms)
        })
        .await;
        let now = Arc::new(AtomicI64::new(NOW));
        let clock: Clock = {
            let now = now.clone();
            Arc::new(move || Utc.timestamp_opt(now.load(Ordering::SeqCst), 0).unwrap())
        };
        let jwks = RemoteJwks::new(&format!("{}/keys", server.origin), clock.clone()).unwrap();
        let guard = BearerGuard::new(
            ISSUER.to_string(),
            vec![AUD_API.to_string(), AUD_GUID.to_string()],
            HashSet::from([OID_OK.to_string()]),
            Arc::new(jwks),
            clock,
        );
        Self {
            guard: Arc::new(guard),
            server,
            served,
            now,
            keys,
        }
    }

    fn serve(&self, status: u16, body: &str) {
        let mut served = self.served.lock().unwrap();
        served.status = status;
        served.body = body.to_string();
    }

    fn serve_keys(&self, keys: &[(&str, usize)]) {
        let keys: Vec<Value> = keys
            .iter()
            .map(|(kid, index)| jwk(kid, &self.keys[*index]))
            .collect();
        self.serve(200, &json!({ "keys": keys }).to_string());
    }

    fn token(&self, patch: Value) -> String {
        sign_with(&self.keys[0], "kid-a", &claims(patch))
    }

    async fn verify(&self, token: &str) -> Result<AuthAccount, AuthRejection> {
        self.guard.verify(Some(&format!("Bearer {token}"))).await
    }

    async fn verify_claims(&self, patch: Value) -> Result<AuthAccount, AuthRejection> {
        self.verify(&self.token(patch)).await
    }

    fn advance(&self, seconds: i64) {
        self.now.fetch_add(seconds, Ordering::SeqCst);
    }

    fn jwks_requests(&self) -> usize {
        self.server.requests().len()
    }
}

fn alice() -> AuthAccount {
    AuthAccount {
        oid: OID_OK.to_string(),
        name: Some("Alice".to_string()),
    }
}

#[tokio::test]
async fn a_signed_v2_token_for_an_allowed_account_is_accepted() {
    let h = Harness::new().await;
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
    assert_eq!(
        h.verify_claims(json!({ "aud": AUD_GUID })).await,
        Ok(alice())
    );
    assert_eq!(
        h.verify_claims(json!({ "aud": ["other", AUD_API] })).await,
        Ok(alice())
    );
    assert_eq!(
        h.verify_claims(json!({ "scp": "User.Read access" })).await,
        Ok(alice())
    );
    assert_eq!(
        h.verify_claims(json!({ "name": null })).await,
        Ok(AuthAccount {
            oid: OID_OK.to_string(),
            name: None
        })
    );
    assert_eq!(h.jwks_requests(), 1, "one fetch serves every token");
}

#[tokio::test]
async fn a_missing_or_malformed_authorization_header_is_refused_without_fetching_keys() {
    let h = Harness::new().await;
    for header in [
        None,
        Some(""),
        Some("Basic abc"),
        Some("NotBearer xyz"),
        Some("Bearer"),
        Some("Bearer "),
    ] {
        assert_eq!(
            h.guard.verify(header).await,
            Err(unauthenticated("invalid_request", MSG_MISSING_BEARER)),
            "{header:?}"
        );
    }
    assert_eq!(
        h.guard.verify(Some("Bearer not-a-jwt")).await,
        Err(unauthenticated("invalid_token", "Invalid Compact JWS"))
    );
    assert_eq!(h.jwks_requests(), 0);

    let refusal = h.guard.verify(None).await.unwrap_err();
    assert_eq!(refusal.status(), 401);
    assert_eq!(
        refusal.body(),
        json!({ "error": "UNAUTHENTICATED", "message": MSG_MISSING_BEARER })
    );
    assert_eq!(
        refusal.www_authenticate().unwrap(),
        format!(
            "Bearer realm=\"expenses-api\", error=\"invalid_request\", error_description=\"{MSG_MISSING_BEARER}\""
        )
        .into_bytes()
    );
}

#[tokio::test]
async fn token_claims_are_enforced_with_the_jose_error_codes() {
    let h = Harness::new().await;
    let cases = [
        (
            json!({ "exp": NOW - 1 }),
            "token_expired",
            "\"exp\" claim timestamp check failed",
        ),
        (
            json!({ "exp": NOW }),
            "token_expired",
            "\"exp\" claim timestamp check failed",
        ),
        (
            json!({ "nbf": NOW + 1 }),
            "invalid_claims",
            "\"nbf\" claim timestamp check failed",
        ),
        (
            json!({ "aud": "api://someone-else" }),
            "invalid_claims",
            "unexpected \"aud\" claim value",
        ),
        (
            json!({ "aud": null }),
            "invalid_claims",
            "missing required \"aud\" claim",
        ),
        (
            json!({ "iss": "https://login.microsoftonline.com/other-tenant/v2.0" }),
            "invalid_claims",
            "unexpected \"iss\" claim value",
        ),
        (
            json!({ "iss": null }),
            "invalid_claims",
            "missing required \"iss\" claim",
        ),
    ];
    for (patch, code, description) in cases {
        assert_eq!(
            h.verify_claims(patch.clone()).await,
            Err(unauthenticated(code, description)),
            "{patch}"
        );
    }
    assert_eq!(
        h.verify_claims(json!({ "exp": NOW + 1 })).await,
        Ok(alice())
    );
    assert_eq!(h.verify_claims(json!({ "nbf": NOW })).await, Ok(alice()));

    let expired = h
        .verify_claims(json!({ "exp": NOW - 1 }))
        .await
        .unwrap_err();
    assert_eq!(
        expired.www_authenticate().unwrap(),
        b"Bearer realm=\"expenses-api\", error=\"token_expired\", error_description=\"\"exp\" claim timestamp check failed\"".to_vec()
    );
}

#[tokio::test]
async fn version_scope_and_allowlist_rules_apply_in_that_order() {
    let h = Harness::new().await;
    let version = unauthenticated("invalid_token", "Only v2.0 tokens are accepted");
    assert_eq!(
        h.verify_claims(json!({ "ver": "1.0" })).await,
        Err(version.clone())
    );
    assert_eq!(
        h.verify_claims(json!({ "ver": null })).await,
        Err(version.clone())
    );
    assert_eq!(
        h.verify_claims(json!({ "ver": "1.0", "scp": null, "oid": OID_BAD }))
            .await,
        Err(version)
    );

    let scope = unauthenticated("insufficient_scope", "Token is missing the 'access' scope");
    for patch in [
        json!({ "scp": null }),
        json!({ "scp": "User.Read Files.ReadWrite" }),
        json!({ "scp": "accessible" }),
        json!({ "scp": ["access"] }),
        json!({ "scp": "" }),
    ] {
        assert_eq!(
            h.verify_claims(patch.clone()).await,
            Err(scope.clone()),
            "{patch}"
        );
    }
    assert_eq!(
        h.verify_claims(json!({ "scp": null, "oid": OID_BAD }))
            .await,
        Err(scope)
    );

    for patch in [
        json!({ "oid": OID_BAD }),
        json!({ "oid": null }),
        json!({ "oid": "" }),
        json!({ "oid": 42 }),
    ] {
        assert_eq!(
            h.verify_claims(patch.clone()).await,
            Err(AuthRejection::Forbidden),
            "{patch}"
        );
    }
    let forbidden = AuthRejection::Forbidden;
    assert_eq!(forbidden.status(), 403);
    assert_eq!(
        forbidden.body(),
        json!({ "error": "FORBIDDEN", "message": "Account is not on the allowlist" })
    );
    assert_eq!(forbidden.www_authenticate(), None);
}

#[tokio::test]
async fn forged_tokens_fail_the_signature_check() {
    let h = Harness::new().await;
    let refused = Err(unauthenticated("invalid_token", MSG_BAD_SIGNATURE));

    // Signed by a key the endpoint does not publish, under the published key id.
    let forged = sign_with(&h.keys[1], "kid-a", &claims(json!({})));
    assert_eq!(h.verify(&forged).await, refused);

    // The payload of one token spliced under the signature of another.
    let blocked = h.token(json!({ "oid": OID_BAD }));
    let allowed = h.token(json!({}));
    let signature_of_blocked = blocked.rsplit('.').next().unwrap();
    let spliced = allowed.rsplit_once('.').unwrap().0.to_string() + "." + signature_of_blocked;
    assert_eq!(h.verify(&spliced).await, refused);

    // A damaged signature.
    let truncated = &allowed[..allowed.len() - 8];
    assert_eq!(h.verify(truncated).await, refused);
    assert_eq!(h.verify(&allowed).await, Ok(alice()));
}

#[tokio::test]
async fn the_key_set_is_cached_for_ten_minutes() {
    let h = Harness::new().await;
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
    h.advance(CACHE_MAX_AGE - 1);
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
    assert_eq!(h.jwks_requests(), 1);
    h.advance(1);
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
    assert_eq!(h.jwks_requests(), 2, "stale after ten minutes");
}

#[tokio::test]
async fn an_unknown_key_id_reloads_the_keys_at_most_once_per_cooldown() {
    let h = Harness::new().await;
    let rotated = sign_with(&h.keys[1], "kid-b", &claims(json!({})));
    let no_key = Err(unauthenticated("invalid_token", MSG_NO_KEY));

    // The very first request loads the set, which starts the cooldown.
    assert_eq!(h.verify(&rotated).await, no_key);
    assert_eq!(h.jwks_requests(), 1);

    h.serve_keys(&[("kid-a", 0), ("kid-b", 1)]);
    h.advance(COOLDOWN - 1);
    assert_eq!(h.verify(&rotated).await, no_key);
    assert_eq!(h.jwks_requests(), 1, "still cooling down");

    h.advance(1);
    assert_eq!(h.verify(&rotated).await, Ok(alice()));
    assert_eq!(h.jwks_requests(), 2);
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
    assert_eq!(h.jwks_requests(), 2, "both keys are cached now");
}

#[tokio::test]
async fn a_failing_key_endpoint_is_reported_and_retried() {
    let h = Harness::new().await;
    h.serve(500, "{}");
    assert_eq!(
        h.verify_claims(json!({})).await,
        Err(unauthenticated("invalid_token", MSG_NOT_200))
    );
    // Nothing is cached, so there is no cooldown and the next request fetches again.
    h.serve(200, "not json");
    assert_eq!(
        h.verify_claims(json!({})).await,
        Err(unauthenticated(
            "invalid_token",
            "Failed to parse the JSON Web Key Set HTTP response as JSON"
        ))
    );
    h.serve(200, "{\"keys\":\"nope\"}");
    assert_eq!(
        h.verify_claims(json!({})).await,
        Err(unauthenticated(
            "invalid_token",
            "JSON Web Key Set malformed"
        ))
    );
    assert_eq!(h.jwks_requests(), 3);

    h.serve_keys(&[("kid-a", 0)]);
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));

    // A stale set is not used when the refresh fails.
    h.advance(CACHE_MAX_AGE);
    h.serve(500, "{}");
    assert_eq!(
        h.verify_claims(json!({})).await,
        Err(unauthenticated("invalid_token", MSG_NOT_200))
    );
    h.serve_keys(&[("kid-a", 0)]);
    assert_eq!(h.verify_claims(json!({})).await, Ok(alice()));
}

#[tokio::test]
async fn concurrent_requests_share_one_key_set_fetch() {
    let h = Harness::new().await;
    h.served.lock().unwrap().delay_ms = 150;
    let token = h.token(json!({}));
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let guard = h.guard.clone();
            let header = format!("Bearer {token}");
            tokio::spawn(async move { guard.verify(Some(&header)).await })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap(), Ok(alice()));
    }
    assert_eq!(h.jwks_requests(), 1);
}
