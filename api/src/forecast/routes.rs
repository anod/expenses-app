//! The mutation and read routes of `forecast/routes.ts`, one function per Express handler.
//!
//! Handlers are synchronous and run against a `StateRepo` (the caller holds the repository lock
//! and keeps the call off the async executor). A route that answers with a status and body of its
//! own (404, 409, a 400 with a custom body) fails with `ApiError::Body`, which renders exactly
//! like `res.status(..).json(..)`. Every other failure goes through the Node `errorHandler`
//! mapping in `ApiError::status_and_body`.
//!
//! Dates are never normalised: a shape-valid date such as `2026-02-30` is stored and echoed as is,
//! like Node does.

use super::compute::{compute_forecast, to_json, today_in_zone};
use crate::core_bridge;
use crate::db::StateRepo;
use crate::error::{ApiError, ApiResult};
use crate::http::express::RouteDef;
use crate::ids::uuid_v4;
use crate::jsfmt;
use crate::jsval::JsVal;
use crate::model::{
    Account, BudgetSlot, Cadence, CreditCard, LedgerEntry, RecurringTemplate, SavingsPot,
    SpendingBudget,
};
use crate::schemas::{self, CadenceInput, RecurringInput};
use crate::zod::{self, js_trim, Maybe, Res, ZFail, Zctx};
use serde::Serialize;
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    GetAccount,
    PatchAccount,
    GetCards,
    PostCard,
    PatchCard,
    DeleteCard,
    GetPots,
    PostPot,
    PatchPot,
    DeletePot,
    GetLedger,
    PostLedger,
    PatchLedger,
    ClearLedger,
    DeleteLedger,
    GetRecurring,
    PostRecurring,
    PatchRecurring,
    DeleteRecurring,
    PostSkip,
    DeleteSkip,
    GetSettings,
    PatchSettings,
    GetForecast,
}

macro_rules! route {
    ($method:literal, $pattern:literal, $handler:ident) => {
        RouteDef {
            method: $method,
            pattern: $pattern,
            handler: Route::$handler,
        }
    };
}

/// In the registration order of `buildForecastRoutes` (Express matches the first layer).
pub const ROUTES: &[RouteDef<Route>] = &[
    route!("get", "/account", GetAccount),
    route!("patch", "/account", PatchAccount),
    route!("get", "/cards", GetCards),
    route!("post", "/cards", PostCard),
    route!("patch", "/cards/:id", PatchCard),
    route!("delete", "/cards/:id", DeleteCard),
    route!("get", "/pots", GetPots),
    route!("post", "/pots", PostPot),
    route!("patch", "/pots/:id", PatchPot),
    route!("delete", "/pots/:id", DeletePot),
    route!("get", "/ledger", GetLedger),
    route!("post", "/ledger", PostLedger),
    route!("patch", "/ledger/:id", PatchLedger),
    route!("post", "/ledger/:id/clear", ClearLedger),
    route!("delete", "/ledger/:id", DeleteLedger),
    route!("get", "/recurring", GetRecurring),
    route!("post", "/recurring", PostRecurring),
    route!("patch", "/recurring/:id", PatchRecurring),
    route!("delete", "/recurring/:id", DeleteRecurring),
    route!("post", "/recurring/:id/skips/:date", PostSkip),
    route!("delete", "/recurring/:id/skips/:date", DeleteSkip),
    route!("get", "/settings", GetSettings),
    route!("patch", "/settings", PatchSettings),
    route!("get", "/forecast", GetForecast),
];

const SKIP_CONFLICT_MESSAGE: &str = "A cleared ledger override exists for this occurrence. \
     Un-clear it before marking the occurrence as skipped.";

/// The `GET` routes that only read one entity or list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    Account,
    Cards,
    Pots,
    Ledger,
    Recurring,
    Settings,
}

