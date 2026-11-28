//! The only module that touches typed `expenses_core` APIs. Every date crosses this
//! boundary as a raw string, so the routes keep Node's "store verbatim" semantics.

use chrono::{DateTime, Utc};
use serde_json::Value;

pub use expenses_core::ForecastResult;

fn core_message(err: expenses_core::CoreError) -> String {
    err.0
}

/// `computeForecast`: the forecast of one state snapshot given as the engine's JSON input. The
/// failures are the ones `expenses_core::forecast_json` reports, with the same texts.
pub fn forecast(input: Value) -> Result<ForecastResult, String> {
    let input: expenses_core::ForecastInput =
        serde_json::from_value(input).map_err(|err| err.to_string())?;
    expenses_core::forecast(&input).map_err(core_message)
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

pub(crate) const DESTRUCTURE_NULL: &str =
    "Cannot destructure property 'workbook' of 'dump' as it is null.";
pub(crate) const USED_RANGE_UNDEFINED: &str =
    "Cannot read properties of undefined (reading 'values')";
pub(crate) const USED_RANGE_NULL: &str = "Cannot read properties of null (reading 'values')";
pub(crate) const WORKBOOK_UNDEFINED: &str = "Cannot read properties of undefined (reading 'name')";
pub(crate) const WORKBOOK_NULL: &str = "Cannot read properties of null (reading 'name')";

/// The TypeErrors `parseWorkbookDump` raises when a section it reads from is missing or `null`:
/// `usedRange` is read first (`usedRange.values`), `workbook` after it (`workbook.name`). The
/// texts are those of V8. A dump that is no object (a number, a string, an array) destructures
/// to two `undefined`s.
fn check_dump_shape(dump: &Value) -> Result<(), String> {
    let (workbook, used_range) = match dump {
        Value::Null => return Err(DESTRUCTURE_NULL.to_string()),
        Value::Object(map) => (map.get("workbook"), map.get("usedRange")),
        _ => (None, None),
    };
    match used_range {
        None => return Err(USED_RANGE_UNDEFINED.to_string()),
        Some(Value::Null) => return Err(USED_RANGE_NULL.to_string()),
        Some(_) => {}
    }
    match workbook {
        None => Err(WORKBOOK_UNDEFINED.to_string()),
        Some(Value::Null) => Err(WORKBOOK_NULL.to_string()),
        Some(_) => Ok(()),
    }
}

/// `parseUsedRange(dump, { fetchedAt })`.
///
/// The TypeScript parser copies six fields into the snapshot's `workbook` without looking at
/// them (`name`, `worksheet`, `lastModifiedDateTime`, and the used range's `address`, `rowCount`,
/// `columnCount`). A hand-made or damaged dump can hold anything there, or nothing: the value is
/// echoed as found and `JSON.stringify` leaves `undefined` out. Core's typed parser rejects such
/// a dump, so these fields are set aside (placeholders keep the parse going) and put back.
pub fn parse_used_range(mut dump: Value, fetched_at: Option<&str>) -> Result<Value, String> {
    check_dump_shape(&dump)?;
    let echoed = detach_echoed_meta(&mut dump);
    let mut snapshot =
        expenses_core::parse_used_range_json(dump, fetched_at).map_err(core_message)?;
    if let Some(meta) = snapshot.get_mut("workbook").and_then(Value::as_object_mut) {
        for (key, value) in echoed {
            match value {
                Some(value) => {
                    meta.insert(key.to_string(), value);
                }
                None => {
                    meta.shift_remove(key);
                }
            }
        }
    }
    Ok(snapshot)
}

#[derive(Clone, Copy)]
enum Echo {
    Text,
    Count,
    /// `workbook.lastModifiedDateTime ?? null`: a missing value becomes `null`.
    TextOrNull,
}

impl Echo {
    /// Whether core's typed parser takes the value as it is.
    fn accepted(self, value: Option<&Value>) -> bool {
        match (self, value) {
            (Echo::TextOrNull, None) => true,
            (_, None) => false,
            (Echo::Text, Some(value)) => value.is_string(),
            (Echo::Count, Some(value)) => value.as_u64().is_some(),
            (Echo::TextOrNull, Some(value)) => value.is_string() || value.is_null(),
        }
    }

    fn placeholder(self) -> Value {
        match self {
            Echo::Text => Value::String(String::new()),
            Echo::Count => Value::from(0),
            Echo::TextOrNull => Value::Null,
        }
    }

    /// What the snapshot shows when the dump has no such value: `None` is `undefined`.
    fn absent(self) -> Option<Value> {
        matches!(self, Echo::TextOrNull).then_some(Value::Null)
    }
}

/// `(section of the dump, key there, key in the snapshot's workbook, kind)`.
const ECHOES: [(&str, &str, &str, Echo); 6] = [
    ("workbook", "name", "name", Echo::Text),
    ("workbook", "worksheet", "worksheet", Echo::Text),
    (
        "workbook",
        "lastModifiedDateTime",
        "lastModifiedDateTime",
        Echo::TextOrNull,
    ),
    ("usedRange", "address", "range", Echo::Text),
    ("usedRange", "rowCount", "rowCount", Echo::Count),
    ("usedRange", "columnCount", "columnCount", Echo::Count),
];

/// Replaces every echoed field core cannot take by a placeholder; returns what the snapshot must
/// show instead, keyed by the snapshot's own field name.
fn detach_echoed_meta(dump: &mut Value) -> Vec<(&'static str, Option<Value>)> {
    let mut echoed = Vec::new();
    let Some(root) = dump.as_object_mut() else {
        return echoed;
    };
    for section in ["workbook", "usedRange"] {
        // `check_dump_shape` has seen to it that both sections exist and are no `null`.
        let Some(slot) = root.get_mut(section) else {
            continue;
        };
        let fields = ECHOES.iter().filter(|(owner, ..)| *owner == section);
        let Some(object) = slot.as_object_mut() else {
            // `"x".name`, `(5).address`, `[].values` and the like are all `undefined`: the
            // snapshot is the empty one (`usedRange.values` is no array) without those fields.
            let mut stand_in = serde_json::Map::new();
            for (_, key, meta, echo) in fields {
                stand_in.insert((*key).to_string(), echo.placeholder());
                echoed.push((*meta, echo.absent()));
            }
            if section == "usedRange" {
                stand_in.insert("values".to_string(), Value::Array(Vec::new()));
            }
            *slot = Value::Object(stand_in);
            continue;
        };
        for (_, key, meta, echo) in fields {
            let raw = object.get(*key).cloned();
            if echo.accepted(raw.as_ref()) {
                continue;
            }
            object.insert((*key).to_string(), echo.placeholder());
            echoed.push((*meta, raw.or_else(|| echo.absent())));
        }
    }
    echoed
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

    #[test]
    fn the_typed_forecast_fails_with_the_text_of_the_value_forecast() {
        let valid = json!({
            "templates": [], "persisted": [],
            "account": {"bankBalance": 10, "asOf": "2026-05-01"},
            "cards": [], "pots": [],
            "settings": {
                "threshold": 0, "timezone": "UTC", "horizonMonths": 3,
                "currency": "ILS", "spendingBudget": null
            },
            "today": "2026-05-01"
        });
        let with = |key: &str, value: Value| {
            let mut input = valid.clone();
            input[key] = value;
            input
        };
        assert!(forecast(valid.clone()).is_ok());
        for input in [
            with("templates", json!(5)),
            with("account", json!({"bankBalance": "x"})),
            with("cards", json!([{"id": 1}])),
            with("today", json!(null)),
            with("settings", json!({"horizonMonths": -1})),
            json!({"templates": []}),
            json!(null),
        ] {
            let typed = forecast(input.clone()).map(|_| ());
            let value = expenses_core::forecast_json(input.clone())
                .map(|_| ())
                .map_err(core_message);
            assert!(typed.is_err(), "{input}");
            assert_eq!(typed, value, "{input}");
        }
    }

    const STAMP: &str = "2026-05-01T12:00:00.000Z";

    fn meta_keys(snapshot: &Value) -> Vec<&str> {
        snapshot["workbook"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    fn range(values: Value) -> Value {
        json!({"address": "S!A1:D2", "rowCount": 2, "columnCount": 4, "values": values})
    }

    #[test]
    fn well_formed_meta_passes_through_in_order() {
        let dump = json!({
            "workbook": {"name": "b.xlsx", "worksheet": "S", "lastModifiedDateTime": "2026-01-01T00:00:00Z"},
            "usedRange": range(json!([["a", "b", "c", "Jan-26"], ["", 1, "x", 5]]))
        });
        let snapshot = parse_used_range(dump, Some(STAMP)).unwrap();
        assert_eq!(
            meta_keys(&snapshot),
            [
                "name",
                "worksheet",
                "range",
                "rowCount",
                "columnCount",
                "lastModifiedDateTime",
                "fetchedAt",
                "currency"
            ]
        );
        assert_eq!(snapshot["workbook"]["range"], "S!A1:D2");
        assert_eq!(snapshot["workbook"]["rowCount"], 2);
    }

    #[test]
    fn echoed_meta_is_kept_as_found_whatever_its_type() {
        let dump = json!({
            "workbook": {"name": null, "worksheet": 5, "lastModifiedDateTime": 12345},
            "usedRange": {
                "address": ["A1"], "rowCount": "4", "columnCount": 4.5,
                "values": [["a", "b", "c", "Jan-26"]]
            }
        });
        let snapshot = parse_used_range(dump, Some(STAMP)).unwrap();
        let meta = &snapshot["workbook"];
        assert_eq!(meta["name"], Value::Null);
        assert_eq!(meta["worksheet"], 5);
        assert_eq!(meta["range"], json!(["A1"]));
        assert_eq!(meta["rowCount"], "4");
        assert_eq!(meta["columnCount"], 4.5);
        assert_eq!(meta["lastModifiedDateTime"], 12345);
        assert_eq!(meta["fetchedAt"], STAMP);
        assert_eq!(meta_keys(&snapshot).len(), 8);
        assert_eq!(snapshot["months"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn missing_meta_is_left_out_like_undefined() {
        let dump = json!({"workbook": {}, "usedRange": {"values": []}});
        let snapshot = parse_used_range(dump, Some(STAMP)).unwrap();
        assert_eq!(
            meta_keys(&snapshot),
            ["lastModifiedDateTime", "fetchedAt", "currency"]
        );
        assert_eq!(snapshot["workbook"]["lastModifiedDateTime"], Value::Null);
        assert_eq!(snapshot["warnings"], json!(["usedRange.values is empty"]));
    }

    #[test]
    fn sections_that_are_no_objects_read_as_undefined() {
        for (workbook, used_range) in [
            (json!("x"), json!("y")),
            (json!(5), json!(7)),
            (json!(true), json!(false)),
            (json!([1]), json!([[1, 2]])),
        ] {
            let dump = json!({"workbook": workbook, "usedRange": used_range});
            let snapshot = parse_used_range(dump, Some(STAMP)).unwrap();
            assert_eq!(
                meta_keys(&snapshot),
                ["lastModifiedDateTime", "fetchedAt", "currency"]
            );
            assert_eq!(snapshot["warnings"], json!(["usedRange.values is empty"]));
        }
    }

    #[test]
    fn missing_or_null_sections_raise_the_type_errors_of_the_parser() {
        let ok_range = range(json!([]));
        for (dump, expected) in [
            (json!(null), DESTRUCTURE_NULL),
            (json!(42), USED_RANGE_UNDEFINED),
            (json!("text"), USED_RANGE_UNDEFINED),
            (json!([]), USED_RANGE_UNDEFINED),
            (json!({}), USED_RANGE_UNDEFINED),
            (json!({"workbook": {}}), USED_RANGE_UNDEFINED),
            (json!({"workbook": {}, "usedRange": null}), USED_RANGE_NULL),
            (
                json!({"workbook": null, "usedRange": null}),
                USED_RANGE_NULL,
            ),
            (json!({"usedRange": ok_range}), WORKBOOK_UNDEFINED),
            (
                json!({"workbook": null, "usedRange": ok_range}),
                WORKBOOK_NULL,
            ),
        ] {
            let err = parse_used_range(dump.clone(), Some(STAMP)).unwrap_err();
            assert_eq!(err, expected, "{dump}");
        }
    }
}
