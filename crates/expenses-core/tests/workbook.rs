use expenses_core::{
    calculate_esop_json, parse_esop_workbook_json, parse_used_range_json, workbook::*,
};
use serde_json::json;

#[test]
fn used_range_prefers_sum_formulas_preserves_labels_and_ignores_blank_rows() {
    let dump = json!({
        "workbook":{"name":"fixture","worksheet":"test"},
        "usedRange":{"address":"test!A1:E5","rowCount":5,"columnCount":5,
            "values":[["","","","10-Feb-24","10 Mar 24"],["","","total","",200],
                ["card","2","balance left ","(₪1,200.40)",true],["","","","",null],["","","sum",300,400]],
            "formulas":[[],[],["","","","=D1-D2"],[],["","","","=sum (D2:D3)","=SUM(E2:E3)"]],
            "numberFormat":[[],[],[],[],["","","","General","[$₪-he-IL] #,##0"]]}
    });
    let s = parse_used_range_json(dump, Some("fixed")).unwrap();
    assert_eq!(s["warnings"], json!([]));
    assert_eq!(s["workbook"]["currency"]["code"], "ILS");
    assert_eq!(s["workbook"]["currency"]["locale"], "he-IL");
    assert_eq!(s["balanceRow"]["rowIndex"], 4);
    assert_eq!(s["rows"].as_array().unwrap().len(), 2);
    let row = &s["rows"][1];
    assert_eq!(row["label"], "balance left ");
    assert_eq!(row["kind"], "derived");
    assert_eq!(row["amounts"]["2024-02-10"]["formula"], "=D1-D2");
    assert_eq!(row["amounts"]["2024-02-10"]["value"], -1200.4);
    assert!(row["amounts"]["2024-03-10"]["value"].is_null());
    assert_eq!(
        parse_description("[card]   item [store]"),
        ("card", "item [store]")
    );
    assert_eq!(parse_description("[card]item"), ("", "[card]item"));
}

#[test]
fn esop_parser_finds_labels_and_sorted_unlocks_and_reports_bad_initial_rows() {
    let sheet = json!({"address":"Options!A1:E9","rowCount":9,"columnCount":5,"values":[
        ["Grant Price","Grant Date","Amount","unlock 2025-04-01",45292],
        ["not a grant","",4],["1,234.50",45292,10,3,2],[],["Total","",100],
        ["$/NIS Rate","","",4,45292.5],["Price","","",20,"not-a-date"],
        ["Lock Down Period","","",-10],["Income Tax","","",0.5]
    ]});
    let s = parse_esop_workbook_json(sheet).unwrap();
    assert_eq!(
        s["warnings"],
        json!(["Skipped ESOP row 2: grant price, date, or amount is not numeric"])
    );
    assert_eq!(s["grants"][0]["grantPriceUsd"], 1234.5);
    assert_eq!(s["grants"][0]["id"], "excel:3");
    assert_eq!(
        s["grants"][0]["unlocks"],
        json!([{"date":"2024-01-01","amount":2.0},{"date":"2025-04-01","amount":3.0}])
    );
    assert_eq!(
        s["assumptions"]["usdNisRateUpdatedAt"],
        "2024-01-01T12:00:00.000Z"
    );
    assert_eq!(s["assumptions"]["lockDownDays"], 10.0);
    assert!(s["assumptions"]["currentPriceUsdUpdatedAt"].is_null());
}