impl Route {
    /// The read [`Read::json`] serves for this route; every other route goes through [`handle`].
    pub fn plain_read(self) -> Option<Read> {
        match self {
            Route::GetAccount => Some(Read::Account),
            Route::GetCards => Some(Read::Cards),
            Route::GetPots => Some(Read::Pots),
            Route::GetLedger => Some(Read::Ledger),
            Route::GetRecurring => Some(Read::Recurring),
            Route::GetSettings => Some(Read::Settings),
            _ => None,
        }
    }
}

impl Read {
    /// The response body [`handle`] produces for the matching route, byte for byte
    /// (`jsfmt::to_vec` of its `Value`), but serialized straight from the stored rows: the
    /// `Value` tree of a long ledger costs more to build and drop than the rows cost to write.
    pub fn json(self, repo: &StateRepo) -> ApiResult<Vec<u8>> {
        match self {
            Read::Account => text(&repo.get_account()?, 64),
            Read::Cards => list(&repo.list_cards()?, 192),
            Read::Pots => list(&repo.list_pots()?, 128),
            Read::Ledger => list(&repo.list_ledger()?, 160),
            Read::Recurring => list(&repo.list_recurring()?, 320),
            Read::Settings => text(&repo.get_settings()?, 256),
        }
    }
}

/// A JSON array of `items`, with room for about `row_size` bytes of text per item.
fn list<T: Serialize>(items: &[T], row_size: usize) -> ApiResult<Vec<u8>> {
    text(items, 2 + items.len() * row_size)
}

fn text<T: Serialize + ?Sized>(value: &T, capacity: usize) -> ApiResult<Vec<u8>> {
    jsfmt::to_vec_with_capacity(value, capacity).map_err(|err| ApiError::Internal(err.to_string()))
}

/// Runs one matched route. `params` are the decoded path parameters in pattern order and `body`
/// is the parsed request body (`{}` when the request had none). The plain reads are served by
/// [`Read::json`] in production; their arms here are the definition it is tested against.
pub fn handle(route: Route, params: &[String], body: &JsVal, repo: &StateRepo) -> ApiResult<Value> {
    match route {
        Route::GetAccount => to_json(&repo.get_account()?),
        Route::PatchAccount => patch_account(repo, body),
        Route::GetCards => to_json(&repo.list_cards()?),
        Route::PostCard => post_card(repo, body),
        Route::PatchCard => patch_card(repo, &params[0], body),
        Route::DeleteCard => {
            repo.delete_card(&params[0])?;
            forecast_only(repo)
        }
        Route::GetPots => to_json(&repo.list_pots()?),
        Route::PostPot => post_pot(repo, body),
        Route::PatchPot => patch_pot(repo, &params[0], body),
        Route::DeletePot => {
            repo.delete_pot(&params[0])?;
            forecast_only(repo)
        }
        Route::GetLedger => to_json(&repo.list_ledger()?),
        Route::PostLedger => write_ledger(repo, None, body),
        Route::PatchLedger => write_ledger(repo, Some(&params[0]), body),
        Route::ClearLedger => clear_ledger(repo, &params[0]),
        Route::DeleteLedger => {
            repo.delete_ledger(&params[0])?;
            forecast_only(repo)
        }
        Route::GetRecurring => to_json(&repo.list_recurring()?),
        Route::PostRecurring => write_recurring(repo, None, body),
        Route::PatchRecurring => write_recurring(repo, Some(&params[0]), body),
        Route::DeleteRecurring => {
            repo.delete_recurring(&params[0])?;
            forecast_only(repo)
        }
        Route::PostSkip => post_skip(repo, params),
        Route::DeleteSkip => delete_skip(repo, params),
        Route::GetSettings => to_json(&repo.get_settings()?),
        Route::PatchSettings => patch_settings(repo, body),
        Route::GetForecast => compute_forecast(repo),
    }
}

// ---- shared pieces ----

