//! Route tests. The first block ports every case of the Node `forecast/routes.test.ts`; the rest
//! pin the response contracts captured from a real Node server (validation issue wire texts,
//! echo key order, status codes, handling of well-formed but impossible calendar dates).

use super::compute::{
    compute_forecast, compute_forecast_result, forecast_input, serialize_forecast,
};
use super::{handle, Route, ROUTES};
use crate::clock::{fixed_clock, Clock};
use crate::db::{open_memory, StateRepo};
use crate::error::ApiError;
use crate::http::express::{route_in_router, RouterOutcome};
use crate::jsfmt;
use crate::jsparse;
use crate::jsval::JsVal;
use crate::model::{
    Account, BudgetSlot, CreditCard, LedgerEntry, SavingsPot, Settings, SpendingBudget,
};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

const TODAY: &str = "2026-05-01";
const MONTHLY_5: &str = r#"{"kind":"monthly","day":5,"monthEndPolicy":"clamp"}"#;
const MONTHLY_15: &str = r#"{"kind":"monthly","day":15,"monthEndPolicy":"clamp"}"#;
const WEEKLY_FRIDAY: &str = r#"{"kind":"weekly","dayOfWeek":5}"#;
const MONTHLY_PREDICTION: &str = r#"{"kind":"monthly_prediction"}"#;

// ---- helpers ----

fn clock() -> Clock {
    fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap())
}

fn repo() -> StateRepo {
    let clock = clock();
    StateRepo::new(open_memory(&clock).unwrap(), clock)
}

fn body(text: &str) -> JsVal {
    let units: Vec<u16> = text.encode_utf16().collect();
    jsparse::parse_body_text(&units).unwrap()
}

fn run(repo: &StateRepo, route: Route, params: &[&str], text: &str) -> Result<Value, (u16, Value)> {
    let params: Vec<String> = params.iter().map(|param| (*param).to_string()).collect();
    handle(route, &params, &body(text), repo).map_err(|error| error.status_and_body())
}

fn ok(repo: &StateRepo, route: Route, params: &[&str], text: &str) -> Value {
    run(repo, route, params, text)
        .unwrap_or_else(|(status, body)| panic!("{route:?} failed with {status}: {body}"))
}

fn fail(repo: &StateRepo, route: Route, params: &[&str], text: &str) -> (u16, Value) {
    match run(repo, route, params, text) {
        Ok(value) => panic!("{route:?} unexpectedly succeeded: {value}"),
        Err(failure) => failure,
    }
}

/// The JSON text the HTTP layer would send for `value`.
fn wire(value: &Value) -> String {
    jsfmt::to_string(value)
}

fn assert_rejected(name: &str, route: Route, params: &[&str], text: &str, expected: &str) {
    let repo = repo();
    let (status, body) = fail(&repo, route, params, text);
    assert_eq!(status, 400, "{name}");
    assert_eq!(wire(&body), expected, "{name}");
}

fn day<'a>(forecast: &'a Value, date: &str) -> &'a Value {
    forecast["days"]
        .as_array()
        .expect("days is an array")
        .iter()
        .find(|day| day["date"] == date)
        .unwrap_or_else(|| panic!("no forecast day {date}"))
}

fn delta(forecast: &Value, date: &str) -> f64 {
    day(forecast, date)["delta"].as_f64().unwrap()
}

fn balance(forecast: &Value, date: &str) -> f64 {
    day(forecast, date)["balance"].as_f64().unwrap()
}

fn id_of(reply: &Value) -> String {
    reply["entity"]["id"]
        .as_str()
        .expect("entity id")
        .to_string()
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect()
}

fn set_account(repo: &StateRepo, bank_balance: f64) {
    repo.upsert_account(&Account {
        bank_balance,
        as_of: TODAY.to_string(),
    })
    .unwrap();
}

fn ledger_entry(
    id: &str,
    description: &str,
    amount: f64,
    channel: &str,
    date: &str,
    status: &str,
) -> LedgerEntry {
    LedgerEntry {
        id: id.to_string(),
        description: description.to_string(),
        amount,
        channel: channel.to_string(),
        date: date.to_string(),
        status: status.to_string(),
        recurring_id: None,
        occurrence_key: None,
    }
}

fn post_recurring(
    repo: &StateRepo,
    id: &str,
    description: &str,
    amount: f64,
    channel: &str,
    cadence: &str,
    start_date: &str,
) -> Value {
    ok(
        repo,
        Route::PostRecurring,
        &[],
        &format!(
            r#"{{"id":"{id}","description":"{description}","amount":{amount},"channel":"{channel}","cadence":{cadence},"startDate":"{start_date}"}}"#
        ),
    )
}

fn post_pot(repo: &StateRepo, name: &str, balance: f64) -> String {
    let reply = ok(
        repo,
        Route::PostPot,
        &[],
        &format!(r#"{{"name":"{name}","balance":{balance},"asOf":"{TODAY}"}}"#),
    );
    id_of(&reply)
}

// ---- ports of the Node route tests ----

#[test]
fn empty_database_forecast_is_a_breach() {
    let repo = repo();
    let forecast = ok(&repo, Route::GetForecast, &[], "{}");
    assert!(forecast["days"].is_array());
    assert_eq!(forecast["status"], "breach");
}

#[test]
fn patch_account_updates_the_snapshot_and_the_forecast() {
    let repo = repo();
    let reply = ok(
        &repo,
        Route::PatchAccount,
        &[],
        &format!(r#"{{"bankBalance":10000,"asOf":"{TODAY}"}}"#),
    );
    assert_eq!(reply["entity"]["bankBalance"].as_f64(), Some(10000.0));
    assert_eq!(
        reply["forecast"]["days"][0]["balance"].as_f64(),
        Some(10000.0)
    );
}

#[test]
fn patch_account_rejects_a_future_as_of() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PatchAccount,
        &[],
        r#"{"bankBalance":10000,"asOf":"2099-01-01"}"#,
    );
    assert_eq!(status, 400);
}

#[test]
fn patch_account_rejects_a_non_numeric_balance() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PatchAccount,
        &[],
        &format!(r#"{{"bankBalance":"not a number","asOf":"{TODAY}"}}"#),
    );
    assert_eq!(status, 400);
}

#[test]
fn card_lifecycle() {
    let repo = repo();
    let created = ok(
        &repo,
        Route::PostCard,
        &[],
        &format!(r#"{{"name":"Visa","currentDebit":0,"asOf":"{TODAY}","billingDayOfMonth":2}}"#),
    );
    let id = id_of(&created);
    assert!(!id.is_empty());

    ok(
        &repo,
        Route::PatchCard,
        &[&id],
        &format!(r#"{{"name":"Visa","currentDebit":500,"asOf":"{TODAY}","billingDayOfMonth":2}}"#),
    );
    assert_eq!(repo.list_cards().unwrap()[0].current_debit, 500.0);

    ok(&repo, Route::DeleteCard, &[&id], "{}");
    assert!(repo.list_cards().unwrap().is_empty());
}

#[test]
fn card_rejects_billing_day_32() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PostCard,
        &[],
        &format!(r#"{{"name":"Visa","currentDebit":0,"asOf":"{TODAY}","billingDayOfMonth":32}}"#),
    );
    assert_eq!(status, 400);
}

#[test]
fn ledger_post_shows_up_in_the_forecast() {
    let repo = repo();
    set_account(&repo, 10000.0);
    let reply = ok(
        &repo,
        Route::PostLedger,
        &[],
        r#"{"description":"mortgage","amount":-5500,"channel":"bank","date":"2026-06-10","status":"pending"}"#,
    );
    assert_eq!(delta(&reply["forecast"], "2026-06-10"), -5500.0);
}

#[test]
fn ledger_post_needs_both_recurring_fields_or_none() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PostLedger,
        &[],
        r#"{"description":"x","amount":-1,"channel":"bank","date":"2026-06-10","status":"pending","recurringId":"r1"}"#,
    );
    assert_eq!(status, 400);
}

#[test]
fn clearing_a_persisted_entry_flips_its_status() {
    let repo = repo();
    set_account(&repo, 10000.0);
    repo.upsert_ledger(&ledger_entry(
        "lunch",
        "lunch",
        -50.0,
        "bank",
        "2026-06-10",
        "pending",
    ))
    .unwrap();
    let before = ok(&repo, Route::GetForecast, &[], "{}");
    assert_eq!(delta(&before, "2026-06-10"), -50.0);

    let reply = ok(&repo, Route::ClearLedger, &["lunch"], "{}");
    assert_eq!(reply["entity"]["status"], "cleared");
    assert_eq!(delta(&reply["forecast"], "2026-06-10"), 0.0);
    assert_eq!(repo.list_ledger().unwrap()[0].status, "cleared");
}

