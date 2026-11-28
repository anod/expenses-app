//! Demo ESOP data (`esop/demoEsop.ts`): three fixed grants valued by the shared calculator.

use super::{with_overrides, EsopOverrides};
use crate::core_bridge;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

fn grants() -> Value {
    json!([
        {
            "id": "demo:esop:2021",
            "grantDate": "2021-09-01",
            "grantPriceUsd": 210,
            "amount": 16,
            "unlocks": [
                {"date": "2026-08-31", "amount": 4},
                {"date": "2026-11-30", "amount": 4},
                {"date": "2027-02-28", "amount": 4}
            ]
        },
        {
            "id": "demo:esop:2022",
            "grantDate": "2022-09-01",
            "grantPriceUsd": 245,
            "amount": 18,
            "unlocks": [
                {"date": "2026-08-31", "amount": 6},
                {"date": "2026-11-30", "amount": 6},
                {"date": "2027-02-28", "amount": 6}
            ]
        },
        {
            "id": "demo:esop:2024",
            "grantDate": "2024-09-01",
            "grantPriceUsd": 375,
            "amount": 24,
            "unlocks": [
                {"date": "2026-11-30", "amount": 8},
                {"date": "2027-02-28", "amount": 8}
            ]
        }
    ])
}

fn default_assumptions() -> Map<String, Value> {
    let mut base = Map::new();
    base.insert("usdNisRate".into(), json!(3.7));
    base.insert("currentPriceUsd".into(), json!(430));
    base.insert("lockDownDays".into(), json!(730));
    base.insert("incomeTaxRate".into(), json!(0.55));
    base
}

