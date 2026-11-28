use expenses_core::{budget::*, dates::*, payments::*, *};
use serde_json::{json, Value};

fn date(s: &str) -> IsoDate {
    IsoDate::from(s)
}

fn base() -> Value {
    json!({
        "templates":[],"persisted":[],"cards":[],
        "account":{"bankBalance":5000,"asOf":"2024-02-25"},
        "today":"2024-02-25",
        "settings":{"timezone":"UTC","horizonMonths":1,"threshold":2000,"currency":"ILS"}
    })
}

fn day<'a>(result: &'a Value, date: &str) -> &'a Value {
    result["days"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["date"] == date)
        .unwrap()
}

fn make_entry(id: &str, channel: &str, date: &str, amount: f64) -> Value {
    json!({"id":id,"description":id,"channel":channel,"date":date,"amount":amount,"status":"pending"})
}

#[test]
fn opening_bill_accounts_for_installments_but_not_ordinary_same_day_charges() {
    let mut input = base();
    input["cards"] = json!([{"id":"v","name":"Visa","asOf":"2024-02-01","billingDayOfMonth":2,"currentDebit":40}]);
    // The card snapshot predates the bank snapshot. Its first bill is settled
    // before walkStart; regular charges still need generating from card.asOf.
    input["templates"] = json!([{
        "id":"plan","description":"item","amount":-30,"fullPrice":-89.99,"channel":"cc:v",
        "cadence":{"kind":"monthly","day":20},"startDate":"2024-02-19","endDate":"2024-04-20"
    }]);
    input["persisted"] = json!([make_entry("extra", "cc:v", "2024-03-02", -10.0)]);
    let result = forecast_json(input.clone()).unwrap();
    let bill = &day(&result, "2024-03-02")["charges"][0];
    assert_eq!(bill["amount"], -40.0);
    assert_eq!(
        bill["source"]["billedEntries"][0]["id"],
        "virtual:plan:2024-02-20"
    );
    assert!(bill["source"].get("accountedEntries").is_none());
    input["cards"][0]["asOf"] = json!("2024-02-05");
    let result = forecast_json(input).unwrap();
    let bill = &day(&result, "2024-03-02")["charges"][0];
    assert_eq!(
        bill["description"],
        "Credit card bill (Visa, opening balance + 1 charge)"
    );
    assert_eq!(bill["amount"], -50.0);
    assert_eq!(
        bill["source"]["accountedEntries"][0]["id"],
        "virtual:plan:2024-02-20"
    );
    assert!(bill["source"]["billedEntries"][0]
        .get("recurringId")
        .is_none());
    assert_eq!(result["cards"][0]["openingDebit"], 40.0);
    assert_eq!(day(&result["cards"][0], "2024-03-02")["outstanding"], 0.0);
}

#[test]
fn bills_follow_map_insertion_order_not_card_or_lexical_order() {
    let mut input = base();
    for (id, debit) in [("b", 0), ("a", 0), ("z", 5)] {
        input["cards"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"asOf":"2024-02-25","billingDayOfMonth":2,"currentDebit":debit}));
    }
    input["persisted"] = json!([
        make_entry("a", "cc:a", "2024-02-26", -1.0),
        make_entry("b", "cc:b", "2024-03-02", -1.0),
        make_entry("bank", "bank", "2024-03-02", -1.0)
    ]);
    let result = forecast_json(input).unwrap();
    let charges = day(&result, "2024-03-02")["charges"].as_array().unwrap();
    assert_eq!(
        charges[0]["source"],
        json!({"kind":"ledger","entryId":"bank"})
    );
    let cards: Vec<_> = charges[1..]
        .iter()
        .map(|c| c["source"]["cardId"].as_str().unwrap())
        .collect();
    assert_eq!(cards, ["z", "a", "b"]);
}