#[test]
fn clearing_an_unknown_id_is_a_404() {
    let repo = repo();
    let (status, body) = fail(&repo, Route::ClearLedger, &["nope"], "{}");
    assert_eq!(status, 404);
    assert_eq!(wire(&body), r#"{"error":"NOT_FOUND"}"#);
}

#[test]
fn clearing_a_virtual_occurrence_materialises_an_override() {
    let repo = repo();
    set_account(&repo, 10000.0);
    let created = post_recurring(&repo, "rent", "rent", -2000.0, "bank", MONTHLY_15, TODAY);
    let id = id_of(&created);
    assert_eq!(delta(&created["forecast"], "2026-06-15"), -2000.0);

    let reply = ok(
        &repo,
        Route::ClearLedger,
        &[&format!("virtual:{id}:2026-06-15")],
        "{}",
    );
    let entity = &reply["entity"];
    assert_eq!(entity["status"], "cleared");
    assert_eq!(entity["recurringId"], id.as_str());
    assert_eq!(entity["occurrenceKey"], format!("{id}@2026-06-15").as_str());
    assert_eq!(delta(&reply["forecast"], "2026-06-15"), 0.0);
    assert_eq!(delta(&reply["forecast"], "2026-07-15"), -2000.0);

    let stored = repo.list_ledger().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, "cleared");
    assert_eq!(
        stored[0].occurrence_key.as_deref(),
        Some(format!("{id}@2026-06-15").as_str())
    );
}

#[test]
fn clearing_a_virtual_occurrence_of_an_unknown_template_is_a_404() {
    let repo = repo();
    let (status, body) = fail(
        &repo,
        Route::ClearLedger,
        &["virtual:missing-id:2026-06-15"],
        "{}",
    );
    assert_eq!(status, 404);
    assert_eq!(
        wire(&body),
        r#"{"error":"NOT_FOUND","message":"recurring template missing"}"#
    );
}

#[test]
fn recurring_lifecycle() {
    let repo = repo();
    let created = post_recurring(
        &repo,
        "salary",
        "salary",
        15000.0,
        "bank",
        r#"{"kind":"monthly","day":1,"monthEndPolicy":"clamp"}"#,
        TODAY,
    );
    let id = id_of(&created);

    ok(
        &repo,
        Route::PatchRecurring,
        &[&id],
        &format!(
            r#"{{"description":"salary","amount":16000,"channel":"bank","cadence":{{"kind":"monthly","day":1,"monthEndPolicy":"clamp"}},"startDate":"{TODAY}"}}"#
        ),
    );
    assert_eq!(repo.list_recurring().unwrap()[0].amount, 16000.0);

    ok(&repo, Route::DeleteRecurring, &[&id], "{}");
    assert!(repo.list_recurring().unwrap().is_empty());
}

#[test]
fn installment_full_price_round_trips_and_clears() {
    let repo = repo();
    let text = r#"{"id":"inst","description":"ארנונה","amount":-638.59,"channel":"bank","cadence":{"kind":"monthly","day":2,"monthEndPolicy":"clamp"},"startDate":"2026-06-02","endDate":"2027-05-02","fullPrice":-7663.1}"#;
    let created = ok(&repo, Route::PostRecurring, &[], text);
    assert_eq!(created["entity"]["fullPrice"].as_f64(), Some(-7663.1));
    assert_eq!(created["entity"]["description"], "ארנונה");
    assert_eq!(repo.list_recurring().unwrap()[0].full_price, Some(-7663.1));

    // A PATCH that leaves `fullPrice` out clears it.
    let reply = ok(
        &repo,
        Route::PatchRecurring,
        &["inst"],
        r#"{"description":"ארנונה","amount":-638.59,"channel":"bank","cadence":{"kind":"monthly","day":2,"monthEndPolicy":"clamp"},"startDate":"2026-06-02","endDate":"2027-05-02"}"#,
    );
    assert!(reply["entity"].get("fullPrice").is_none());
    assert_eq!(repo.list_recurring().unwrap()[0].full_price, None);
}

#[test]
fn settings_patch_updates_the_entity() {
    let repo = repo();
    let reply = ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"threshold":5000,"timezone":"Asia/Jerusalem","horizonMonths":3,"currency":"ILS"}"#,
    );
    assert_eq!(reply["entity"]["threshold"].as_f64(), Some(5000.0));
    assert_eq!(reply["forecast"]["endDate"], "2026-08-01");
}