/// `schema.parse(value)` with a `ZodError` answered as 400 `VALIDATION` and anything else thrown
/// by the parser as a 500.
fn parse_input<T>(
    value: &JsVal,
    schema: impl FnOnce(&mut Zctx, Option<&JsVal>) -> Res<T>,
) -> ApiResult<T> {
    zod::parse(value, schema).map_err(|failure| match failure {
        ZFail::Issues(issues) => ApiError::validation(issues),
        ZFail::Thrown(message) => ApiError::Internal(message),
    })
}

fn today(repo: &StateRepo) -> ApiResult<String> {
    let settings = repo.get_settings()?;
    today_in_zone(repo, &settings.timezone)
}

/// `{ entity, forecast }`
fn with_forecast(repo: &StateRepo, entity: Value) -> ApiResult<Value> {
    let forecast = compute_forecast(repo)?;
    Ok(json!({ "entity": entity, "forecast": forecast }))
}

/// `{ forecast }`
fn forecast_only(repo: &StateRepo) -> ApiResult<Value> {
    Ok(json!({ "forecast": compute_forecast(repo)? }))
}

fn optional_json<T: Serialize>(value: Option<T>) -> ApiResult<Value> {
    match value {
        Some(value) => to_json(&value),
        None => Ok(Value::Null),
    }
}

/// `validateNoFutureAsOf`: a plain string comparison, exactly like the TypeScript original.
fn validate_no_future_as_of(as_of: &str, today: &str, what: &str) -> ApiResult<()> {
    if as_of > today {
        return Err(ApiError::bad_request(format!(
            "{what} asOf must not be in the future (got {as_of}, today={today})"
        )));
    }
    Ok(())
}

/// `validateChannel`: only `savings:` channels are checked, against the stored pots.
fn validate_channel(repo: &StateRepo, channel: &str) -> ApiResult<()> {
    let Some(pot_id) = channel.strip_prefix("savings:") else {
        return Ok(());
    };
    if repo.list_pots()?.iter().any(|pot| pot.id == pot_id) {
        return Ok(());
    }
    Err(ApiError::bad_request(format!(
        "unknown savings pot {pot_id}"
    )))
}

fn find_card(repo: &StateRepo, id: &str) -> ApiResult<Option<CreditCard>> {
    Ok(repo.list_cards()?.into_iter().find(|card| card.id == id))
}

fn find_pot(repo: &StateRepo, id: &str) -> ApiResult<Option<SavingsPot>> {
    Ok(repo.list_pots()?.into_iter().find(|pot| pot.id == id))
}

fn find_recurring(repo: &StateRepo, id: &str) -> ApiResult<Option<RecurringTemplate>> {
    Ok(repo
        .list_recurring()?
        .into_iter()
        .find(|template| template.id == id))
}

// ---- account ----

fn patch_account(repo: &StateRepo, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(body, schemas::account_input)?;
    validate_no_future_as_of(&input.as_of, &today(repo)?, "account")?;
    repo.upsert_account(&Account {
        bank_balance: input.bank_balance,
        as_of: input.as_of,
    })?;
    with_forecast(repo, to_json(&repo.get_account()?)?)
}

// ---- cards ----

fn post_card(repo: &StateRepo, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(body, schemas::card_input)?;
    validate_no_future_as_of(&input.as_of, &today(repo)?, "card")?;
    let id_given = input.id.is_some();
    // User-created cards are never Excel owned.
    let card = CreditCard {
        id: input.id.unwrap_or_else(uuid_v4),
        name: input.name,
        current_debit: input.current_debit,
        as_of: input.as_of,
        billing_day_of_month: input.billing_day_of_month,
        excel_owned: false,
        mode: input.mode,
    };
    repo.upsert_card(&card)?;
    // The echo has the key order of `{ ...rest, id, excelOwned, mode }`: a given id stays first.
    let mut entity = Map::new();
    if id_given {
        entity.insert("id".to_string(), json!(card.id));
    }
    entity.insert("name".to_string(), json!(card.name));
    entity.insert("currentDebit".to_string(), json!(card.current_debit));
    entity.insert("asOf".to_string(), json!(card.as_of));
    entity.insert(
        "billingDayOfMonth".to_string(),
        json!(card.billing_day_of_month),
    );
    entity.insert("id".to_string(), json!(card.id));
    entity.insert("excelOwned".to_string(), json!(false));
    if let Some(mode) = &card.mode {
        entity.insert("mode".to_string(), json!(mode));
    }
    with_forecast(repo, Value::Object(entity))
}