#[test]
fn independent_bank_and_pot_snapshots_and_skipped_overrides() {
    let mut input = base();
    input["today"] = json!("2024-02-29");
    input["pots"] = json!([{"id":"p","name":"pot","balance":100,"asOf":"2024-02-19"}]);
    input["templates"] = json!([{
        "id":"save","description":"save","amount":-5,"channel":"savings:p",
        "cadence":{"kind":"weekly","dayOfWeek":4},"startDate":"2024-02-19","skips":["2024-03-07"]
    }]);
    let mut override_entry = make_entry("saved", "savings:p", "2024-03-08", 100.0);
    override_entry["recurringId"] = json!("save");
    override_entry["occurrenceKey"] = json!("save@2024-03-07");
    input["persisted"] = json!([override_entry]);
    let result = forecast_json(input).unwrap();
    assert_eq!(result["priorDays"][0]["date"], "2024-02-25");
    assert_eq!(result["priorDays"][0]["balance"], 5000.0);
    assert_eq!(result["days"][0]["balance"], 4995.0);
    assert_eq!(result["days"][0]["charges"][0]["source"]["potId"], "p");
    let pot = &result["pots"][0];
    assert_eq!(pot["openingBalance"], 110.0);
    assert_eq!(day(pot, "2024-03-08")["delta"], 0.0);
    assert_eq!(pot["contributedInWindow"], 15.0);
}

#[test]
fn prediction_and_weekly_payment_progress_and_js_half_rounding() {
    let t: RecurringTemplate = serde_json::from_value(json!({
        "id":"x","description":"x","amount":-1,"channel":"bank","cadence":{"kind":"monthly_prediction"},
        "startDate":"2024-02-11","endDate":"2024-05-10","skips":["2024-04-10"]
    })).unwrap();
    assert_eq!(scheduled_payment_count(&t).unwrap(), Some(3));
    assert_eq!(
        payment_progress(&t, &date("2024-04-11")).unwrap(),
        Some(PaymentProgress { total: 2, paid: 1 })
    );
    assert_eq!(
        end_date_for_payment_count(&t.start_date, &t.cadence, 2).unwrap(),
        date("2024-04-10")
    );
    let monthly = Cadence::Monthly {
        day: 31,
        month_end_policy: MonthEndPolicy::Clamp,
    };
    assert_eq!(
        end_date_for_payment_count(&date("2024-01-31"), &monthly, 3).unwrap(),
        date("2024-03-31")
    );
    assert_eq!(
        end_date_for_payment_count(&date("2024-02-28"), &Cadence::Weekly { day_of_week: 5 }, 2)
            .unwrap(),
        date("2024-03-08")
    );
    assert_eq!(installment_per_payment(-0.25, 2).unwrap(), -0.12);
    assert_eq!(installment_final_payment(-0.25, 2).unwrap(), -0.13);
    assert!(installment_per_payment(2.0, 0).is_err());
}

#[test]
fn budget_ages_without_historical_cash_outflows_and_groups_exact_cents() {
    let mut input = base();
    input["settings"]["spendingBudget"] =
        json!({"monthlyAllowance":31,"remaining":29,"asOf":"2024-02-10"});
    let input: ForecastInput = serde_json::from_value(input).unwrap();
    let result = forecast(&input).unwrap();
    assert_eq!(result.days[0].balance, 5000.0);
    assert_eq!(result.spending_budget.unwrap().remaining_today, 14.0);
    let periods = build_forecast_periods(&result.days).unwrap();
    assert_eq!(periods[0].additional_allowance, 14.0);
    assert_eq!(periods[0].total_outflows, 14.0);
    assert_eq!(periods[1].additional_allowance, 15.0);
    assert!(periods.iter().all(|p| p.partial));
    let b = SpendingBudget {
        monthly_allowance: 1.0,
        remaining: 0.05,
        as_of: date("2024-02-10"),
    };
    let allocations = spending_budget_allocations(&b, &b.as_of, &date("2024-03-10")).unwrap();
    assert_eq!(allocations.len(), 29);
    assert_eq!(allocations.last().unwrap().amount, 0.05);
    assert!(allocations[..28].iter().all(|d| d.amount == 0.0));
    assert!(!is_spending_budget_amount(0.001));
}

#[test]
fn validation_reports_errors_instead_of_silently_losing_entries() {
    let mut input = base();
    input["persisted"] = json!([make_entry("e", "savings:x", "2024-03-01", -1.0)]);
    assert_eq!(
        forecast_json(input.clone()).unwrap_err().to_string(),
        "ledger entry e: unknown savings pot x"
    );
    input["persisted"][0]["recurringId"] = json!("only");
    assert!(forecast_json(input.clone())
        .unwrap_err()
        .to_string()
        .contains("both set or both null"));
    input["persisted"] = json!([]);
    input["account"]["asOf"] = json!("2024-02-26");
    assert!(forecast_json(input)
        .unwrap_err()
        .to_string()
        .contains("account asOf must not be in the future"));
}