#[test]
fn spending_budget_snapshot_flow() {
    let repo = repo();
    set_account(&repo, 10000.0);
    let budget = format!(r#"{{"monthlyAllowance":1000,"remaining":900,"asOf":"{TODAY}"}}"#);

    let reply = ok(
        &repo,
        Route::PatchSettings,
        &[],
        &format!(r#"{{"spendingBudget":{budget}}}"#),
    );
    assert_eq!(wire(&reply["entity"]["spendingBudget"]), budget);
    assert_eq!(
        reply["forecast"]["spendingBudget"]["remainingToday"].as_f64(),
        Some(900.0)
    );
    assert_eq!(balance(&reply["forecast"], "2026-05-10"), 9100.0);

    // An unrelated PATCH keeps the stored budget.
    ok(&repo, Route::PatchSettings, &[], r#"{"threshold":500}"#);
    assert_eq!(
        repo.get_settings().unwrap().spending_budget,
        BudgetSlot::Set(SpendingBudget {
            monthly_allowance: 1000.0,
            remaining: 900.0,
            as_of: TODAY.to_string(),
        })
    );

    // `null` removes it, and the forecast stops spending.
    let cleared = ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"spendingBudget":null}"#,
    );
    assert!(cleared["entity"]["spendingBudget"].is_null());
    let days = cleared["forecast"]["days"].as_array().unwrap();
    assert!(days
        .iter()
        .all(|day| day["balance"].as_f64() == Some(10000.0)));
}

#[test]
fn invalid_spending_budgets_are_rejected_and_not_stored() {
    let repo = repo();
    let budgets = [
        format!(r#"{{"monthlyAllowance":-1,"remaining":0,"asOf":"{TODAY}"}}"#),
        format!(r#"{{"monthlyAllowance":1,"remaining":1.001,"asOf":"{TODAY}"}}"#),
        format!(r#"{{"monthlyAllowance":1,"asOf":"{TODAY}"}}"#),
        r#"{"monthlyAllowance":1,"remaining":1,"asOf":"2026-02-30"}"#.to_string(),
        r#"{"monthlyAllowance":1,"remaining":1,"asOf":"2099-01-01"}"#.to_string(),
    ];
    for budget in budgets {
        let (status, _) = fail(
            &repo,
            Route::PatchSettings,
            &[],
            &format!(r#"{{"spendingBudget":{budget}}}"#),
        );
        assert_eq!(status, 400, "{budget}");
        assert!(
            !matches!(
                repo.get_settings().unwrap().spending_budget,
                BudgetSlot::Set(_)
            ),
            "{budget}"
        );
    }
}

#[test]
fn esop_symbols_survive_unrelated_settings_patches() {
    let repo = repo();
    ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"esopStockSymbol":"ACME","esopFxSymbol":"USDILS=X"}"#,
    );
    let reply = ok(&repo, Route::PatchSettings, &[], r#"{"threshold":6000}"#);
    assert_eq!(reply["entity"]["threshold"].as_f64(), Some(6000.0));
    assert_eq!(reply["entity"]["esopStockSymbol"], "ACME");
    assert_eq!(reply["entity"]["esopFxSymbol"], "USDILS=X");
}

#[test]
fn weekly_cadence_is_echoed() {
    let repo = repo();
    let reply = post_recurring(
        &repo,
        "therapy",
        "therapy",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    assert_eq!(wire(&reply["entity"]["cadence"]), WEEKLY_FRIDAY);
}

#[test]
fn monthly_prediction_cadence_is_echoed() {
    let repo = repo();
    let reply = post_recurring(
        &repo,
        "supermarket",
        "supermarket prediction",
        -1500.0,
        "bank",
        MONTHLY_PREDICTION,
        "2026-06-01",
    );
    assert_eq!(wire(&reply["entity"]["cadence"]), MONTHLY_PREDICTION);
}

#[test]
fn recurring_needs_a_cadence_or_a_day() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PostRecurring,
        &[],
        r#"{"description":"x","amount":-1,"channel":"bank","startDate":"2026-06-01"}"#,
    );
    assert_eq!(status, 400);
}

#[test]
fn skipping_a_weekly_occurrence_records_it() {
    let repo = repo();
    post_recurring(
        &repo,
        "therapy",
        "therapy",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    let reply = ok(&repo, Route::PostSkip, &["therapy", "2026-06-12"], "{}");
    assert_eq!(reply["entity"]["skips"], json!(["2026-06-12"]));
}

#[test]
fn skipping_a_monthly_prediction_only_accepts_its_synthetic_date() {
    let repo = repo();
    post_recurring(
        &repo,
        "super",
        "super",
        -1500.0,
        "bank",
        MONTHLY_PREDICTION,
        "2026-06-01",
    );

    let (status, body) = fail(&repo, Route::PostSkip, &["super", "2026-06-12"], "{}");
    assert_eq!(status, 400);
    assert_eq!(
        wire(&body),
        r#"{"error":"VALIDATION","message":"date must match the synthetic monthly prediction occurrence (2026-06-10)"}"#
    );

    let reply = ok(&repo, Route::PostSkip, &["super", "2026-06-10"], "{}");
    assert_eq!(reply["entity"]["skips"], json!(["2026-06-10"]));
}

#[test]
fn skipping_drops_a_pending_override() {
    let repo = repo();
    post_recurring(
        &repo,
        "therapy",
        "therapy",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    let mut pending = ledger_entry("ov", "therapy", -250.0, "bank", "2026-06-12", "pending");
    pending.recurring_id = Some("therapy".to_string());
    pending.occurrence_key = Some("therapy@2026-06-12".to_string());
    repo.upsert_ledger(&pending).unwrap();

    let reply = ok(&repo, Route::PostSkip, &["therapy", "2026-06-12"], "{}");
    assert_eq!(reply["entity"]["skips"], json!(["2026-06-12"]));
    assert!(repo.list_ledger().unwrap().is_empty());
}

#[test]
fn skipping_conflicts_with_a_cleared_override() {
    let repo = repo();
    post_recurring(
        &repo,
        "therapy",
        "therapy",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    let mut cleared = ledger_entry("ov", "therapy", -250.0, "bank", "2026-06-12", "cleared");
    cleared.recurring_id = Some("therapy".to_string());
    cleared.occurrence_key = Some("therapy@2026-06-12".to_string());
    repo.upsert_ledger(&cleared).unwrap();

    let (status, body) = fail(&repo, Route::PostSkip, &["therapy", "2026-06-12"], "{}");
    assert_eq!(status, 409);
    assert_eq!(
        wire(&body),
        r#"{"error":"SKIP_CONFLICT_CLEARED","message":"A cleared ledger override exists for this occurrence. Un-clear it before marking the occurrence as skipped.","overrideId":"ov"}"#
    );
    assert_eq!(repo.list_ledger().unwrap().len(), 1);
    assert!(repo.list_recurring().unwrap()[0].skips.is_empty());
}

#[test]
fn skip_routes_validate_the_date_then_the_template() {
    let repo = repo();
    post_recurring(&repo, "x", "x", -1.0, "bank", MONTHLY_5, "2026-06-05");

    let (status, body) = fail(&repo, Route::PostSkip, &["x", "not-a-date"], "{}");
    assert_eq!(status, 400);
    assert_eq!(
        wire(&body),
        r#"{"error":"VALIDATION","message":"date must be YYYY-MM-DD"}"#
    );
    let (status, _) = fail(&repo, Route::DeleteSkip, &["x", "not-a-date"], "{}");
    assert_eq!(status, 400);

    for route in [Route::PostSkip, Route::DeleteSkip] {
        let (status, body) = fail(&repo, route, &["missing", "2026-06-12"], "{}");
        assert_eq!(status, 404);
        assert_eq!(wire(&body), r#"{"error":"NOT_FOUND"}"#);
    }
}

#[test]
fn deleting_a_skip_removes_it() {
    let repo = repo();
    post_recurring(
        &repo,
        "therapy",
        "therapy",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    ok(&repo, Route::PostSkip, &["therapy", "2026-06-12"], "{}");
    // The same skip twice is harmless.
    let again = ok(&repo, Route::PostSkip, &["therapy", "2026-06-12"], "{}");
    assert_eq!(again["entity"]["skips"], json!(["2026-06-12"]));

    let reply = ok(&repo, Route::DeleteSkip, &["therapy", "2026-06-12"], "{}");
    assert!(reply["entity"].get("skips").is_none());
    let reply = ok(&repo, Route::DeleteSkip, &["therapy", "2026-06-12"], "{}");
    assert!(reply["entity"].get("skips").is_none());
}

#[test]
fn deleting_a_monthly_prediction_skip_checks_the_synthetic_date() {
    let repo = repo();
    post_recurring(
        &repo,
        "super",
        "super",
        -1500.0,
        "bank",
        MONTHLY_PREDICTION,
        "2026-06-01",
    );
    repo.add_skip("super", "2026-06-10").unwrap();

    let (status, _) = fail(&repo, Route::DeleteSkip, &["super", "2026-06-12"], "{}");
    assert_eq!(status, 400);
    let reply = ok(&repo, Route::DeleteSkip, &["super", "2026-06-10"], "{}");
    assert!(reply["entity"].get("skips").is_none());
}

#[test]
fn pots_lifecycle() {
    let repo = repo();
    let created = ok(
        &repo,
        Route::PostPot,
        &[],
        &format!(r#"{{"name":"Rainy day fund","balance":1000,"asOf":"{TODAY}"}}"#),
    );
    let id = id_of(&created);
    assert_eq!(created["entity"]["balance"].as_f64(), Some(1000.0));
    assert_eq!(created["forecast"]["pots"].as_array().unwrap().len(), 1);

    let patched = ok(
        &repo,
        Route::PatchPot,
        &[&id],
        &format!(r#"{{"name":"Rainy day fund","balance":2500,"asOf":"{TODAY}"}}"#),
    );
    assert_eq!(patched["entity"]["balance"].as_f64(), Some(2500.0));

    let listed = ok(&repo, Route::GetPots, &[], "{}");
    assert_eq!(listed.as_array().unwrap().len(), 1);

    let deleted = ok(&repo, Route::DeletePot, &[&id], "{}");
    assert!(deleted["forecast"]["pots"].as_array().unwrap().is_empty());
}

#[test]
fn pots_reject_a_future_as_of_or_a_negative_balance() {
    let repo = repo();
    let (status, _) = fail(
        &repo,
        Route::PostPot,
        &[],
        r#"{"name":"p","balance":1,"asOf":"2099-01-01"}"#,
    );
    assert_eq!(status, 400);
    let (status, _) = fail(
        &repo,
        Route::PostPot,
        &[],
        &format!(r#"{{"name":"p","balance":-1,"asOf":"{TODAY}"}}"#),
    );
    assert_eq!(status, 400);
}

#[test]
fn monthly_contribution_moves_money_into_the_pot() {
    let repo = repo();
    let pot_id = post_pot(&repo, "Rainy", 1000.0);
    set_account(&repo, 20000.0);
    let reply = post_recurring(
        &repo,
        "save",
        "save",
        -1500.0,
        &format!("savings:{pot_id}"),
        r#"{"kind":"monthly","day":10,"monthEndPolicy":"clamp"}"#,
        TODAY,
    );
    let forecast = &reply["forecast"];
    let pot = &forecast["pots"][0];
    assert_eq!(pot["potId"], pot_id.as_str());
    assert_eq!(pot["contributedInWindow"].as_f64(), Some(9000.0));
    assert_eq!(pot["closingBalance"].as_f64(), Some(10000.0));
    let days = forecast["days"].as_array().unwrap();
    assert_eq!(days.last().unwrap()["balance"].as_f64(), Some(11000.0));
}

#[test]
fn a_savings_channel_needs_an_existing_pot() {
    let repo = repo();
    let (status, body) = fail(
        &repo,
        Route::PostRecurring,
        &[],
        &format!(
            r#"{{"description":"x","amount":-1,"channel":"savings:ghost","cadence":{MONTHLY_5},"startDate":"{TODAY}"}}"#
        ),
    );
    assert_eq!(status, 400);
    assert_eq!(
        wire(&body),
        r#"{"error":"BAD_REQUEST","message":"unknown savings pot ghost"}"#
    );

    for (route, params) in [
        (Route::PostLedger, vec![]),
        (Route::PatchLedger, vec!["e1"]),
    ] {
        let (status, body) = fail(
            &repo,
            route,
            &params,
            r#"{"description":"x","amount":-1,"channel":"savings:ghost","date":"2026-06-10"}"#,
        );
        assert_eq!(status, 400, "{route:?}");
        assert_eq!(
            wire(&body),
            r#"{"error":"BAD_REQUEST","message":"unknown savings pot ghost"}"#
        );
    }
}

#[test]
fn deleting_a_pot_removes_what_targets_its_channel() {
    let repo = repo();
    let pot_id = post_pot(&repo, "Rainy", 1000.0);
    let channel = format!("savings:{pot_id}");
    post_recurring(&repo, "save", "save", -100.0, &channel, MONTHLY_5, TODAY);
    ok(
        &repo,
        Route::PostLedger,
        &[],
        &format!(
            r#"{{"description":"move","amount":-50,"channel":"{channel}","date":"2026-06-10","status":"pending"}}"#
        ),
    );

    let reply = ok(&repo, Route::DeletePot, &[&pot_id], "{}");
    assert!(repo.list_recurring().unwrap().is_empty());
    assert!(repo.list_ledger().unwrap().is_empty());
    assert!(reply["forecast"]["days"].is_array());
}

// ---- response contracts captured from Node ----

#[test]
fn validation_failures_match_the_node_wire_format() {
    assert_rejected(
        "acct:types",
        Route::PatchAccount,
        &[],
        r#"{"bankBalance":"x","asOf":5}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"number","received":"string","path":["bankBalance"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"string","received":"number","path":["asOf"],"message":"Expected string, received number"}]}"#,
    );
    assert_rejected(
        "card:types",
        Route::PostCard,
        &[],
        r#"{"id":5,"name":5,"currentDebit":"x","asOf":[],"billingDayOfMonth":"x","mode":5}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"string","received":"number","path":["id"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["name"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["currentDebit"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"string","received":"array","path":["asOf"],"message":"Expected string, received array"},{"code":"invalid_type","expected":"number","received":"string","path":["billingDayOfMonth"],"message":"Expected number, received string"},{"expected":"'credit' | 'debit'","received":"number","code":"invalid_type","path":["mode"],"message":"Expected 'credit' | 'debit', received number"}]}"#,
    );
    assert_rejected(
        "card:ranges",
        Route::PostCard,
        &[],
        r#"{"name":"","currentDebit":-1,"asOf":"2000-01-01","billingDayOfMonth":0}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["name"]},{"code":"too_small","minimum":0,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 0","path":["currentDebit"]},{"code":"too_small","minimum":1,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 1","path":["billingDayOfMonth"]}]}"#,
    );
    assert_rejected(
        "led:types",
        Route::PostLedger,
        &[],
        r#"{"description":5,"amount":"x","channel":5,"date":5,"status":5,"recurringId":5,"occurrenceKey":5}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"string","received":"number","path":["description"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["amount"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"string","received":"number","path":["channel"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["date"],"message":"Expected string, received number"},{"expected":"'pending' | 'cleared'","received":"number","code":"invalid_type","path":["status"],"message":"Expected 'pending' | 'cleared', received number"},{"code":"invalid_type","expected":"string","received":"number","path":["recurringId"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["occurrenceKey"],"message":"Expected string, received number"}]}"#,
    );
    assert_rejected(
        "led:status",
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"2000-01-01","status":"x"}"#,
        r#"{"error":"VALIDATION","issues":[{"received":"x","code":"invalid_enum_value","options":["pending","cleared"],"path":["status"],"message":"Invalid enum value. Expected 'pending' | 'cleared', received 'x'"}]}"#,
    );
    assert_rejected(
        "led:channel",
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"weird","date":"2000-01-01"}"#,
        r#"{"error":"VALIDATION","issues":[{"validation":"regex","code":"invalid_string","message":"channel must be \"bank\", \"cc:<cardId>\" or \"savings:<potId>\"","path":["channel"]}]}"#,
    );
    assert_rejected(
        "set:types",
        Route::PatchSettings,
        &[],
        r#"{"threshold":"x","timezone":5,"horizonMonths":"x","currency":"USD","workbookUrl":5,"esopStockSymbol":5,"esopFxSymbol":5,"spendingBudget":5}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"number","received":"string","path":["threshold"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"string","received":"number","path":["timezone"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["horizonMonths"],"message":"Expected number, received string"},{"received":"USD","code":"invalid_literal","expected":"ILS","path":["currency"],"message":"Invalid literal value, expected \"ILS\""},{"code":"invalid_union","unionErrors":[{"issues":[{"code":"invalid_type","expected":"string","received":"number","path":["workbookUrl"],"message":"Expected string, received number"}],"name":"ZodError"},{"issues":[{"received":5,"code":"invalid_literal","expected":"","path":["workbookUrl"],"message":"Invalid literal value, expected \"\""}],"name":"ZodError"}],"path":["workbookUrl"],"message":"Invalid input"},{"code":"invalid_type","expected":"string","received":"number","path":["esopStockSymbol"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["esopFxSymbol"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"object","received":"number","path":["spendingBudget"],"message":"Expected object, received number"}]}"#,
    );
    assert_rejected(
        "set:budget-bad2",
        Route::PatchSettings,
        &[],
        r#"{"spendingBudget":{"monthlyAllowance":"x","remaining":null,"asOf":"x"}}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"number","received":"string","path":["spendingBudget","monthlyAllowance"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"number","received":"null","path":["spendingBudget","remaining"],"message":"Expected number, received null"},{"validation":"regex","code":"invalid_string","message":"must be YYYY-MM-DD","path":["spendingBudget","asOf"]},{"code":"custom","message":"must be a real calendar date","path":["spendingBudget","asOf"]}]}"#,
    );
    assert_rejected(
        "rec:types",
        Route::PostRecurring,
        &[],
        r#"{"description":5,"amount":"x","channel":5,"startDate":5,"endDate":5,"fullPrice":"x","cadence":5,"day":"x","monthEndPolicy":"x"}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"string","received":"number","path":["description"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["amount"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"string","received":"number","path":["channel"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["startDate"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"string","received":"number","path":["endDate"],"message":"Expected string, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["fullPrice"],"message":"Expected number, received string"},{"code":"invalid_type","expected":"object","received":"number","path":["cadence"],"message":"Expected object, received number"},{"code":"invalid_type","expected":"number","received":"string","path":["day"],"message":"Expected number, received string"},{"received":"x","code":"invalid_literal","expected":"clamp","path":["monthEndPolicy"],"message":"Invalid literal value, expected \"clamp\""}]}"#,
    );
    assert_rejected(
        "rec:day-32",
        Route::PostRecurring,
        &[],
        r#"{"description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01","day":32,"monthEndPolicy":"x"}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"too_big","maximum":31,"type":"number","inclusive":true,"exact":false,"message":"Number must be less than or equal to 31","path":["day"]},{"received":"x","code":"invalid_literal","expected":"clamp","path":["monthEndPolicy"],"message":"Invalid literal value, expected \"clamp\""}]}"#,
    );
    assert_rejected(
        "rec:cad-monthly-bad",
        Route::PostRecurring,
        &[],
        r#"{"description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01","day":5,"cadence":{"kind":"monthly","day":40,"monthEndPolicy":"x"}}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"too_big","maximum":31,"type":"number","inclusive":true,"exact":false,"message":"Number must be less than or equal to 31","path":["cadence","day"]},{"received":"x","code":"invalid_literal","expected":"clamp","path":["cadence","monthEndPolicy"],"message":"Invalid literal value, expected \"clamp\""}]}"#,
    );
    assert_rejected(
        "pot:empty",
        Route::PostPot,
        &[],
        "{}",
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"string","received":"undefined","path":["name"],"message":"Required"},{"code":"invalid_type","expected":"number","received":"undefined","path":["balance"],"message":"Required"},{"code":"invalid_type","expected":"string","received":"undefined","path":["asOf"],"message":"Required"}]}"#,
    );
    assert_rejected(
        "set:ranges2",
        Route::PatchSettings,
        &[],
        &format!(r#"{{"timezone":"{}","horizonMonths":25}}"#, "x".repeat(65)),
        r#"{"error":"VALIDATION","issues":[{"code":"too_big","maximum":64,"type":"string","inclusive":true,"exact":false,"message":"String must contain at most 64 character(s)","path":["timezone"]},{"code":"too_big","maximum":24,"type":"number","inclusive":true,"exact":false,"message":"Number must be less than or equal to 24","path":["horizonMonths"]}]}"#,
    );
}

#[test]
fn ledger_pair_rule_and_other_schema_edges_match_node() {
    let pair = r#"{"error":"VALIDATION","issues":[{"code":"custom","message":"recurringId and occurrenceKey must be both set or both null","path":[]}]}"#;
    assert_rejected(
        "led:pair1",
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"2000-01-01","recurringId":"r"}"#,
        pair,
    );
    assert_rejected(
        "led:pair2",
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"2000-01-01","occurrenceKey":"k"}"#,
        pair,
    );
    // Empty strings fail their own length checks and the pair rule stays quiet.
    assert_rejected(
        "led:pair-empty",
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"2000-01-01","recurringId":"","occurrenceKey":""}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["recurringId"]},{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["occurrenceKey"]}]}"#,
    );
    assert_rejected(
        "rec:nocad",
        Route::PostRecurring,
        &[],
        r#"{"description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01"}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"custom","message":"either `cadence` or top-level `day` must be provided","path":[]}]}"#,
    );
    assert_rejected(
        "card:float-day",
        Route::PostCard,
        &[],
        r#"{"name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":1.5}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"integer","received":"float","message":"Expected integer, received float","path":["billingDayOfMonth"]}]}"#,
    );
}

#[test]
fn future_as_of_messages_name_the_entity_and_today() {
    let repo = repo();
    let cases = [
        (
            Route::PatchAccount,
            r#"{"bankBalance":1,"asOf":"9999-12-31"}"#,
            "account",
        ),
        (
            Route::PostCard,
            r#"{"name":"c","currentDebit":1,"asOf":"9999-12-31","billingDayOfMonth":5}"#,
            "card",
        ),
        (
            Route::PostPot,
            r#"{"name":"p","balance":1,"asOf":"9999-12-31"}"#,
            "savings pot",
        ),
    ];
    for (route, text, what) in cases {
        let (status, body) = fail(&repo, route, &[], text);
        assert_eq!(status, 400, "{what}");
        assert_eq!(
            wire(&body),
            format!(
                r#"{{"error":"BAD_REQUEST","message":"{what} asOf must not be in the future (got 9999-12-31, today={TODAY})"}}"#
            )
        );
    }
    // Ledger dates may lie in the future.
    ok(
        &repo,
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"9999-12-31"}"#,
    );
}

