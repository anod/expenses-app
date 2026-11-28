//! ESOP endpoints: demo calculation, Graph workbook reader/writer and Yahoo market quotes.

pub mod demo;
pub mod market;
pub mod reader;
#[cfg(test)]
mod route_tests;
pub mod routes;

use crate::clock::today_utc;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

/// `EsopOverrides` in `graphEsopReader.ts` is exactly the parsed `GET /esop` query.
pub use crate::schemas::EsopQuery as EsopOverrides;

/// A JSON number for an override. JavaScript would print `null` for a non-finite value and carry on
/// computing with it; the shared calculator cannot represent one, so the request fails instead.
pub fn finite_number(value: f64) -> Result<Value, String> {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(|| "non-finite ESOP inputs are not supported by the Rust API".to_string())
}

/// `{...base, ...definedOverrides(overrides), asOf: overrides.asOf ?? todayIsoUtc()}`. Replacing an
/// existing key keeps its position and new keys are appended, like object spread.
pub fn with_overrides(
    mut base: Map<String, Value>,
    overrides: &EsopOverrides,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    for (key, value) in [
        ("usdNisRate", overrides.usd_nis_rate),
        ("currentPriceUsd", overrides.current_price_usd),
        ("lockDownDays", overrides.lock_down_days),
        ("incomeTaxRate", overrides.income_tax_rate),
    ] {
        if let Some(value) = value {
            base.insert(key.to_string(), finite_number(value)?);
        }
    }
    let as_of = overrides.as_of.clone().unwrap_or_else(|| today_utc(now));
    base.insert("asOf".to_string(), Value::String(as_of));
    Ok(Value::Object(base))
}