#[test]
fn cleared_override_suppresses_virtual_and_debit_hits_bank_even_before_card_snapshot() {
    let mut input = base();
    input["today"] = json!("2024-02-29");
    input["cards"] = json!([{"id":"d","name":"Debit","mode":"debit","currentDebit":999,
        "billingDayOfMonth":27,"asOf":"2024-02-29"}]);
    input["templates"] = json!([{"id":"bill","description":"bill","amount":-600,
        "startDate":"2024-02-25","channel":"bank","cadence":{"kind":"monthly","day":28}}]);
    let mut cleared = make_entry("override", "bank", "2024-02-28", -200.0);
    cleared["recurringId"] = json!("bill");
    cleared["occurrenceKey"] = json!("bill@2024-02-28");
    cleared["status"] = json!("cleared");
    input["persisted"] = json!([cleared, make_entry("before", "cc:d", "2024-02-27", -2600.0)]);
    let result = forecast_json(input).unwrap();
    assert_eq!(result["days"][0]["balance"], 2400.0);
    assert_eq!(result["priorDays"][3]["charges"], json!([]));
    assert_eq!(result["status"], "breach");
    assert_eq!(result["minBalanceDate"], "2024-03-28");
    assert_eq!(result["cards"][0]["snapshotDebit"], 0.0);
    assert!(result["cards"][0]["days"]
        .as_array()
        .unwrap()
        .iter()
        .all(|d| d["outstanding"] == 0.0 && d["isBillingDay"] == false));
}

#[test]
fn local_day_and_anchor_date_cross_month_and_year_boundaries() {
    let instant = chrono::DateTime::parse_from_rfc3339("2024-03-31T21:30:00Z")
        .unwrap()
        .to_utc();
    assert_eq!(
        today_in_zone("Asia/Jerusalem", instant).unwrap(),
        date("2024-04-01")
    );
    assert!(today_in_zone("not/a-zone", instant).is_err());
    assert_eq!(
        schedule_date_for_anchor_column("2024-12-10", None).unwrap(),
        date("2025-01-10")
    );
    assert_eq!(
        first_billing_day_strictly_after("2024-01-31", 31).unwrap(),
        date("2024-02-29")
    );
}

#[test]
fn iso_date_keeps_raw_values_and_orders_like_js_strings() {
    let raw: IsoDate = serde_json::from_value(json!("2026-02-30")).unwrap();
    assert_eq!(serde_json::to_value(&raw).unwrap(), json!("2026-02-30"));
    assert_eq!(raw.to_naive(), None);
    assert!(IsoDate::is_shape_valid("2026-13-45") && !IsoDate::is_calendar_valid("2026-13-45"));
    assert!(IsoDate::is_calendar_valid("0000-02-29") && IsoDate::is_calendar_valid("2024-02-29"));
    assert!(!IsoDate::is_calendar_valid("2023-02-29") && !IsoDate::is_shape_valid("2024-2-29"));
    assert!(date("2026-02-30") < date("2026-03-01") && date("999-12-31") > date("2026-01-01"));
    assert_eq!("0000-00-00".parse::<IsoDate>().unwrap(), "0000-00-00");
    assert_eq!(
        "2026-1-01".parse::<IsoDate>().unwrap_err().to_string(),
        "invalid ISO date: 2026-1-01"
    );
}