#[test]
fn esop_revalues_each_milestone_with_tax_rate_at_vesting_and_nullable_metadata() {
    let grants = json!([
        {"id":"a","grantDate":"2024-01-01","grantPriceUsd":10,"amount":2,
            "unlocks":[{"date":"2024-01-02","amount":2},{"date":"2024-01-11","amount":3}]},
        {"id":"b","grantDate":"2024-01-05","grantPriceUsd":30,"amount":1}
    ]);
    let mut a = json!({"usdNisRate":2,"currentPriceUsd":20,"lockDownDays":-10,"incomeTaxRate":0.5,
        "asOf":"2024-01-03","usdNisRateUpdatedAt":null});
    let v = calculate_esop_json(grants.clone(), a.clone()).unwrap();
    assert_eq!(v["assumptions"]["lockDownDays"], 10.0);
    assert!(v["assumptions"].get("currentPriceUsdUpdatedAt").is_none());
    assert_eq!(
        v["assumptions"].get("usdNisRateUpdatedAt"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        v["warnings"],
        json!(["Grant b is dated after asOf (2024-01-05 > 2024-01-03)"])
    );
    assert_eq!(v["computed"][0]["heldAmount"], 4.0);
    assert_eq!(v["totals"]["netNis"], 90.0);
    assert_eq!(v["pastUnlocks"][0]["label"], "Jan 2, 2024");
    assert!(v["pastLockdownTotals"]["effectiveTaxRate"].is_null());
    let forecast = &v["unblockForecasts"][0];
    assert_eq!(forecast["totalAmount"], 8.0);
    assert_eq!(forecast["netNis"], 185.0);
    a["asOf"] = json!("2024-01-11");
    let vested = calculate_esop_json(grants, a).unwrap();
    assert_eq!(vested["totals"]["netNis"], forecast["netNis"]);
    assert_eq!(vested["unblockForecasts"], json!([]));
    assert_eq!(vested["pastLockdownTotals"]["netNis"], 175.0);
}

fn esop_updated_at(cell: &str) -> (serde_json::Value, serde_json::Value) {
    let sheet = json!({"address":"Options!A1:E6","rowCount":6,"columnCount":5,"values":[
        ["Grant Price","Grant Date","Amount"],["1",45292,10],
        ["$/NIS Rate","","",4,cell],["Price","","",20,cell],
        ["Lock Down Period","","",10],["Income Tax","","",0.5]
    ]});
    let s = parse_esop_workbook_json(sheet).unwrap();
    (
        s["assumptions"]["usdNisRateUpdatedAt"].clone(),
        s["assumptions"]["currentPriceUsdUpdatedAt"].clone(),
    )
}

#[test]
fn esop_updated_at_text_keeps_what_node_date_parse_accepts() {
    for s in [
        "March 7, 2026",
        "Mar 7 2026",
        "7 March 2026",
        "03/07/2026",
        "2026/03/07",
        "2026-03-07",
        "2026-03-07T10:00:00.000Z",
        "Sat, 07 Mar 2026 10:00:00 GMT",
        "3/7/2026 10:00:00 AM",
        "07.03.2026",
        "Saturday, March 7, 2026 10:00 PM",
        "2026-02-30",
    ] {
        let padded = format!("  {s}\t");
        assert_eq!(esop_updated_at(&padded), (json!(s), json!(s)), "{s:?}");
    }
}

#[test]
fn esop_updated_at_text_drops_what_node_date_parse_rejects() {
    for s in [
        "",
        "   ",
        "not a date",
        "March 7th, 2026",
        "7th March 2026",
        "Mar 7, 2026 at 10:00",
        "2026-13-45",
        "2026-03-07T25:00",
        "2026年3月7日",
        "Mar 7 2026 13:00 PM",
        "Mar 32 2026",
    ] {
        assert_eq!(esop_updated_at(s), (json!(null), json!(null)), "{s:?}");
    }
}

#[test]
fn missing_values_produces_the_empty_sheet_warnings() {
    let range = json!({"address":"Options!A1","rowCount":0,"columnCount":0});
    assert_eq!(
        parse_esop_workbook_json(range.clone()).unwrap()["warnings"],
        json!(["ESOP usedRange.values is empty"])
    );
    let dump = json!({"workbook":{"name":"fixture","worksheet":"test"},"usedRange":range});
    assert_eq!(
        parse_used_range_json(dump, Some("fixed")).unwrap()["warnings"],
        json!(["usedRange.values is empty"])
    );
}