#[test]
fn a_foreign_key_violation_is_a_500_with_sqlites_message() {
    let repo = repo();
    let (status, body) = fail(
        &repo,
        Route::PostLedger,
        &[],
        r#"{"description":"d","amount":1,"channel":"bank","date":"2000-01-01","status":"pending","recurringId":"nope","occurrenceKey":"nope@2000-01-01"}"#,
    );
    assert_eq!(status, 500);
    assert_eq!(
        wire(&body),
        r#"{"error":"INTERNAL_ERROR","message":"FOREIGN KEY constraint failed"}"#
    );
}

#[test]
fn echo_key_order_follows_the_spread_semantics() {
    let repo = repo();
    let card = ok(
        &repo,
        Route::PostCard,
        &[],
        r#"{"name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":5}"#,
    );
    assert_eq!(
        keys(&card["entity"]),
        [
            "name",
            "currentDebit",
            "asOf",
            "billingDayOfMonth",
            "id",
            "excelOwned"
        ]
    );
    let card = ok(
        &repo,
        Route::PostCard,
        &[],
        r#"{"id":"c2","name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":5,"mode":"debit"}"#,
    );
    assert_eq!(
        keys(&card["entity"]),
        [
            "id",
            "name",
            "currentDebit",
            "asOf",
            "billingDayOfMonth",
            "excelOwned",
            "mode"
        ]
    );

    let pot = ok(
        &repo,
        Route::PostPot,
        &[],
        r#"{"name":"p","balance":1,"asOf":"2000-01-01"}"#,
    );
    assert_eq!(keys(&pot["entity"]), ["name", "balance", "asOf", "id"]);
    let pot = ok(
        &repo,
        Route::PostPot,
        &[],
        r#"{"id":"p2","name":"p","balance":1,"asOf":"2000-01-01"}"#,
    );
    assert_eq!(keys(&pot["entity"]), ["id", "name", "balance", "asOf"]);

    // Reads and PATCH echoes come from the database row: `id` first, a stored mode last.
    let patched = ok(
        &repo,
        Route::PatchCard,
        &["c2"],
        r#"{"name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":5}"#,
    );
    assert_eq!(
        wire(&patched["entity"]),
        r#"{"id":"c2","name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":5,"excelOwned":false,"mode":"credit"}"#
    );
}