fn patch_card(repo: &StateRepo, id: &str, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(&schemas::with_id(body, id), schemas::card_input)?;
    validate_no_future_as_of(&input.as_of, &today(repo)?, "card")?;
    let existing = find_card(repo, id)?;
    repo.upsert_card(&CreditCard {
        id: id.to_string(),
        name: input.name,
        current_debit: input.current_debit,
        as_of: input.as_of,
        billing_day_of_month: input.billing_day_of_month,
        excel_owned: existing.is_some_and(|card| card.excel_owned),
        mode: input.mode,
    })?;
    with_forecast(repo, optional_json(find_card(repo, id)?)?)
}

// ---- savings pots ----

fn post_pot(repo: &StateRepo, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(body, schemas::pot_input)?;
    validate_no_future_as_of(&input.as_of, &today(repo)?, "savings pot")?;
    let id_given = input.id.is_some();
    let pot = SavingsPot {
        id: input.id.unwrap_or_else(uuid_v4),
        name: input.name,
        balance: input.balance,
        as_of: input.as_of,
    };
    repo.upsert_pot(&pot)?;
    // `{ ...input, id }`: a given id stays first, a generated one is appended.
    let mut entity = Map::new();
    if id_given {
        entity.insert("id".to_string(), json!(pot.id));
    }
    entity.insert("name".to_string(), json!(pot.name));
    entity.insert("balance".to_string(), json!(pot.balance));
    entity.insert("asOf".to_string(), json!(pot.as_of));
    entity.insert("id".to_string(), json!(pot.id));
    with_forecast(repo, Value::Object(entity))
}

fn patch_pot(repo: &StateRepo, id: &str, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(&schemas::with_id(body, id), schemas::pot_input)?;
    validate_no_future_as_of(&input.as_of, &today(repo)?, "savings pot")?;
    repo.upsert_pot(&SavingsPot {
        id: id.to_string(),
        name: input.name,
        balance: input.balance,
        as_of: input.as_of,
    })?;
    with_forecast(repo, optional_json(find_pot(repo, id)?)?)
}

// ---- ledger ----

/// `POST /ledger` (`url_id` is `None`) and `PATCH /ledger/:id`.
fn write_ledger(repo: &StateRepo, url_id: Option<&String>, body: &JsVal) -> ApiResult<Value> {
    let input = match url_id {
        Some(id) => parse_input(&schemas::with_id(body, id), schemas::ledger_input)?,
        None => parse_input(body, schemas::ledger_input)?,
    };
    validate_channel(repo, &input.channel)?;
    let entry = LedgerEntry {
        id: match url_id {
            Some(id) => id.clone(),
            None => input.id.unwrap_or_else(uuid_v4),
        },
        description: input.description,
        amount: input.amount,
        channel: input.channel,
        date: input.date,
        status: input.status,
        recurring_id: input.recurring_id,
        occurrence_key: input.occurrence_key,
    };
    repo.upsert_ledger(&entry)?;
    with_forecast(repo, to_json(&entry)?)
}

/// `^virtual:(.+):(\d{4}-\d{2}-\d{2})$` — `.` excludes the line terminators and `$` only matches
/// at the very end of the id.
fn parse_virtual_id(id: &str) -> Option<(&str, &str)> {
    let rest = id.strip_prefix("virtual:")?;
    let bytes = rest.as_bytes();
    if bytes.len() < 12 || bytes[bytes.len() - 11] != b':' {
        return None;
    }
    let date = &rest[rest.len() - 10..];
    if !schemas::iso_date_ok(date) {
        return None;
    }
    let recurring_id = &rest[..rest.len() - 11];
    if recurring_id.is_empty() || recurring_id.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((recurring_id, date))
}

