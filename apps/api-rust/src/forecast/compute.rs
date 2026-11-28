//! `computeForecast.ts`: read the whole state and run the forecast engine over it.

use crate::core_bridge;
use crate::db::StateRepo;
use crate::error::{ApiError, ApiResult};
use serde::Serialize;
use serde_json::{json, Value};

/// Serializes a model value for a response body.
pub fn to_json<T: Serialize + ?Sized>(value: &T) -> ApiResult<Value> {
    serde_json::to_value(value).map_err(|err| ApiError::Internal(err.to_string()))
}

/// `todayInZone(timezone)` at the repository clock; an unknown zone is a 500 like in Node.
pub fn today_in_zone(repo: &StateRepo, timezone: &str) -> ApiResult<String> {
    core_bridge::today_in_zone(timezone, (repo.clock())()).map_err(ApiError::Internal)
}

/// The `ForecastResult` of the stored state, as the response `forecast` member.
pub fn compute_forecast(repo: &StateRepo) -> ApiResult<Value> {
    let settings = repo.get_settings()?;
    let account = repo.get_account()?;
    let cards = repo.list_cards()?;
    let pots = repo.list_pots()?;
    let templates = repo.list_recurring()?;
    let persisted = repo.list_ledger()?;
    let today = today_in_zone(repo, &settings.timezone)?;
    core_bridge::forecast(json!({
        "templates": to_json(&templates)?,
        "persisted": to_json(&persisted)?,
        "account": to_json(&account)?,
        "cards": to_json(&cards)?,
        "pots": to_json(&pots)?,
        "settings": to_json(&settings)?,
        "today": today,
    }))
    .map_err(ApiError::Internal)
}