#[test]
fn a_patch_uses_the_url_id_and_keeps_excel_ownership() {
    let repo = repo();
    repo.upsert_card(&CreditCard {
        id: "x".to_string(),
        name: "from excel".to_string(),
        current_debit: 5.0,
        as_of: "2000-01-01".to_string(),
        billing_day_of_month: 3,
        excel_owned: true,
        mode: Some("credit".to_string()),
    })
    .unwrap();
    let reply = ok(
        &repo,
        Route::PatchCard,
        &["x"],
        r#"{"id":"ignored","name":"c","currentDebit":1,"asOf":"2000-01-01","billingDayOfMonth":5}"#,
    );
    assert_eq!(reply["entity"]["id"], "x");
    assert_eq!(reply["entity"]["excelOwned"], true);

    let reply = ok(
        &repo,
        Route::PatchLedger,
        &["xyz"],
        r#"{"id":"ignored","description":"d","amount":1,"channel":"bank","date":"2000-01-01"}"#,
    );
    assert_eq!(
        wire(&reply["entity"]),
        r#"{"id":"xyz","description":"d","amount":1,"channel":"bank","date":"2000-01-01","status":"pending"}"#
    );
}

#[test]
fn patching_or_deleting_a_missing_id_succeeds() {
    let repo = repo();
    let pot = ok(
        &repo,
        Route::PatchPot,
        &["fresh"],
        r#"{"name":"p","balance":1,"asOf":"2000-01-01"}"#,
    );
    assert_eq!(
        wire(&pot["entity"]),
        r#"{"id":"fresh","name":"p","balance":1,"asOf":"2000-01-01"}"#
    );

    // The template is created by the upsert before it is read back.
    let template = ok(
        &repo,
        Route::PatchRecurring,
        &["nope"],
        r#"{"description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01","day":5}"#,
    );
    assert_eq!(template["entity"]["id"], "nope");

    for (route, id) in [
        (Route::DeleteCard, "ghost"),
        (Route::DeletePot, "ghost"),
        (Route::DeleteLedger, "ghost"),
        (Route::DeleteRecurring, "ghost"),
    ] {
        let reply = ok(&repo, route, &[id], "{}");
        assert_eq!(keys(&reply), ["forecast"], "{route:?}");
    }
}

#[test]
fn recurring_echo_matches_the_stored_template() {
    let repo = repo();
    let reply = ok(
        &repo,
        Route::PostRecurring,
        &[],
        r#"{"id":"rid","description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01","day":5,"cadence":{"kind":"monthly","day":31}}"#,
    );
    // `cadence` wins over `day`, and the default month-end policy is spelled out.
    assert_eq!(
        wire(&reply["entity"]),
        r#"{"id":"rid","description":"r","amount":-1,"channel":"bank","cadence":{"kind":"monthly","day":31,"monthEndPolicy":"clamp"},"startDate":"2000-01-01"}"#
    );

    let reply = ok(
        &repo,
        Route::PostRecurring,
        &[],
        r#"{"id":"w","description":"r","amount":-1,"channel":"bank","startDate":"2000-01-01","endDate":"2000-03-01","fullPrice":100,"cadence":{"kind":"weekly","dayOfWeek":2,"ignored":true}}"#,
    );
    assert_eq!(
        wire(&reply["entity"]),
        r#"{"id":"w","description":"r","amount":-1,"channel":"bank","cadence":{"kind":"weekly","dayOfWeek":2},"startDate":"2000-01-01","endDate":"2000-03-01","fullPrice":100}"#
    );
}

#[test]
fn reads_return_the_stored_state() {
    let repo = repo();
    assert_eq!(
        wire(&ok(&repo, Route::GetAccount, &[], "{}")),
        r#"{"bankBalance":0,"asOf":"2026-05-01"}"#
    );
    // Without a stored row the defaults carry neither a budget nor a workbook URL.
    assert_eq!(
        wire(&ok(&repo, Route::GetSettings, &[], "{}")),
        r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X"}"#
    );
    for route in [
        Route::GetCards,
        Route::GetPots,
        Route::GetLedger,
        Route::GetRecurring,
    ] {
        assert_eq!(wire(&ok(&repo, route, &[], "{}")), "[]", "{route:?}");
    }

    repo.upsert_pot(&SavingsPot {
        id: "b".to_string(),
        name: "B".to_string(),
        balance: 1.0,
        as_of: TODAY.to_string(),
    })
    .unwrap();
    repo.upsert_pot(&SavingsPot {
        id: "a".to_string(),
        name: "A".to_string(),
        balance: 2.0,
        as_of: TODAY.to_string(),
    })
    .unwrap();
    let pots = ok(&repo, Route::GetPots, &[], "{}");
    assert_eq!(pots[0]["id"], "a");
    assert_eq!(pots[1]["id"], "b");
}