#[test]
fn date_helpers_reproduce_js_date_utc_normalization() {
    let ok = |result: Result<IsoDate, CoreError>| result.unwrap().into_string();
    let err = |result: Result<IsoDate, CoreError>| result.unwrap_err().to_string();
    assert_eq!(ok(add_days("2026-02-30", 1)), "2026-03-03");
    // Date.UTC maps years 0-99 to 1900-1999 and lets months and days overflow.
    assert_eq!(ok(add_days("0000-00-00", 1)), "1899-12-01");
    assert_eq!(ok(add_days("0050-01-01", 1)), "1950-01-02");
    assert_eq!(ok(add_months("2026-02-30", 1)), "2026-03-30");
    assert_eq!(err(add_months("2026-01-45", 1)), "invalid day: 45");
    assert_eq!(ok(monthly_prediction_date("2026-13-45")), "2026-13-10");
    assert_eq!(ok(monthly_prediction_date("0000-00-00")), "0-00-10");
    assert_eq!(
        ok(first_billing_day_on_or_after("2026-13-45", 10)),
        "2027-02-10"
    );
    assert_eq!(
        ok(first_billing_day_strictly_after("2026-03-00", 1)),
        "2026-03-01"
    );
    // formatIso does not pad the year, so the result no longer parses.
    assert_eq!(
        ok(first_billing_day_strictly_after("0999-05-15", 1)),
        "999-05-01"
    );
    assert_eq!(
        err(first_billing_day_strictly_after("0000-05-15", 1)),
        "invalid ISO date: 0-05-01"
    );
    assert_eq!(weekday_of_iso("2026-02-30").unwrap(), 1);
    // Billing day 1 never lands strictly after the 1st it recurses from.
    assert_eq!(
        err(first_billing_day_strictly_after("9502-01-15", 1)),
        "invalid ISO date: 10000-01-01"
    );
    assert_eq!(
        err(first_billing_day_strictly_after("2024-02-25", 1)),
        "Maximum call stack size exceeded"
    );
}

#[test]
fn calendar_invalid_snapshot_dates_forecast_like_node() {
    let mut input = base();
    input["today"] = json!("2026-03-05");
    input["account"] = json!({"bankBalance":1000,"asOf":"2026-02-30"});
    input["cards"] = json!([{"id":"c","name":"Card","asOf":"2026-02-30","billingDayOfMonth":15,"currentDebit":100}]);
    input["templates"] = json!([{"id":"w","description":"w","amount":-5,"channel":"bank",
        "cadence":{"kind":"weekly","dayOfWeek":1},"startDate":"2026-02-30"}]);
    // The walk steps from 2026-02-30 to 2026-03-03, so entries dated 2026-02-31
    // or 2026-03-00 never reach a balance, exactly as in Node.
    input["persisted"] = json!([
        make_entry("skipped", "bank", "2026-02-31", -10.0),
        make_entry("bad", "cc:c", "2026-03-00", -20.0)
    ]);
    let result = forecast_json(input).unwrap();
    let prior: Vec<_> = result["priorDays"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["date"].as_str().unwrap())
        .collect();
    assert_eq!(prior, ["2026-02-30", "2026-03-03", "2026-03-04"]);
    assert_eq!(
        result["account"],
        json!({"asOf":"2026-02-30","bankBalance":1000.0})
    );
    assert_eq!(day(&result, "2026-03-05")["balance"], 1000.0);
    assert_eq!(day(&result, "2026-03-09")["balance"], 995.0);
    let bill = &day(&result, "2026-03-15")["charges"][0];
    assert_eq!(
        bill["description"],
        "Credit card bill (Card, opening balance + 1 charge)"
    );
    assert_eq!(bill["amount"], -120.0);
    assert_eq!(day(&result, "2026-03-30")["balance"], 860.0);
    assert_eq!(day(&result["cards"][0], "2026-03-14")["outstanding"], 100.0);
}

#[test]
fn virtual_occurrences_compare_raw_dates_for_the_skip_route() {
    let template = |id: &str, cadence: Value, start: &str| -> RecurringTemplate {
        serde_json::from_value(
            json!({"id":id,"description":id,"amount":-1,"channel":"bank",
            "cadence":cadence,"startDate":start}),
        )
        .unwrap()
    };
    let probe = |t: RecurringTemplate, on: &str| {
        generate_virtual_occurrences(&[t], &date(on), &date(on)).map(|v| {
            v.iter()
                .map(|e| e.date.clone().into_string())
                .collect::<Vec<_>>()
        })
    };
    let monthly = json!({"kind":"monthly","day":30});
    assert_eq!(
        probe(template("m", monthly.clone(), "2026-01-30"), "2026-02-30"),
        Ok(vec![])
    );
    assert_eq!(
        probe(
            template("w", json!({"kind":"weekly","dayOfWeek":1}), "2026-02-30"),
            "2026-02-30"
        ),
        Ok(vec!["2026-02-30".to_owned()])
    );
    let start_invalid = template("odd", json!({"kind":"monthly","day":10}), "2026-13-05");
    assert_eq!(
        probe(start_invalid, "2026-13-10"),
        Ok(vec!["2026-13-10".to_owned()])
    );
    assert_eq!(
        probe(template("zero", monthly, "0000-00-00"), "2026-03-01")
            .unwrap_err()
            .to_string(),
        "invalid ISO date: 0-00-30"
    );
}

