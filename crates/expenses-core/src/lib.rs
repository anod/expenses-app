//! Calculation and workbook contracts shared by the Rust API and parity fixtures.
//! The engine accepts its clock (`today`) as input; it never reads the database.
//! Run `cargo run -p expenses-core --example core_fixture -- forecast` with one
//! JSON input on stdin to compare an entire result with `@expenses/shared`.
pub mod budget;
pub mod dates;
pub mod esop;
pub mod model;
pub mod payments;
mod pipeline;
pub mod workbook;

use serde_json::Value;
use std::fmt;

pub use model::*;
pub use pipeline::{forecast, generate_virtual_occurrences, merge_with_overrides, project};

#[derive(Debug)]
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

pub fn parse_used_range_json(dump: Value, fetched_at: Option<&str>) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(workbook::parse_workbook_dump(
        &serde_json::from_value(dump)?,
        fetched_at,
    ))?)
}

pub fn calculate_esop_json(grants: Value, assumptions: Value) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(esop::calculate_esop(
        &serde_json::from_value::<Vec<_>>(grants)?,
        serde_json::from_value(assumptions)?,
    )?)?)
}

pub fn parse_esop_workbook_json(used_range: Value) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(esop::parse_esop_used_range(
        &serde_json::from_value(used_range)?,
    ))?)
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