/// The server sends the plain reads from `Read::json` (rows straight to JSON text); `handle`
/// (rows through a `Value` tree) defines what that text must be, byte for byte.
fn assert_typed_reads_match(repo: &StateRepo, stage: &str) {
    let mut served = 0;
    for def in ROUTES {
        let plain = def.method == "get" && def.handler != Route::GetForecast;
        assert_eq!(
            def.handler.plain_read().is_some(),
            plain,
            "{:?}",
            def.handler
        );
        let Some(read) = def.handler.plain_read() else {
            continue;
        };
        let typed = String::from_utf8(read.json(repo).unwrap()).unwrap();
        let expected = wire(&ok(repo, def.handler, &[], "{}"));
        assert_eq!(typed, expected, "{stage}: {:?}", def.handler);
        served += 1;
    }
    assert_eq!(served, 6);
}

#[test]
fn the_typed_reads_are_byte_identical_to_the_value_path() {
    let repo = repo();
    assert_typed_reads_match(&repo, "empty");

    set_account(&repo, -0.0);
    assert_typed_reads_match(&repo, "negative zero balance");
    set_account(&repo, -1234.5);

    let awkward = "q\"uote \\ back\nline\ttab\u{1}\u{1f}\u{7f} é \u{2028}\u{1F600} דביט";
    for (id, debit, billing_day, excel_owned, mode) in [
        ("c3", 0.1 + 0.2, 31, false, None),
        ("c1", 1e21, 5, true, Some("credit")),
        ("c2", 1e-7, 1, false, Some("debit")),
    ] {
        repo.upsert_card(&CreditCard {
            id: id.to_string(),
            name: format!("{awkward} {id}"),
            current_debit: debit,
            as_of: TODAY.to_string(),
            billing_day_of_month: billing_day,
            excel_owned,
            mode: mode.map(str::to_string),
        })
        .unwrap();
    }
    for (id, name, balance) in [
        ("p2", "Zed", 12.0),
        ("p1", "alpha", 0.5),
        ("p3", awkward, 1e21),
    ] {
        repo.upsert_pot(&SavingsPot {
            id: id.to_string(),
            name: name.to_string(),
            balance,
            as_of: TODAY.to_string(),
        })
        .unwrap();
    }
    assert_typed_reads_match(&repo, "cards and pots");

    post_recurring(
        &repo,
        "wk",
        "weekly",
        -205.0,
        "bank",
        WEEKLY_FRIDAY,
        "2026-06-05",
    );
    post_recurring(
        &repo,
        "mo",
        "monthly",
        -1500.5,
        "cc:c1",
        MONTHLY_5,
        "2026-06-05",
    );
    post_recurring(
        &repo,
        "mp",
        "prediction",
        -99.99,
        "savings:p1",
        MONTHLY_PREDICTION,
        "2026-06-01",
    );
    ok(
        &repo,
        Route::PostRecurring,
        &[],
        r#"{"id":"inst","description":"ארנונה","amount":-638.59,"channel":"bank","cadence":{"kind":"monthly","day":2,"monthEndPolicy":"clamp"},"startDate":"2026-06-02","endDate":"2027-05-02","fullPrice":-7663.1}"#,
    );
    for (id, date) in [
        ("wk", "2026-06-12"),
        ("wk", "2026-06-19"),
        ("mo", "2026-07-05"),
    ] {
        ok(&repo, Route::PostSkip, &[id, date], "{}");
    }

    let mut override_row = ledger_entry("o1", "weekly", -250.0, "bank", "2026-06-26", "pending");
    override_row.recurring_id = Some("wk".to_string());
    override_row.occurrence_key = Some("wk@2026-06-26".to_string());
    for row in [
        ledger_entry("l1", awkward, -2345.67, "bank", "2026-06-02", "pending"),
        ledger_entry("l2", "integral", 100.0, "bank", "2026-06-03", "cleared"),
        ledger_entry("l3", "sum", 0.1 + 0.2, "cc:c1", "2026-02-30", "pending"),
        ledger_entry("l4", "big", 1e21, "savings:p1", "2026-06-04", "cleared"),
        ledger_entry("l5", "tiny", -1e-7, "bank", "2026-06-04", "pending"),
        ledger_entry("l6", "zero", -0.0, "bank", "2026-06-04", "pending"),
        override_row,
    ] {
        repo.upsert_ledger(&row).unwrap();
    }
    assert_typed_reads_match(&repo, "recurring and ledger");

    // A stored settings row always carries `spendingBudget` (an object or null); the defaults
    // do not, and an empty `workbookUrl` is not echoed.
    let mut settings = Settings::defaults();
    settings.threshold = 1234.5;
    settings.timezone = "UTC".to_string();
    settings.horizon_months = 24;
    for (stage, budget, url) in [
        ("stored settings", BudgetSlot::Null, None),
        (
            "a spending budget and a workbook url",
            BudgetSlot::Set(SpendingBudget {
                monthly_allowance: 1000.25,
                remaining: 0.1 + 0.2,
                as_of: TODAY.to_string(),
            }),
            Some("https://example.test/workbook"),
        ),
        ("an empty workbook url", BudgetSlot::Null, Some("")),
    ] {
        settings.spending_budget = budget;
        settings.workbook_url = url.map(str::to_string);
        repo.upsert_settings(&settings).unwrap();
        assert_typed_reads_match(&repo, stage);
    }
}

// ---- settings quirks ----

#[test]
fn an_empty_settings_patch_materialises_the_defaults() {
    let repo = repo();
    let reply = ok(&repo, Route::PatchSettings, &[], "{}");
    assert_eq!(
        wire(&reply["entity"]),
        r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X","spendingBudget":null}"#
    );
}

#[test]
fn workbook_url_is_trimmed_kept_or_cleared() {
    let repo = repo();
    let reply = ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"workbookUrl":"  https://example.invalid/x "}"#,
    );
    assert_eq!(reply["entity"]["workbookUrl"], "https://example.invalid/x");

    // Not naming the field leaves it alone.
    let reply = ok(&repo, Route::PatchSettings, &[], r#"{"threshold":3}"#);
    assert_eq!(reply["entity"]["workbookUrl"], "https://example.invalid/x");

    // An empty or blank value clears it, and `null` is a schema error.
    for text in [r#"{"workbookUrl":""}"#, r#"{"workbookUrl":"   "}"#] {
        ok(
            &repo,
            Route::PatchSettings,
            &[],
            r#"{"workbookUrl":"https://example.invalid/x"}"#,
        );
        let reply = ok(&repo, Route::PatchSettings, &[], text);
        assert!(reply["entity"].get("workbookUrl").is_none(), "{text}");
        assert_eq!(repo.get_settings().unwrap().workbook_url, None, "{text}");
    }
    let (status, _) = fail(&repo, Route::PatchSettings, &[], r#"{"workbookUrl":null}"#);
    assert_eq!(status, 400);
}

#[test]
fn symbols_are_trimmed_and_must_not_be_blank() {
    let repo = repo();
    let reply = ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"esopStockSymbol":" aapl ","esopFxSymbol":" EURUSD=X "}"#,
    );
    assert_eq!(reply["entity"]["esopStockSymbol"], "aapl");
    assert_eq!(reply["entity"]["esopFxSymbol"], "EURUSD=X");
    let (status, _) = fail(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"esopStockSymbol":"  "}"#,
    );
    assert_eq!(status, 400);
}

#[test]
fn an_unknown_time_zone_fails_after_it_was_stored() {
    let repo = repo();
    let message =
        r#"{"error":"INTERNAL_ERROR","message":"Invalid time zone specified: Not/AZone"}"#;

    let (status, body) = fail(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"timezone":"Not/AZone"}"#,
    );
    assert_eq!((status, wire(&body).as_str()), (500, message));
    assert_eq!(repo.get_settings().unwrap().timezone, "Not/AZone");

    // A budget is checked against today before anything is written.
    let (status, _) = fail(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"spendingBudget":{"monthlyAllowance":10,"remaining":5,"asOf":"2000-01-01"}}"#,
    );
    assert_eq!(status, 500);
    assert!(!matches!(
        repo.get_settings().unwrap().spending_budget,
        BudgetSlot::Set(_)
    ));

    // Everything that does not need today still writes, and still answers 500 afterwards.
    for text in [
        r#"{"workbookUrl":"  "}"#,
        r#"{"workbookUrl":" https://example.invalid/x "}"#,
        r#"{"esopStockSymbol":" aapl ","esopFxSymbol":" EURUSD=X "}"#,
        r#"{"spendingBudget":null}"#,
    ] {
        let (status, body) = fail(&repo, Route::PatchSettings, &[], text);
        assert_eq!((status, wire(&body).as_str()), (500, message), "{text}");
    }
    assert_eq!(
        wire(&ok(&repo, Route::GetSettings, &[], "{}")),
        r#"{"threshold":2000,"timezone":"Not/AZone","horizonMonths":6,"currency":"ILS","esopStockSymbol":"aapl","esopFxSymbol":"EURUSD=X","spendingBudget":null,"workbookUrl":"https://example.invalid/x"}"#
    );

    // Every route that needs today fails the same way until the zone is fixed.
    let (status, body) = fail(&repo, Route::GetForecast, &[], "{}");
    assert_eq!((status, wire(&body).as_str()), (500, message));
    let (status, _) = fail(
        &repo,
        Route::PatchAccount,
        &[],
        r#"{"bankBalance":1,"asOf":"2000-01-01"}"#,
    );
    assert_eq!(status, 500);

    let reply = ok(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"timezone":"UTC","threshold":1.5,"horizonMonths":3}"#,
    );
    assert_eq!(
        wire(&reply["entity"]),
        r#"{"threshold":1.5,"timezone":"UTC","horizonMonths":3,"currency":"ILS","esopStockSymbol":"aapl","esopFxSymbol":"EURUSD=X","spendingBudget":null,"workbookUrl":"https://example.invalid/x"}"#
    );
}