fn clear_ledger(repo: &StateRepo, id: &str) -> ApiResult<Value> {
    // A persisted entry: flip its status.
    if let Some(mut found) = repo.list_ledger()?.into_iter().find(|entry| entry.id == id) {
        found.status = "cleared".to_string();
        repo.upsert_ledger(&found)?;
        return with_forecast(repo, to_json(&found)?);
    }
    // A virtual occurrence: materialise a cleared override (no check that the date is scheduled).
    if let Some((recurring_id, date)) = parse_virtual_id(id) {
        let Some(template) = find_recurring(repo, recurring_id)? else {
            return Err(ApiError::coded(
                404,
                "NOT_FOUND",
                "recurring template missing",
            ));
        };
        let entry = LedgerEntry {
            id: uuid_v4(),
            description: template.description,
            amount: template.amount,
            channel: template.channel,
            date: date.to_string(),
            status: "cleared".to_string(),
            recurring_id: Some(recurring_id.to_string()),
            occurrence_key: Some(core_bridge::occurrence_key_of(recurring_id, date)),
        };
        repo.upsert_ledger(&entry)?;
        return with_forecast(repo, to_json(&entry)?);
    }
    Err(ApiError::not_found())
}

// ---- recurring templates ----

fn cadence_from_input(input: &RecurringInput) -> Cadence {
    match &input.cadence {
        Some(CadenceInput::Weekly { day_of_week }) => Cadence::Weekly {
            day_of_week: *day_of_week,
        },
        Some(CadenceInput::MonthlyPrediction) => Cadence::MonthlyPrediction,
        Some(CadenceInput::Monthly {
            day,
            month_end_policy,
        }) => Cadence::Monthly {
            day: *day,
            month_end_policy: month_end_policy.clone(),
        },
        None => Cadence::Monthly {
            day: input.day.unwrap_or(0),
            month_end_policy: input.month_end_policy.clone(),
        },
    }
}

/// `POST /recurring` (`url_id` is `None`) and `PATCH /recurring/:id`.
fn write_recurring(repo: &StateRepo, url_id: Option<&String>, body: &JsVal) -> ApiResult<Value> {
    let input = match url_id {
        Some(id) => parse_input(&schemas::with_id(body, id), schemas::recurring_input)?,
        None => parse_input(body, schemas::recurring_input)?,
    };
    validate_channel(repo, &input.channel)?;
    let template = RecurringTemplate {
        id: match url_id {
            Some(id) => id.clone(),
            None => input.id.clone().unwrap_or_else(uuid_v4),
        },
        description: input.description.clone(),
        amount: input.amount,
        channel: input.channel.clone(),
        cadence: cadence_from_input(&input),
        start_date: input.start_date.clone(),
        end_date: input.end_date.clone(),
        full_price: input.full_price,
        skips: Vec::new(),
    };
    repo.upsert_recurring(&template)?;
    let stored = find_recurring(repo, &template.id)?;
    let entity = match (url_id, stored) {
        (_, Some(stored)) => to_json(&stored)?,
        // `POST` echoes its own template when the read-back finds nothing; `PATCH` answers null.
        (None, None) => to_json(&template)?,
        (Some(_), None) => Value::Null,
    };
    with_forecast(repo, entity)
}

// ---- recurring skips ----

/// `validateOccurrenceDate`: a skip must name an occurrence the template really produces.
fn occurrence_error(template: &RecurringTemplate, date: &str) -> ApiResult<Option<String>> {
    let matches =
        core_bridge::occurrence_matches(&to_json(template)?, date).map_err(ApiError::Internal)?;
    if matches {
        return Ok(None);
    }
    if matches!(template.cadence, Cadence::MonthlyPrediction) {
        let predicted = core_bridge::monthly_prediction_date(date).map_err(ApiError::Internal)?;
        return Ok(Some(format!(
            "date must match the synthetic monthly prediction occurrence ({predicted})"
        )));
    }
    Ok(Some(
        "date is not a scheduled occurrence for this template".to_string(),
    ))
}

