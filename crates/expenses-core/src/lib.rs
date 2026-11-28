//! Calculation and workbook contracts shared by the Rust API and parity fixtures.
//! The engine accepts its clock (`today`) as input; it never reads the database.
//! Run `cargo run -p expenses-core --example core_fixture -- forecast` with one
//! JSON input on stdin to compare an entire result with `@expenses/shared`.
pub mod budget;
pub mod dates;
pub mod esop;
pub mod js_date;
pub mod model;
pub mod payments;
mod pipeline;
pub mod workbook;

use serde_json::Value;
use std::fmt;

pub use model::*;
pub use pipeline::{forecast, generate_virtual_occurrences, merge_with_overrides, project};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreError(pub String);

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CoreError {}
impl From<serde_json::Error> for CoreError {
    fn from(err: serde_json::Error) -> Self {
        Self(err.to_string())
    }
}

pub fn forecast_json(input: Value) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(forecast(&serde_json::from_value(
        input,
    )?)?)?)
}

/// `generateVirtualOccurrences` over a JSON array of recurring templates. Dates are
/// raw strings; this fails only where the TS throws, with the same message.
pub fn generate_virtual_occurrences_json(
    templates: Value,
    start: &str,
    end: &str,
) -> Result<Value, CoreError> {
    let templates: Vec<RecurringTemplate> = serde_json::from_value(templates)?;
    Ok(serde_json::to_value(generate_virtual_occurrences(
        &templates,
        &IsoDate::from_raw(start),
        &IsoDate::from_raw(end),
    )?)?)
}

/// `monthlyPredictionDate` on raw text, e.g. `0000-00-00` gives `0-00-10`.
pub fn monthly_prediction_date_str(date: &str) -> Result<String, CoreError> {
    Ok(dates::monthly_prediction_date(date)?.into_string())
}

pub fn parse_used_range_json(dump: Value, fetched_at: Option<&str>) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(workbook::parse_workbook_dump(
        &serde_json::from_value(dump)?,
        fetched_at,
    ))?)
}

/// `calculateEsop`, echoing the inputs like the TS spreads do: `assumptions` is
/// `{...assumptions, lockDownDays}`, each `computed` row is `{...grant, ageDays, ...}`
/// and `grants` is the input array, so unknown input keys survive in JS key order.
pub fn calculate_esop_json(grants: Value, assumptions: Value) -> Result<Value, CoreError> {
    let result = esop::calculate_esop(
        &serde_json::from_value::<Vec<esop::EsopGrant>>(grants.clone())?,
        serde_json::from_value(assumptions.clone())?,
    )?;
    let mut out = serde_json::to_value(result)?;
    if let Value::Object(mut echo) = assumptions {
        echo.insert(
            "lockDownDays".into(),
            out["assumptions"]["lockDownDays"].take(),
        );
        out["assumptions"] = Value::Object(echo);
    }
    if let (Value::Array(inputs), Some(Value::Array(rows))) = (&grants, out.get_mut("computed")) {
        for (input, row) in inputs.iter().zip(rows.iter_mut()) {
            let (Value::Object(input), Value::Object(fields)) = (input, &mut *row) else {
                continue;
            };
            let mut merged = input.clone();
            for key in [
                "ageDays",
                "heldAmount",
                "grossNis",
                "incomeTaxNis",
                "stockTaxNis",
                "netNis",
                "effectiveTaxRate",
                "stockTaxRate",
            ] {
                let value = fields.get_mut(key).map_or(Value::Null, Value::take);
                merged.insert(key.into(), value);
            }
            *row = Value::Object(merged);
        }
    }
    out["grants"] = grants;
    js_object_order(&mut out);
    Ok(out)
}

pub fn parse_esop_workbook_json(used_range: Value) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(esop::parse_esop_used_range(
        &serde_json::from_value(used_range)?,
    ))?)
}

/// A canonical array index (`0` to `4294967294`); JS objects list these keys first.
pub(crate) fn array_index(key: &str) -> Option<u32> {
    let canonical = key == "0"
        || (!key.is_empty()
            && key.len() <= 10
            && !key.starts_with('0')
            && key.bytes().all(|b| b.is_ascii_digit()));
    if !canonical {
        return None;
    }
    key.parse::<u32>().ok().filter(|&n| n != u32::MAX)
}

/// Sort key for JS own-property order: array indexes ascending, then other keys
/// in insertion order (with a stable sort).
pub(crate) fn js_key_rank(key: &str) -> (bool, u32) {
    array_index(key).map_or((true, 0), |n| (false, n))
}

/// Reorders every object like `JSON.parse` followed by `JSON.stringify` would.
fn js_object_order(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(js_object_order),
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
            for (_, item) in &mut entries {
                js_object_order(item);
            }
            entries.sort_by_key(|(key, _)| js_key_rank(key));
            *map = entries.into_iter().collect();
        }
        _ => {}
    }
}

// Unlike f64::round(), ECMAScript rounds negative half-ties towards +infinity.
// Adding 0.5 before flooring would incorrectly round the float just below 0.5.
fn js_round(x: f64) -> f64 {
    let floor = x.floor();
    if x - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

fn round_cents(value: f64) -> f64 {
    js_round(value * 100.0) / 100.0
}