#[test]
fn a_stored_future_budget_is_checked_on_every_settings_patch() {
    let repo = repo();
    let mut settings = repo.get_settings().unwrap();
    settings.spending_budget = BudgetSlot::Set(SpendingBudget {
        monthly_allowance: 10.0,
        remaining: 5.0,
        as_of: "2026-05-02".to_string(),
    });
    repo.upsert_settings(&settings).unwrap();

    let (status, body) = fail(&repo, Route::PatchSettings, &[], r#"{"threshold":1}"#);
    assert_eq!(status, 400);
    assert_eq!(
        wire(&body),
        r#"{"error":"BAD_REQUEST","message":"spending budget asOf must not be in the future (got 2026-05-02, today=2026-05-01)"}"#
    );
    assert_eq!(repo.get_settings().unwrap().threshold, 2000.0);
}

// ---- impossible calendar dates ----

#[test]
fn impossible_calendar_dates_pass_through_verbatim() {
    let repo = repo();

    let account = ok(
        &repo,
        Route::PatchAccount,
        &[],
        r#"{"bankBalance":5,"asOf":"2026-02-30"}"#,
    );
    assert_eq!(
        wire(&account["entity"]),
        r#"{"bankBalance":5,"asOf":"2026-02-30"}"#
    );
    assert_eq!(
        wire(&ok(&repo, Route::GetAccount, &[], "{}")),
        r#"{"bankBalance":5,"asOf":"2026-02-30"}"#
    );

    let card = ok(
        &repo,
        Route::PostCard,
        &[],
        r#"{"id":"c1","name":"c","currentDebit":1,"asOf":"2026-02-30","billingDayOfMonth":5}"#,
    );
    assert_eq!(
        wire(&card["entity"]),
        r#"{"id":"c1","name":"c","currentDebit":1,"asOf":"2026-02-30","billingDayOfMonth":5,"excelOwned":false}"#
    );

    let pot = ok(
        &repo,
        Route::PostPot,
        &[],
        r#"{"id":"p1","name":"p","balance":1,"asOf":"2026-02-30"}"#,
    );
    assert_eq!(
        wire(&pot["entity"]),
        r#"{"id":"p1","name":"p","balance":1,"asOf":"2026-02-30"}"#
    );

    let entry = ok(
        &repo,
        Route::PostLedger,
        &[],
        r#"{"id":"e1","description":"d","amount":-1,"channel":"bank","date":"2026-02-30","status":"pending"}"#,
    );
    assert_eq!(
        wire(&entry["entity"]),
        r#"{"id":"e1","description":"d","amount":-1,"channel":"bank","date":"2026-02-30","status":"pending"}"#
    );

    let template = post_recurring(&repo, "r1", "r", -1.0, "bank", MONTHLY_5, "2026-02-30");
    assert_eq!(template["entity"]["startDate"], "2026-02-30");
    let template = ok(
        &repo,
        Route::PatchRecurring,
        &["r1"],
        r#"{"description":"r","amount":-1,"channel":"bank","cadence":{"kind":"monthly","day":5,"monthEndPolicy":"clamp"},"startDate":"2026-02-30","endDate":"2026-02-30"}"#,
    );
    assert_eq!(template["entity"]["endDate"], "2026-02-30");

    // Later reads and the forecast see the stored text and still compute.
    assert_eq!(
        ok(&repo, Route::GetCards, &[], "{}")[0]["asOf"],
        "2026-02-30"
    );
    assert_eq!(
        ok(&repo, Route::GetPots, &[], "{}")[0]["asOf"],
        "2026-02-30"
    );
    assert_eq!(
        ok(&repo, Route::GetLedger, &[], "{}")[0]["date"],
        "2026-02-30"
    );
    let recurring = ok(&repo, Route::GetRecurring, &[], "{}");
    assert_eq!(recurring[0]["startDate"], "2026-02-30");
    assert_eq!(recurring[0]["endDate"], "2026-02-30");
    let forecast = ok(&repo, Route::GetForecast, &[], "{}");
    assert!(forecast["days"].is_array());
    assert_eq!(forecast["startDate"], TODAY);
}

#[test]
fn skips_on_impossible_dates_follow_the_generator() {
    let repo = repo();
    post_recurring(&repo, "r1", "r", -1.0, "bank", MONTHLY_5, "2026-01-01");
    let not_scheduled = r#"{"error":"VALIDATION","message":"date is not a scheduled occurrence for this template"}"#;
    for route in [Route::PostSkip, Route::DeleteSkip] {
        let (status, body) = fail(&repo, route, &["r1", "2026-02-30"], "{}");
        assert_eq!(
            (status, wire(&body).as_str()),
            (400, not_scheduled),
            "{route:?}"
        );
    }
    assert!(repo.list_recurring().unwrap()[0].skips.is_empty());

    // A weekly template whose raw start date is the impossible one matches that very text:
    // 2026-02-30 is 2026-03-02 for JavaScript, a Monday.
    post_recurring(
        &repo,
        "w",
        "w",
        -1.0,
        "bank",
        r#"{"kind":"weekly","dayOfWeek":1}"#,
        "2026-02-30",
    );
    let reply = ok(&repo, Route::PostSkip, &["w", "2026-02-30"], "{}");
    assert_eq!(reply["entity"]["skips"], json!(["2026-02-30"]));
}

#[test]
fn clearing_a_virtual_occurrence_does_not_check_the_date() {
    let repo = repo();
    post_recurring(&repo, "r1", "d", -1.0, "bank", MONTHLY_5, "2026-01-01");
    let reply = ok(&repo, Route::ClearLedger, &["virtual:r1:2026-02-30"], "{}");
    let id = reply["entity"]["id"].as_str().unwrap();
    assert_eq!(
        wire(&reply["entity"]),
        format!(
            r#"{{"id":"{id}","description":"d","amount":-1,"channel":"bank","date":"2026-02-30","status":"cleared","recurringId":"r1","occurrenceKey":"r1@2026-02-30"}}"#
        )
    );
}

#[test]
fn only_the_budget_snapshot_needs_a_real_calendar_date() {
    let repo = repo();
    let (status, body) = fail(
        &repo,
        Route::PatchSettings,
        &[],
        r#"{"spendingBudget":{"monthlyAllowance":1,"remaining":1,"asOf":"2026-02-30"}}"#,
    );
    assert_eq!(status, 400);
    assert_eq!(
        wire(&body),
        r#"{"error":"VALIDATION","issues":[{"code":"custom","message":"must be a real calendar date","path":["spendingBudget","asOf"]}]}"#
    );
    assert_rejected(
        "set:budget-bad",
        Route::PatchSettings,
        &[],
        r#"{"spendingBudget":{"monthlyAllowance":10.005,"remaining":-1,"asOf":"2026-02-30"}}"#,
        r#"{"error":"VALIDATION","issues":[{"code":"custom","message":"must be a nonnegative amount in whole cents","path":["spendingBudget","monthlyAllowance"]},{"code":"custom","message":"must be a nonnegative amount in whole cents","path":["spendingBudget","remaining"]},{"code":"custom","message":"must be a real calendar date","path":["spendingBudget","asOf"]}]}"#,
    );
}

// ---- the route table ----

fn matched(method: &str, path: &str) -> (Route, Vec<String>) {
    match route_in_router(ROUTES, method, path) {
        RouterOutcome::Matched { handler, params } => (handler, params),
        RouterOutcome::LayerError(error) => panic!("{method} {path}: {error}"),
        RouterOutcome::NoMatch => panic!("{method} {path}: no match"),
    }
}

#[test]
fn every_route_is_registered_exactly_once() {
    let all = [
        Route::GetAccount,
        Route::PatchAccount,
        Route::GetCards,
        Route::PostCard,
        Route::PatchCard,
        Route::DeleteCard,
        Route::GetPots,
        Route::PostPot,
        Route::PatchPot,
        Route::DeletePot,
        Route::GetLedger,
        Route::PostLedger,
        Route::PatchLedger,
        Route::ClearLedger,
        Route::DeleteLedger,
        Route::GetRecurring,
        Route::PostRecurring,
        Route::PatchRecurring,
        Route::DeleteRecurring,
        Route::PostSkip,
        Route::DeleteSkip,
        Route::GetSettings,
        Route::PatchSettings,
        Route::GetForecast,
    ];
    assert_eq!(ROUTES.len(), all.len());
    for route in all {
        let count = ROUTES.iter().filter(|def| def.handler == route).count();
        assert_eq!(count, 1, "{route:?}");
    }
}

#[test]
fn the_router_resolves_methods_paths_and_params() {
    assert_eq!(
        matched("POST", "/ledger/abc/clear"),
        (Route::ClearLedger, vec!["abc".to_string()])
    );
    assert_eq!(
        matched("DELETE", "/recurring/r1/skips/2026-01-01"),
        (
            Route::DeleteSkip,
            vec!["r1".to_string(), "2026-01-01".to_string()]
        )
    );
    assert_eq!(
        matched("POST", "/recurring/r1/skips/2026-01-01").0,
        Route::PostSkip
    );
    // Case-insensitive literals, one optional trailing slash, HEAD served by GET routes.
    assert_eq!(matched("PATCH", "/Account/").0, Route::PatchAccount);
    assert_eq!(matched("HEAD", "/account").0, Route::GetAccount);
    // Params are percent-decoded after matching.
    assert_eq!(
        matched("DELETE", "/cards/%2F"),
        (Route::DeleteCard, vec!["/".to_string()])
    );
    assert_eq!(
        matched("PATCH", "/ledger/virtual%3Ar1%3A2026-06-15"),
        (
            Route::PatchLedger,
            vec!["virtual:r1:2026-06-15".to_string()]
        )
    );
}

#[test]
fn the_router_rejects_what_express_rejects() {
    for (method, path) in [
        ("GET", "/cards/x"),
        ("PUT", "/account"),
        ("GET", "/account//"),
        ("POST", "/ledger/a/b/clear"),
        ("GET", "/nothing"),
    ] {
        assert!(
            matches!(
                route_in_router(ROUTES, method, path),
                RouterOutcome::NoMatch
            ),
            "{method} {path}"
        );
    }
    // A param that is not valid percent-encoding is a 400 raised by the router layer.
    match route_in_router(ROUTES, "GET", "/cards/%") {
        RouterOutcome::LayerError(error) => assert_eq!(error.status_and_body().0, 400),
        _ => panic!("expected a layer error"),
    }
}

// ---- the typed GET /api/forecast body ----

/// A state that touches every part of the result: cards of both billing styles, pots, every
/// cadence kind, skips, a materialised override, persisted entries and a spending budget, with
/// amounts whose floats are not round.
fn seed_mixed_state(repo: &StateRepo) {
    set_account(repo, 12345.67);
    let visa = id_of(&ok(
        repo,
        Route::PostCard,
        &[],
        &format!(
            r#"{{"name":"Visa","currentDebit":1234.56,"asOf":"{TODAY}","billingDayOfMonth":2}}"#
        ),
    ));
    let amex = id_of(&ok(
        repo,
        Route::PostCard,
        &[],
        &format!(r#"{{"name":"Amex","currentDebit":0.1,"asOf":"{TODAY}","billingDayOfMonth":31}}"#),
    ));
    let rainy = post_pot(repo, "Rainy", 1000.5);
    post_pot(repo, "Car", 333.33);

    post_recurring(repo, "salary", "salary", 15000.5, "bank", MONTHLY_5, TODAY);
    post_recurring(
        repo,
        "therapy",
        "therapy",
        -205.25,
        "bank",
        WEEKLY_FRIDAY,
        TODAY,
    );
    post_recurring(
        repo,
        "super",
        "super",
        -3100.0,
        "bank",
        MONTHLY_PREDICTION,
        "2026-06-01",
    );
    repo.add_skip("super", "2026-06-10").unwrap();
    post_recurring(
        repo,
        "netflix",
        "netflix",
        -49.9,
        &format!("cc:{visa}"),
        MONTHLY_15,
        TODAY,
    );
    post_recurring(
        repo,
        "gym",
        "gym",
        -99.99,
        &format!("cc:{amex}"),
        r#"{"kind":"monthly","day":31,"monthEndPolicy":"clamp"}"#,
        TODAY,
    );
    post_recurring(
        repo,
        "save",
        "save",
        -1500.0,
        &format!("savings:{rainy}"),
        r#"{"kind":"monthly","day":10,"monthEndPolicy":"clamp"}"#,
        TODAY,
    );
    ok(
        repo,
        Route::PostRecurring,
        &[],
        r#"{"id":"inst","description":"ארנונה","amount":-638.59,"channel":"bank","cadence":{"kind":"monthly","day":2,"monthEndPolicy":"clamp"},"startDate":"2026-06-02","endDate":"2027-05-02","fullPrice":-7663.1}"#,
    );

    for entry in [
        ledger_entry("lunch", "lunch", -50.0, "bank", "2026-06-10", "pending"),
        ledger_entry(
            "fuel",
            "fuel",
            -312.34,
            &format!("cc:{visa}"),
            "2026-05-20",
            "pending",
        ),
        ledger_entry("old", "old", -7.77, "bank", "2026-05-01", "cleared"),
    ] {
        repo.upsert_ledger(&entry).unwrap();
    }
    ok(
        repo,
        Route::ClearLedger,
        &["virtual:salary:2026-06-05"],
        "{}",
    );
    ok(
        repo,
        Route::PatchSettings,
        &[],
        &format!(
            r#"{{"horizonMonths":12,"spendingBudget":{{"monthlyAllowance":3000.5,"remaining":1234.56,"asOf":"{TODAY}"}}}}"#
        ),
    );
}

fn assert_same_bytes(typed: &[u8], through_value: &[u8]) {
    let at = typed
        .iter()
        .zip(through_value)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| typed.len().min(through_value.len()));
    let around = |bytes: &[u8]| {
        String::from_utf8_lossy(&bytes[at.saturating_sub(40)..bytes.len().min(at + 40)])
            .into_owned()
    };
    assert!(
        typed == through_value,
        "the bodies differ at byte {at} (lengths {} and {}): {:?} vs {:?}",
        typed.len(),
        through_value.len(),
        around(typed),
        around(through_value)
    );
}

#[test]
fn the_typed_forecast_body_is_byte_for_byte_the_value_body() {
    let empty = repo();
    let mixed = repo();
    seed_mixed_state(&mixed);

    for (name, repo, minimum) in [("empty", &empty, 1_000), ("mixed", &mixed, 50_000)] {
        let through_value = jsfmt::to_vec(&compute_forecast(repo).unwrap()).unwrap();
        let typed = serialize_forecast(&compute_forecast_result(repo).unwrap()).unwrap();
        assert!(typed.len() > minimum, "{name}: {} bytes", typed.len());
        assert_same_bytes(&typed, &through_value);

        // The second call starts from a buffer sized by the first; the text does not change.
        let again = serialize_forecast(&compute_forecast_result(repo).unwrap()).unwrap();
        assert_same_bytes(&again, &through_value);
    }

    let body = jsfmt::to_vec(&compute_forecast(&mixed).unwrap()).unwrap();
    let forecast: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(forecast["spendingBudget"]["monthlyAllowance"], 3000.5);
    assert_eq!(forecast["cards"].as_array().unwrap().len(), 2);
    assert_eq!(forecast["pots"].as_array().unwrap().len(), 2);
}

#[test]
fn the_typed_bridge_fails_with_the_text_of_the_value_bridge() {
    let repo = repo();
    set_account(&repo, 100.0);
    repo.upsert_ledger(&ledger_entry(
        "ghost",
        "ghost",
        -1.0,
        "cc:missing",
        "2026-05-02",
        "pending",
    ))
    .unwrap();
    let original = expenses_core::forecast_json(forecast_input(&repo).unwrap())
        .expect_err("an unknown card cannot be forecast")
        .0;
    let typed = compute_forecast_result(&repo).expect_err("an unknown card cannot be forecast");
    assert_eq!(
        typed.status_and_body(),
        ApiError::Internal(original).status_and_body()
    );
    assert_eq!(typed.status_and_body().0, 500);
}
