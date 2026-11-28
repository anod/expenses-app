use super::controller::{default_flag_path, lock, DemoController, SharedRepo};
use super::routes::{handle, DemoRoute};
use crate::clock::{fixed_clock, Clock};
use crate::db::{open_memory, StateRepo};
use crate::http::Req;
use crate::jsfmt;
use crate::jsparse;
use crate::jsval::JsVal;
use crate::model::Account;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use chrono::{TimeZone, Utc};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ALLOWED: &str = "http://localhost:4200";
const FLAG_ON: &str = "{\n  \"enabled\": true\n}";

fn clock() -> Clock {
    fixed_clock(Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap())
}

struct Fixture {
    _dir: tempfile::TempDir,
    flag: PathBuf,
    real: SharedRepo,
    controller: DemoController,
}

fn real_repo(clock: &Clock) -> SharedRepo {
    let conn = open_memory(clock).expect("in-memory database");
    Arc::new(Mutex::new(StateRepo::new(conn, Arc::clone(clock))))
}

fn fixture_with_flag(initial: Option<&[u8]>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("demo-mode.json");
    if let Some(bytes) = initial {
        std::fs::write(&flag, bytes).unwrap();
    }
    let clock = clock();
    let real = real_repo(&clock);
    let controller =
        DemoController::new(Arc::clone(&real), flag.clone(), "UTC".to_string(), clock).unwrap();
    Fixture {
        _dir: dir,
        flag,
        real,
        controller,
    }
}

fn fixture() -> Fixture {
    fixture_with_flag(None)
}

fn request(method: &str, headers: &[(&str, &str)]) -> Req {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    Req {
        method: method.to_string(),
        path: "/api/demo".to_string(),
        query: String::new(),
        headers: map,
    }
}

fn json_body(text: &str) -> JsVal {
    let units: Vec<u16> = text.encode_utf16().collect();
    jsparse::parse(&units).expect("valid JSON")
}

/// Runs `POST /demo` and returns the wire status and body text.
fn post(controller: &DemoController, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    match handle(
        DemoRoute::Post,
        &request("POST", headers),
        &json_body(body),
        controller,
        ALLOWED,
    ) {
        Ok(value) => (200, jsfmt::to_string(&value)),
        Err(error) => {
            let (status, value) = error.status_and_body();
            (status, jsfmt::to_string(&value))
        }
    }
}

fn account(repo: &SharedRepo) -> Account {
    lock(repo).get_account().unwrap()
}