#[test]
fn credit_card_billing_on_the_first_overflows_like_node() {
    let mut input = base();
    input["cards"] = json!([{"id":"one","name":"One","asOf":"2024-02-25","billingDayOfMonth":1,"currentDebit":0}]);
    assert_eq!(
        forecast_json(input.clone()).unwrap_err().to_string(),
        "Maximum call stack size exceeded"
    );
    input["cards"][0]["mode"] = json!("debit");
    assert!(forecast_json(input).is_ok());
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[test]
fn api_adapters_take_raw_date_strings() {
    let templates = json!([
        {"id":"m","description":"m","amount":-1,"channel":"bank",
         "cadence":{"kind":"monthly","day":30},"startDate":"2026-01-30"},
        {"id":"w","description":"w","amount":-1,"channel":"bank",
         "cadence":{"kind":"weekly","dayOfWeek":1},"startDate":"2026-02-30"}
    ]);
    let out = generate_virtual_occurrences_json(templates, "2026-02-30", "2026-02-30").unwrap();
    let dates: Vec<_> = out.as_array().unwrap().iter().map(|e| &e["date"]).collect();
    assert_eq!(dates, [&json!("2026-02-30")]);
    assert_eq!(
        monthly_prediction_date_str("0000-00-00").unwrap(),
        "0-00-10"
    );
    assert_eq!(
        monthly_prediction_date_str("2026-02")
            .unwrap_err()
            .to_string(),
        "invalid ISO date: 2026-02"
    );
}

#[test]
fn workbook_text_uses_js_whitespace() {
    assert_eq!(
        workbook::normalize_month_label("\u{feff}1\u{feff}Jan 26\u{3000}"),
        "2026-01-01"
    );
    // U+0085 is Unicode White_Space but not JS whitespace.
    assert_eq!(
        workbook::normalize_month_label("1\u{85}Jan\u{85}2026"),
        "1\u{85}Jan\u{85}2026"
    );
    assert_eq!(
        workbook::parse_description("[Visa]\u{feff}Groceries"),
        ("Visa", "Groceries")
    );
    assert_eq!(
        workbook::parse_description("[Visa]\u{85}Groceries"),
        ("", "[Visa]\u{85}Groceries")
    );
}

#[test]
fn workbook_json_follows_js_key_order() {
    let dump = json!({
        "workbook": {"name": "Budget.xlsx", "worksheet": "Plan"},
        "usedRange": {
            "address": "Plan!A1:G2", "rowCount": 2, "columnCount": 7,
            "values": [
                ["", "", "", "1 Jan 2026", 46054, "__proto__", 1e21],
                ["bank", 1, "Rent", "0x1000000000000081", -200, -300, -400]
            ]
        }
    });
    let out = parse_used_range_json(dump, Some("2026-01-01T00:00:00.000Z")).unwrap();
    assert_eq!(
        keys(&out["workbook"]),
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
    assert_eq!(out["workbook"]["lastModifiedDateTime"], Value::Null);
    let labels: Vec<_> = out["months"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["1 Jan 2026", "46054", "__proto__", "1e+21"]);
    // Index-like keys come first and `amounts['__proto__'] = ...` adds no own key.
    let amounts = &out["rows"][0]["amounts"];
    assert_eq!(keys(amounts), ["46054", "2026-01-01", "1e+21"]);
    // Hex text rounds once to the nearest double (2^60 + 256), like `Number()`.
    assert_eq!(amounts["2026-01-01"]["value"], 1_152_921_504_606_847_232.0);
}

#[test]
fn esop_serial_dates_cover_the_js_date_range() {
    assert_eq!(
        esop::excel_serial_to_iso_date_time(45_658.5).as_deref(),
        Some("2025-01-01T12:00:00.000Z")
    );
    let max = 25_569.0 + 1e8;
    assert_eq!(
        esop::excel_serial_to_iso_date(max).as_deref(),
        Some("+275760-09")
    );
    assert_eq!(
        esop::excel_serial_to_iso_date_time(max).as_deref(),
        Some("+275760-09-13T00:00:00.000Z")
    );
    assert_eq!(
        esop::excel_serial_to_iso_date_time(25_569.0 - 1e8).as_deref(),
        Some("-271821-04-20T00:00:00.000Z")
    );
    assert_eq!(esop::excel_serial_to_iso_date(max + 1.0), None);
    let range = json!({"address":"A1:C2","rowCount":2,"columnCount":3,
        "values":[["Grant price","Grant date","Amount"],[1,1e21,10]]});
    let out = parse_esop_workbook_json(range).unwrap();
    assert_eq!(
        out["warnings"][0],
        "Skipped ESOP row 2: invalid Excel date serial 1e+21"
    );
}

#[test]
fn today_in_zone_accepts_what_intl_accepts() {
    let now: chrono::DateTime<chrono::Utc> = "2026-11-28T22:30:00Z".parse().unwrap();
    let today = |tz: &str| today_in_zone(tz, now).map(IsoDate::into_string);
    for (tz, expected) in [
        ("Asia/Jerusalem", "2026-11-29"),
        ("asia/jerusalem", "2026-11-29"),
        ("utc", "2026-11-28"),
        ("Israel", "2026-11-29"),
        ("US/Pacific", "2026-11-28"),
        ("+02:00", "2026-11-29"),
        ("+0200", "2026-11-29"),
        ("+02", "2026-11-29"),
        ("-05:00", "2026-11-28"),
    ] {
        assert_eq!(today(tz).as_deref(), Ok(expected), "{tz}");
    }
    for tz in ["Foo/Bar", "UTC ", ""] {
        assert_eq!(
            today(tz).unwrap_err().to_string(),
            format!("Invalid time zone specified: {tz}")
        );
    }
}

#[test]
fn esop_json_echoes_inputs_in_js_key_order() {
    let grants = json!([{"note":"kept","5":1,"id":"g1","grantDate":"2024-01-01",
        "grantPriceUsd":1,"amount":10}]);
    let assumptions = json!({"extra":true,"usdNisRate":3.5,"currentPriceUsd":10,
        "lockDownDays":-730,"incomeTaxRate":0.5,"asOf":"2026-01-01"});
    let out = calculate_esop_json(grants, assumptions).unwrap();
    assert_eq!(
        keys(&out["assumptions"]),
        [
            "extra",
            "usdNisRate",
            "currentPriceUsd",
            "lockDownDays",
            "incomeTaxRate",
            "asOf"
        ]
    );
    assert_eq!(out["assumptions"]["lockDownDays"], 730.0);
    assert_eq!(
        keys(&out["grants"][0]),
        ["5", "note", "id", "grantDate", "grantPriceUsd", "amount"]
    );
    let row = &out["computed"][0];
    assert_eq!(
        keys(row),
        [
            "5",
            "note",
            "id",
            "grantDate",
            "grantPriceUsd",
            "amount",
            "ageDays",
            "heldAmount",
            "grossNis",
            "incomeTaxNis",
            "stockTaxNis",
            "netNis",
            "effectiveTaxRate",
            "stockTaxRate"
        ]
    );
    assert_eq!(row["ageDays"], 731);
    assert_eq!(row["stockTaxRate"], 0.25);
    assert_eq!(row["netNis"], 253.75);

    // Parsed grants serialize in the order the TS parser builds them.
    let grant: esop::EsopGrant = serde_json::from_value(
        json!({"amount":1,"grantDate":"2024-01-01","id":"g","grantPriceUsd":2}),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_string(&grant).unwrap(),
        r#"{"id":"g","grantPriceUsd":2.0,"grantDate":"2024-01-01","amount":1.0}"#
    );
}

#[test]
fn esop_stock_tax_keeps_nan_like_math_max() {
    // 0 shares times an infinite price gap is NaN; `Math.max(0, NaN)` stays NaN.
    let grants = json!([{"id":"n","grantDate":"2024-01-01","grantPriceUsd":-1e308,"amount":0}]);
    let assumptions = json!({"usdNisRate":3.5,"currentPriceUsd":1e308,"lockDownDays":730,
        "incomeTaxRate":0.5,"asOf":"2026-01-01"});
    let out = calculate_esop_json(grants, assumptions).unwrap();
    assert_eq!(out["computed"][0]["stockTaxNis"], Value::Null);
    assert_eq!(out["totals"]["stockTaxNis"], Value::Null);
}
