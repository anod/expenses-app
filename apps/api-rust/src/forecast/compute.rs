//! `computeForecast.ts`: read the whole state and run the forecast engine over it.

use crate::core_bridge::{self, ForecastResult};
use crate::db::StateRepo;
use crate::error::{ApiError, ApiResult};
use crate::jsfmt;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Serializes a model value for a response body.
pub fn to_json<T: Serialize + ?Sized>(value: &T) -> ApiResult<Value> {
    serde_json::to_value(value).map_err(|err| ApiError::Internal(err.to_string()))
}

/// `todayInZone(timezone)` at the repository clock; an unknown zone is a 500 like in Node.
pub fn today_in_zone(repo: &StateRepo, timezone: &str) -> ApiResult<String> {
    core_bridge::today_in_zone(timezone, (repo.clock())()).map_err(ApiError::Internal)
}

/// The engine input of the stored state: the arguments of `computeForecast`, as JSON.
pub(super) fn forecast_input(repo: &StateRepo) -> ApiResult<Value> {
    let settings = repo.get_settings()?;
    let account = repo.get_account()?;
    let cards = repo.list_cards()?;
    let pots = repo.list_pots()?;
    let templates = repo.list_recurring()?;
    let persisted = repo.list_ledger()?;
    let today = today_in_zone(repo, &settings.timezone)?;
    Ok(json!({
        "templates": to_json(&templates)?,
        "persisted": to_json(&persisted)?,
        "account": to_json(&account)?,
        "cards": to_json(&cards)?,
        "pots": to_json(&pots)?,
        "settings": to_json(&settings)?,
        "today": today,
    }))
}

/// The `ForecastResult` of the stored state.
pub fn compute_forecast_result(repo: &StateRepo) -> ApiResult<ForecastResult> {
    core_bridge::forecast(forecast_input(repo)?).map_err(ApiError::Internal)
}

/// The `ForecastResult` of the stored state, as the response `forecast` member.
pub fn compute_forecast(repo: &StateRepo) -> ApiResult<Value> {
    to_json(&compute_forecast_result(repo)?)
}

/// The length of the last forecast body: the next one is about as long, so its buffer is sized
/// up front instead of doubling its way to a megabyte.
static BODY_SIZE_HINT: AtomicUsize = AtomicUsize::new(0);

/// The JSON text of `result`: byte for byte `jsfmt::to_vec(&to_json(result)?)`, without building
/// the intermediate `Value` tree (which doubles the cost of a large forecast).
pub fn serialize_forecast(result: &ForecastResult) -> ApiResult<Vec<u8>> {
    let hint = BODY_SIZE_HINT.load(Ordering::Relaxed);
    let body = jsfmt::to_vec_with_capacity(result, hint + hint / 8 + 4096)
        .map_err(|err| ApiError::Internal(err.to_string()))?;
    BODY_SIZE_HINT.store(body.len(), Ordering::Relaxed);
    Ok(body)
}
