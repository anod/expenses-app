use expenses_core::{budget::*, dates::*, payments::*, *};
use serde_json::{json, Value};

fn date(s: &str) -> IsoDate {
    parse_iso(s).unwrap()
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
        input["cards"].as_array_mut().unwrap().push(json!({"id":id,"name":id,"asOf":"2024-02-25","billingDayOfMonth":1,"currentDebit":debit}));
    }
    input["persisted"] = json!([
        make_entry("a", "cc:a", "2024-02-26", -1.0),
        make_entry("b", "cc:b", "2024-03-01", -1.0),
        make_entry("bank", "bank", "2024-03-01", -1.0)
    ]);
    let result = forecast_json(input).unwrap();
    let charges = day(&result, "2024-03-01")["charges"].as_array().unwrap();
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
        payment_progress(&t, date("2024-04-11")).unwrap(),
        Some(PaymentProgress { total: 2, paid: 1 })
    );
    assert_eq!(
        end_date_for_payment_count(t.start_date, &t.cadence, 2).unwrap(),
        date("2024-04-10")
    );
    let monthly = Cadence::Monthly {
        day: 31,
        month_end_policy: MonthEndPolicy::Clamp,
    };
    assert_eq!(
        end_date_for_payment_count(date("2024-01-31"), &monthly, 3).unwrap(),
        date("2024-03-31")
    );
    assert_eq!(
        end_date_for_payment_count(date("2024-02-28"), &Cadence::Weekly { day_of_week: 5 }, 2)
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
    let allocations = spending_budget_allocations(&b, b.as_of, date("2024-03-10")).unwrap();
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
        schedule_date_for_anchor_column(date("2024-12-10"), None).unwrap(),
        date("2025-01-10")
    );
    assert_eq!(
        first_billing_day_strictly_after(date("2024-01-31"), 31).unwrap(),
        date("2024-02-29")
    );
}