/// `calculateDemoEsop(overrides)`; `now` supplies the default `asOf` (the UTC date).
pub fn calculate_demo_esop(overrides: &EsopOverrides, now: DateTime<Utc>) -> Result<Value, String> {
    let assumptions = with_overrides(default_assumptions(), overrides, now)?;
    core_bridge::calculate_esop(grants(), assumptions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsfmt;
    use chrono::TimeZone;

    const GOLDEN_DEFAULT: &str = r#"{"assumptions":{"usdNisRate":3.7,"currentPriceUsd":430,"lockDownDays":730,"incomeTaxRate":0.55,"asOf":"2026-11-27"},"grants":[{"id":"demo:esop:2021","grantDate":"2021-09-01","grantPriceUsd":210,"amount":16,"unlocks":[{"date":"2026-08-31","amount":4},{"date":"2026-11-30","amount":4},{"date":"2027-02-28","amount":4}]},{"id":"demo:esop:2022","grantDate":"2022-09-01","grantPriceUsd":245,"amount":18,"unlocks":[{"date":"2026-08-31","amount":6},{"date":"2026-11-30","amount":6},{"date":"2027-02-28","amount":6}]},{"id":"demo:esop:2024","grantDate":"2024-09-01","grantPriceUsd":375,"amount":24,"unlocks":[{"date":"2026-11-30","amount":8},{"date":"2027-02-28","amount":8}]}],"computed":[{"id":"demo:esop:2021","grantDate":"2021-09-01","grantPriceUsd":210,"amount":16,"unlocks":[{"date":"2026-08-31","amount":4},{"date":"2026-11-30","amount":4},{"date":"2027-02-28","amount":4}],"ageDays":1913,"heldAmount":20,"grossNis":31820,"incomeTaxNis":8547,"stockTaxNis":4070,"netNis":19203,"effectiveTaxRate":0.3965116279069767,"stockTaxRate":0.25},{"id":"demo:esop:2022","grantDate":"2022-09-01","grantPriceUsd":245,"amount":18,"unlocks":[{"date":"2026-08-31","amount":6},{"date":"2026-11-30","amount":6},{"date":"2027-02-28","amount":6}],"ageDays":1548,"heldAmount":24,"grossNis":38184.00000000001,"incomeTaxNis":11965.800000000001,"stockTaxNis":4107,"netNis":22111.200000000004,"effectiveTaxRate":0.42093023255813955,"stockTaxRate":0.25},{"id":"demo:esop:2024","grantDate":"2024-09-01","grantPriceUsd":375,"amount":24,"unlocks":[{"date":"2026-11-30","amount":8},{"date":"2027-02-28","amount":8}],"ageDays":817,"heldAmount":24,"grossNis":38184.00000000001,"incomeTaxNis":18315,"stockTaxNis":1221,"netNis":18648.000000000007,"effectiveTaxRate":0.5116279069767441,"stockTaxRate":0.25}],"totals":{"grossNis":108188,"incomeTaxNis":38827.8,"stockTaxNis":9398,"netNis":59962.20000000001,"effectiveTaxRate":0.4457592339261285},"pastLockdownTotals":{"grossNis":108188,"incomeTaxNis":38827.8,"stockTaxNis":9398,"netNis":59962.20000000001,"effectiveTaxRate":0.4457592339261285},"unblockForecasts":[{"date":"2026-11-30","label":"After Nov 30, 2026","unlockedAmount":18,"totalAmount":86,"sumNis":136826,"netNis":75546.6,"sumDeltaNis":28638,"netDeltaNis":15584.399999999994},{"date":"2027-02-28","label":"After Feb 28, 2027","unlockedAmount":36,"totalAmount":104,"sumNis":165464,"netNis":91131,"sumDeltaNis":57276,"netDeltaNis":31168.79999999999}],"pastUnlocks":[{"date":"2026-08-31","label":"Aug 31, 2026","amount":10}],"warnings":[]}"#;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 27, 13, 45, 9).unwrap()
    }

    fn overrides() -> EsopOverrides {
        EsopOverrides {
            usd_nis_rate: None,
            current_price_usd: None,
            lock_down_days: None,
            income_tax_rate: None,
            as_of: None,
        }
    }

    #[test]
    fn defaults_match_the_node_response_byte_for_byte() {
        let value = calculate_demo_esop(&overrides(), now()).unwrap();
        assert_eq!(jsfmt::to_string(&value), GOLDEN_DEFAULT);
    }

    #[test]
    fn overrides_replace_in_place_and_as_of_is_always_last() {
        let value = calculate_demo_esop(
            &EsopOverrides {
                usd_nis_rate: Some(3.5),
                current_price_usd: Some(400.0),
                lock_down_days: Some(100.0),
                income_tax_rate: Some(0.3),
                as_of: Some("2030-01-01".into()),
            },
            now(),
        )
        .unwrap();
        assert_eq!(
            jsfmt::to_string(&value["assumptions"]),
            r#"{"usdNisRate":3.5,"currentPriceUsd":400,"lockDownDays":100,"incomeTaxRate":0.3,"asOf":"2030-01-01"}"#
        );
    }

    #[test]
    fn an_unreal_as_of_calendar_date_rolls_over_like_javascript() {
        let value = calculate_demo_esop(
            &EsopOverrides {
                as_of: Some("2030-02-30".into()),
                ..overrides()
            },
            now(),
        )
        .unwrap();
        assert_eq!(value["assumptions"]["asOf"], "2030-02-30");
    }

    #[test]
    fn an_impossible_month_is_an_engine_error_with_the_node_message() {
        let error = calculate_demo_esop(
            &EsopOverrides {
                as_of: Some("2030-13-01".into()),
                ..overrides()
            },
            now(),
        )
        .unwrap_err();
        assert_eq!(error, "Invalid ESOP asOf date: 2030-13-01");
    }

    #[test]
    fn non_finite_overrides_are_refused_instead_of_computed() {
        let error = calculate_demo_esop(
            &EsopOverrides {
                usd_nis_rate: Some(f64::INFINITY),
                ..overrides()
            },
            now(),
        )
        .unwrap_err();
        assert!(error.contains("non-finite"));
    }
}
