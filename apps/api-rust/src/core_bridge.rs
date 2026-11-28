//! The only module that touches typed `expenses_core` APIs. Every date crosses this
//! boundary as a raw string, so the routes keep Node's "store verbatim" semantics.

use chrono::{DateTime, Utc};
use serde_json::Value;

fn core_message(err: expenses_core::CoreError) -> String {
    err.0
}

/// `computeForecast`: the full forecast response for one state snapshot.
pub fn forecast(input: Value) -> Result<Value, String> {
    expenses_core::forecast_json(input).map_err(core_message)
}

/// `todayInZone`: the calendar date in `timezone`, as `YYYY-MM-DD`.
pub fn today_in_zone(timezone: &str, now: DateTime<Utc>) -> Result<String, String> {
    expenses_core::dates::today_in_zone(timezone, now)
        .map(|date| date.to_string())
        .map_err(core_message)
}

/// `monthlyPredictionDate`: the synthetic occurrence date of a monthly prediction.
pub fn monthly_prediction_date(date: &str) -> Result<String, String> {
    expenses_core::monthly_prediction_date_str(date).map_err(core_message)
}

/// `generateVirtualOccurrences([template without skips], date, date).some(e => e.date === date)`.
/// An `Err` is returned only where the TypeScript engine throws.
pub fn occurrence_matches(template: &Value, date: &str) -> Result<bool, String> {
    let mut base = template.clone();
    if let Some(object) = base.as_object_mut() {
        object.remove("skips");
    }
    let occurrences =
        expenses_core::generate_virtual_occurrences_json(Value::Array(vec![base]), date, date)
            .map_err(core_message)?;
    Ok(occurrences.as_array().is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.get("date").and_then(Value::as_str) == Some(date))
    }))
}

/// `generateVirtualOccurrences(templates, start, end)` as a JSON array of ledger entries.
/// An `Err` is returned only where the TypeScript engine throws.
pub fn generate_virtual_occurrences(
    templates: Value,
    start: &str,
    end: &str,
) -> Result<Value, String> {
    expenses_core::generate_virtual_occurrences_json(templates, start, end).map_err(core_message)
}

/// `parseDescription(text)`: the `[source] label` convention of the workbook, as `(source, label)`.
pub fn parse_description(text: &str) -> (String, String) {
    let (source, label) = expenses_core::workbook::parse_description(text);
    (source.to_string(), label.to_string())
}

/// `occurrenceKeyOf(recurringId, date)`.
pub fn occurrence_key_of(recurring_id: &str, date: &str) -> String {
    format!("{recurring_id}@{date}")
}

/// `calculateEsop(grants, assumptions)`.
pub fn calculate_esop(grants: Value, assumptions: Value) -> Result<Value, String> {
    expenses_core::calculate_esop_json(grants, assumptions).map_err(core_message)
}

/// `parseEsopWorkbook(usedRange)`.
pub fn parse_esop_workbook(used_range: Value) -> Result<Value, String> {
    expenses_core::parse_esop_workbook_json(used_range).map_err(core_message)
}

/// `parseUsedRange(dump, { fetchedAt })`.
pub fn parse_used_range(dump: Value, fetched_at: Option<&str>) -> Result<Value, String> {
    expenses_core::parse_used_range_json(dump, fetched_at).map_err(core_message)
}

/// V8 `Date.parse(text)`: epoch milliseconds, or `None` for NaN.
pub fn js_date_parse(text: &str) -> Option<f64> {
    expenses_core::js_date::js_date_parse(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn monthly(day: u32) -> Value {
        json!({
            "id": "r1", "description": "d", "amount": -1, "channel": "bank",
            "cadence": {"kind": "monthly", "day": day, "monthEndPolicy": "clamp"},
            "startDate": "2000-01-01", "skips": ["2000-02-29"]
        })
    }

    #[test]
    fn occurrence_matching_ignores_stored_skips() {
        assert!(occurrence_matches(&monthly(31), "2000-02-29").unwrap());
        assert!(!occurrence_matches(&monthly(31), "2000-02-04").unwrap());
    }

    #[test]
    fn occurrence_matching_follows_the_engine_for_calendar_invalid_dates() {
        let weekly = json!({
            "id": "w1", "description": "d", "amount": -1, "channel": "bank",
            "cadence": {"kind": "weekly", "dayOfWeek": 1},
            "startDate": "2026-02-30"
        });
        assert!(occurrence_matches(&weekly, "2026-02-30").unwrap());
        assert!(!occurrence_matches(&monthly(30), "2026-02-30").unwrap());
        let predicted = json!({
            "id": "p1", "description": "d", "amount": -1, "channel": "bank",
            "cadence": {"kind": "monthly_prediction"}, "startDate": "0000-00-00"
        });
        assert!(occurrence_matches(&predicted, "2026-02-10").is_err());
    }

    #[test]
    fn occurrence_key_joins_with_at_sign() {
        assert_eq!(occurrence_key_of("r1", "2026-02-30"), "r1@2026-02-30");
    }

    #[test]
    fn invalid_time_zone_is_reported_with_the_node_message() {
        let now = DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(today_in_zone("UTC", now).unwrap(), "2026-11-27");
        assert_eq!(
            today_in_zone("Not/AZone", now).unwrap_err(),
            "Invalid time zone specified: Not/AZone"
        );
    }

    #[test]
    fn monthly_prediction_date_is_the_tenth() {
        assert_eq!(monthly_prediction_date("2026-03-05").unwrap(), "2026-03-10");
    }
}