#[test]
fn get_reports_the_current_state() {
    let f = fixture();
    let get = |f: &Fixture| {
        let value = handle(
            DemoRoute::Get,
            &request("GET", &[]),
            &json_body("{}"),
            &f.controller,
            ALLOWED,
        )
        .unwrap();
        jsfmt::to_string(&value)
    };
    assert_eq!(get(&f), r#"{"enabled":false}"#);
    assert_eq!(
        post(&f.controller, &[], r#"{"enabled":true}"#),
        (200, r#"{"enabled":true}"#.to_string())
    );
    assert_eq!(get(&f), r#"{"enabled":true}"#);
}

#[test]
fn enabling_and_disabling_round_trips_without_credentials() {
    let f = fixture();
    assert_eq!(
        post(&f.controller, &[], r#"{"enabled":true}"#),
        (200, r#"{"enabled":true}"#.to_string())
    );
    assert!(f.controller.is_active());
    assert_eq!(
        post(&f.controller, &[], r#"{"enabled":false}"#),
        (200, r#"{"enabled":false}"#.to_string())
    );
    assert!(!f.controller.is_active());
}

#[test]
fn the_body_is_validated_strictly_with_the_node_issue_shapes() {
    let f = fixture();
    let cases = [
        (
            r#"{"enabled":"yes"}"#,
            r#"{"error":"BAD_REQUEST","issues":[{"code":"invalid_type","expected":"boolean","received":"string","path":["enabled"],"message":"Expected boolean, received string"}]}"#,
        ),
        (
            "{}",
            r#"{"error":"BAD_REQUEST","issues":[{"code":"invalid_type","expected":"boolean","received":"undefined","path":["enabled"],"message":"Required"}]}"#,
        ),
        (
            "[]",
            r#"{"error":"BAD_REQUEST","issues":[{"code":"invalid_type","expected":"object","received":"array","path":[],"message":"Expected object, received array"}]}"#,
        ),
        (
            r#"{"enabled":false,"extra":1}"#,
            r#"{"error":"BAD_REQUEST","issues":[{"code":"unrecognized_keys","keys":["extra"],"path":[],"message":"Unrecognized key(s) in object: 'extra'"}]}"#,
        ),
    ];
    for (body, expected) in cases {
        assert_eq!(
            post(&f.controller, &[], body),
            (400, expected.to_string()),
            "{body}"
        );
    }
    assert!(
        !f.controller.is_active(),
        "a rejected body never flips the toggle"
    );
}

#[test]
fn a_foreign_origin_or_referer_is_refused_and_leaves_demo_off() {
    let forbidden = (
        403,
        r#"{"error":"FORBIDDEN_ORIGIN","message":"Origin/Referer does not match the allow-listed SPA origin."}"#
            .to_string(),
    );
    let enable = r#"{"enabled":true}"#;
    let refused: &[&[(&str, &str)]] = &[
        &[("origin", "https://example.invalid")],
        &[("origin", "null")],
        &[("origin", "")],
        &[("origin", "http://localhost:4200/")],
        &[("referer", "http://evil.example/foo")],
        &[("referer", "http://localhost:42001/x")],
        &[("referer", "")],
        &[("origin", "https://evil"), ("referer", "https://evil/")],
        &[
            ("referrer", "https://evil/"),
            ("referer", "http://localhost:4200/x"),
        ],
    ];
    for headers in refused {
        let f = fixture();
        assert_eq!(
            post(&f.controller, headers, enable),
            forbidden,
            "{headers:?}"
        );
        assert!(!f.controller.is_active(), "{headers:?}");
    }
}

#[test]
fn a_matching_origin_or_referer_is_accepted() {
    let accepted: &[&[(&str, &str)]] = &[
        &[],
        &[("origin", "http://localhost:4200")],
        &[("referer", "http://localhost:4200")],
        &[("referer", "http://localhost:4200/settings")],
        &[
            ("origin", "http://localhost:4200"),
            ("referer", "https://evil/"),
        ],
        &[
            ("origin", "https://evil"),
            ("referer", "http://localhost:4200/login"),
        ],
        &[
            ("referrer", "http://localhost:4200/x"),
            ("referer", "https://evil/"),
        ],
    ];
    for headers in accepted {
        let f = fixture();
        assert_eq!(
            post(&f.controller, headers, r#"{"enabled":true}"#),
            (200, r#"{"enabled":true}"#.to_string()),
            "{headers:?}"
        );
    }
}

#[test]
fn the_origin_gate_runs_before_body_validation() {
    let f = fixture();
    let (status, body) = post(
        &f.controller,
        &[("origin", "https://example.invalid")],
        r#"{"enabled":"yes"}"#,
    );
    assert_eq!(status, 403);
    assert!(body.contains("FORBIDDEN_ORIGIN"));
}

#[test]
fn the_flag_file_exists_only_while_demo_is_on() {
    let f = fixture();
    assert!(!f.flag.exists());
    f.controller.set_active(true).unwrap();
    assert_eq!(std::fs::read_to_string(&f.flag).unwrap(), FLAG_ON);
    f.controller.set_active(false).unwrap();
    assert!(!f.flag.exists());
    f.controller.set_active(false).unwrap();
    assert!(!f.flag.exists());
}

#[test]
fn a_persisted_flag_seeds_the_demo_data_at_startup() {
    let f = fixture_with_flag(Some(FLAG_ON.as_bytes()));
    assert!(f.controller.is_active());
    let demo = f.controller.repo();
    assert!(!Arc::ptr_eq(&demo, &f.real));
    let account = account(&demo);
    assert_eq!(account.bank_balance, 18432.5);
    assert_eq!(account.as_of, "2026-11-27");
}

#[test]
fn unreadable_flags_mean_off() {
    let cases: &[&[u8]] = &[
        b"{not json",
        b"",
        b"null",
        b"[]",
        b"\"enabled\"",
        b"5",
        b"{}",
        b"{\"enabled\":\"true\"}",
        b"{\"enabled\":1}",
        b"{\"enabled\":false}",
        b"\xEF\xBB\xBF{\"enabled\":true}",
    ];
    for bytes in cases {
        let f = fixture_with_flag(Some(bytes));
        assert!(
            !f.controller.is_active(),
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
        assert!(Arc::ptr_eq(&f.controller.repo(), &f.real));
    }
}

#[test]
fn a_flag_that_is_a_directory_means_off() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("demo-mode.json");
    std::fs::create_dir(&flag).unwrap();
    let clock = clock();
    let controller =
        DemoController::new(real_repo(&clock), flag, "UTC".to_string(), clock).unwrap();
    assert!(!controller.is_active());
}

#[test]
fn the_flags_directory_is_created_on_demand() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("nested").join("deeper").join("flag.json");
    let clock = clock();
    let controller =
        DemoController::new(real_repo(&clock), flag.clone(), "UTC".to_string(), clock).unwrap();
    assert!(flag.parent().unwrap().is_dir());
    controller.set_active(true).unwrap();
    assert_eq!(std::fs::read_to_string(&flag).unwrap(), FLAG_ON);
}

#[test]
fn demo_edits_never_touch_the_real_repository_and_reset_on_reenable() {
    let f = fixture();
    let real_before = account(&f.real);
    assert!(Arc::ptr_eq(&f.controller.repo(), &f.real));

    f.controller.set_active(true).unwrap();
    let demo = f.controller.repo();
    assert!(!Arc::ptr_eq(&demo, &f.real));
    lock(&demo)
        .upsert_account(&Account {
            bank_balance: 1.0,
            as_of: "2026-11-27".to_string(),
        })
        .unwrap();
    assert_eq!(account(&f.controller.repo()).bank_balance, 1.0);
    assert_eq!(account(&f.real).bank_balance, real_before.bank_balance);
    assert_eq!(account(&f.real).as_of, real_before.as_of);

    // Enabling twice must not reseed (and so must not lose edits)...
    f.controller.set_active(true).unwrap();
    assert_eq!(account(&f.controller.repo()).bank_balance, 1.0);

    // ...but off and on again starts from a fresh seed.
    f.controller.set_active(false).unwrap();
    assert!(Arc::ptr_eq(&f.controller.repo(), &f.real));
    f.controller.set_active(true).unwrap();
    assert_eq!(account(&f.controller.repo()).bank_balance, 18432.5);
}

#[test]
fn the_seeded_settings_read_back_like_the_node_demo() {
    let f = fixture();
    f.controller.set_active(true).unwrap();
    let settings = lock(&f.controller.repo()).get_settings().unwrap();
    assert_eq!(
        jsfmt::to_string(&settings),
        r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X","spendingBudget":null}"#
    );
}

#[test]
fn the_seed_is_complete_and_isolated_from_real_ids() {
    let f = fixture();
    f.controller.set_active(true).unwrap();
    let snapshot = lock(&f.controller.repo()).snapshot().unwrap();
    assert_eq!(snapshot.cards.len(), 2);
    assert_eq!(snapshot.pots.len(), 1);
    assert_eq!(snapshot.recurring.len(), 11);
    assert_eq!(snapshot.ledger.len(), 11);
    assert!(snapshot
        .cards
        .iter()
        .all(|card| card.id.starts_with("demo:")));
    assert!(lock(&f.real).snapshot().unwrap().cards.is_empty());
}

#[test]
fn the_default_flag_sits_beside_the_database() {
    assert_eq!(
        default_flag_path(Path::new("data").join("expenses.db").as_path()),
        Path::new("data").join("demo-mode.json")
    );
    assert_eq!(
        default_flag_path(Path::new("expenses.db")),
        PathBuf::from("demo-mode.json")
    );
}

#[test]
fn a_panicking_holder_does_not_wedge_the_controller() {
    let f = fixture();
    let repo = Arc::clone(&f.real);
    let result = std::thread::spawn(move || {
        let _guard = lock(&repo);
        panic!("poison the mutex");
    })
    .join();
    assert!(result.is_err());
    assert_eq!(account(&f.real).bank_balance, 0.0);
}