/// The checks both skip routes share, in order; returns the `(id, date)` to operate on.
fn skip_target(repo: &StateRepo, params: &[String]) -> ApiResult<(String, String)> {
    let (id, date) = (params[0].clone(), params[1].clone());
    if !schemas::iso_date_ok(&date) {
        return Err(ApiError::coded(
            400,
            "VALIDATION",
            "date must be YYYY-MM-DD",
        ));
    }
    let Some(template) = find_recurring(repo, &id)? else {
        return Err(ApiError::not_found());
    };
    if let Some(message) = occurrence_error(&template, &date)? {
        return Err(ApiError::coded(400, "VALIDATION", &message));
    }
    Ok((id, date))
}

fn post_skip(repo: &StateRepo, params: &[String]) -> ApiResult<Value> {
    let (id, date) = skip_target(repo, params)?;
    // A pending override is dropped (the user wants the occurrence gone); a cleared one stands
    // for a real bank movement, so the skip is refused.
    if let Some((override_id, status)) = repo.find_recurring_override(&id, &date)? {
        if status == "cleared" {
            return Err(ApiError::body(
                409,
                json!({
                    "error": "SKIP_CONFLICT_CLEARED",
                    "message": SKIP_CONFLICT_MESSAGE,
                    "overrideId": override_id,
                }),
            ));
        }
        repo.delete_ledger(&override_id)?;
    }
    repo.add_skip(&id, &date)?;
    with_forecast(repo, optional_json(find_recurring(repo, &id)?)?)
}

fn delete_skip(repo: &StateRepo, params: &[String]) -> ApiResult<Value> {
    let (id, date) = skip_target(repo, params)?;
    repo.remove_skip(&id, &date)?;
    with_forecast(repo, optional_json(find_recurring(repo, &id)?)?)
}

// ---- settings ----

fn patch_settings(repo: &StateRepo, body: &JsVal) -> ApiResult<Value> {
    let input = parse_input(body, schemas::settings_input)?;
    let mut next = repo.get_settings()?;
    if let Some(threshold) = input.threshold {
        next.threshold = threshold;
    }
    if let Some(timezone) = input.timezone {
        next.timezone = timezone;
    }
    if let Some(horizon_months) = input.horizon_months {
        next.horizon_months = horizon_months;
    }
    if let Some(currency) = input.currency {
        next.currency = currency;
    }
    // Only a request that names `workbookUrl` touches it; an empty value clears it.
    if body.has_own("workbookUrl") {
        next.workbook_url = match input.workbook_url.as_deref().map(js_trim) {
            Some(url) if !url.is_empty() => Some(url.to_string()),
            _ => None,
        };
    }
    if let Some(symbol) = input.esop_stock_symbol {
        next.esop_stock_symbol = js_trim(&symbol).to_string();
    }
    if let Some(symbol) = input.esop_fx_symbol {
        next.esop_fx_symbol = js_trim(&symbol).to_string();
    }
    match input.spending_budget {
        Maybe::Undefined => {}
        Maybe::Null => next.spending_budget = BudgetSlot::Null,
        Maybe::Value(budget) => {
            next.spending_budget = BudgetSlot::Set(SpendingBudget {
                monthly_allowance: budget.monthly_allowance,
                remaining: budget.remaining,
                as_of: budget.as_of,
            });
        }
    }
    // Any stored or new budget is checked against today in the (possibly new) time zone.
    if let Some(budget) = next.spending_budget.get() {
        let today = today_in_zone(repo, &next.timezone)?;
        validate_no_future_as_of(&budget.as_of, &today, "spending budget")?;
    }
    repo.upsert_settings(&next)?;
    with_forecast(repo, to_json(&repo.get_settings()?)?)
}
