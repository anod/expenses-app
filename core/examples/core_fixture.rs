//! One JSON request on stdin; one result on stdout, or an error and nonzero exit.
//!
//! `calls` mode reads `[{"fn": "<@expenses/shared export>", "args": [...]}]` and
//! answers every call with `{"ok": result}` or `{"err": message}`, so a harness can
//! diff results and thrown messages for many cases in one process.
use expenses_core::{
    budget, calculate_esop_json, dates, esop, forecast_json, generate_virtual_occurrences,
    generate_virtual_occurrences_json, js_date, monthly_prediction_date_str, occurrence_key_of,
    parse_esop_workbook_json, parse_used_range_json, payments, workbook, Cadence, CoreError,
    DailyProjection, IsoDate, RecurringTemplate,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{error::Error, io};

#[derive(Deserialize)]
struct EsopInput {
    grants: Value,
    assumptions: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkbookInput {
    dump: Value,
    fetched_at: Option<String>,
}

#[derive(Deserialize)]
struct Call {
    #[serde(rename = "fn")]
    name: String,
    #[serde(default)]
    args: Vec<Value>,
}

/// The `Pick<RecurringTemplate, 'startDate' | 'cadence'>` of `endDateForPaymentCount`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Scheduled {
    start_date: IsoDate,
    cadence: Cadence,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkbookOptions {
    fetched_at: Option<String>,
}

fn arg<T: DeserializeOwned>(args: &[Value], i: usize) -> Result<T, CoreError> {
    Ok(serde_json::from_value(
        args.get(i).cloned().unwrap_or(Value::Null),
    )?)
}

fn out(value: impl Serialize) -> Result<Value, CoreError> {
    Ok(serde_json::to_value(value)?)
}

fn call(name: &str, a: &[Value]) -> Result<Value, CoreError> {
    let s = |i| arg::<String>(a, i);
    match name {
        "forecast" => forecast_json(arg(a, 0)?),
        "generateVirtualOccurrences" => out(generate_virtual_occurrences(
            &arg::<Vec<RecurringTemplate>>(a, 0)?,
            &arg(a, 1)?,
            &arg(a, 2)?,
        )?),
        "parseIso" => {
            let p = dates::parse_iso(&s(0)?)?;
            Ok(json!({"y": p.y, "m": p.m, "d": p.d}))
        }
        "formatIso" => out(dates::format_iso(arg(a, 0)?, arg(a, 1)?, arg(a, 2)?)),
        "daysInMonth" => out(dates::days_in_month(arg(a, 0)?, arg(a, 1)?)),
        "clampDayInMonth" => out(dates::clamp_day_in_month(
            arg(a, 0)?,
            arg(a, 1)?,
            arg(a, 2)?,
        )?),
        "compareIso" => Ok(json!(dates::compare_iso(&s(0)?, &s(1)?) as i8)),
        "addDays" => out(dates::add_days(&s(0)?, arg(a, 1)?)?),
        "addMonths" => out(dates::add_months(&s(0)?, arg(a, 1)?)?),
        "weekdayOfIso" => out(dates::weekday_of_iso(&s(0)?)?),
        "firstBillingDayOnOrAfter" => {
            out(dates::first_billing_day_on_or_after(&s(0)?, arg(a, 1)?)?)
        }
        "firstBillingDayStrictlyAfter" => {
            out(dates::first_billing_day_strictly_after(&s(0)?, arg(a, 1)?)?)
        }
        "monthlyPredictionDate" => out(dates::monthly_prediction_date(&s(0)?)?),
        "scheduleDateForAnchorColumn" => {
            out(dates::schedule_date_for_anchor_column(&s(0)?, arg(a, 1)?)?)
        }
        "endDateForPaymentCount" => {
            let t: Scheduled = arg(a, 0)?;
            out(payments::end_date_for_payment_count(
                &t.start_date,
                &t.cadence,
                arg(a, 1)?,
            )?)
        }
        "scheduledPaymentCount" => out(payments::scheduled_payment_count(&arg(a, 0)?)?),
        "paymentProgress" => out(payments::payment_progress(&arg(a, 0)?, &arg(a, 1)?)?),
        "installmentPerPayment" => out(payments::installment_per_payment(arg(a, 0)?, arg(a, 1)?)?),
        "installmentFinalPayment" => {
            out(payments::installment_final_payment(arg(a, 0)?, arg(a, 1)?)?)
        }
        "isSpendingBudgetAmount" => out(budget::is_spending_budget_amount(arg(a, 0)?)),
        "spendingBudgetAllocations" => out(budget::spending_budget_allocations(
            &arg(a, 0)?,
            &arg(a, 1)?,
            &arg(a, 2)?,
        )?),
        "projectSpendingBudget" => out(budget::project_spending_budget(&arg(a, 0)?, &arg(a, 1)?)?),
        "calculateEsop" => calculate_esop_json(arg(a, 0)?, arg(a, 1)?),
        "parseEsopUsedRange" => parse_esop_workbook_json(arg(a, 0)?),
        "esopUnlockLabel" => out(esop::esop_unlock_label(&s(0)?)),
        "excelSerialToIsoDate" => out(esop::excel_serial_to_iso_date(arg(a, 0)?)),
        "excelSerialToIsoDateTime" => out(esop::excel_serial_to_iso_date_time(arg(a, 0)?)),
        "parseDescription" => {
            let text = s(0)?;
            let (source, label) = workbook::parse_description(&text);
            Ok(json!({ "source": source, "label": label }))
        }
        "normalizeMonthLabel" => out(workbook::normalize_month_label(&s(0)?)),
        "parseCurrencyFormat" => out(workbook::parse_currency_format(
            arg::<Option<String>>(a, 0)?.as_deref(),
        )),
        "parseWorkbookDump" => {
            let options: Option<WorkbookOptions> = arg(a, 1)?;
            let fetched_at = options.unwrap_or_default().fetched_at;
            parse_used_range_json(arg(a, 0)?, fetched_at.as_deref())
        }
        "todayInZone" => out(dates::today_in_zone(
            &s(0)?,
            arg::<chrono::DateTime<chrono::Utc>>(a, 1)?,
        )?),
        "isShapeValid" => out(IsoDate::is_shape_valid(&s(0)?)),
        "isCalendarValid" => out(IsoDate::is_calendar_valid(&s(0)?)),
        "occurrenceKeyOf" => out(occurrence_key_of(&s(0)?, s(1)?)),
        "buildForecastPeriods" => out(budget::build_forecast_periods(
            &arg::<Vec<DailyProjection>>(a, 0)?,
        )?),
        "generateVirtualOccurrencesJson" => {
            generate_virtual_occurrences_json(arg(a, 0)?, &s(1)?, &s(2)?)
        }
        "monthlyPredictionDateStr" => out(monthly_prediction_date_str(&s(0)?)?),
        "jsDateParse" => out(js_date::js_date_parse(&s(0)?)),
        _ => Err(CoreError(format!("unknown fixture call: {name}"))),
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mode = std::env::args()
        .nth(1)
        .ok_or("expected forecast, esop, esop-parse, workbook or calls")?;
    let input = io::stdin().lock();
    let value = match mode.as_str() {
        "calls" => {
            let calls: Vec<Call> = serde_json::from_reader(input)?;
            calls
                .iter()
                .map(|c| match call(&c.name, &c.args) {
                    Ok(ok) => json!({ "ok": ok }),
                    Err(err) => json!({ "err": err.to_string() }),
                })
                .collect()
        }
        "forecast" => forecast_json(serde_json::from_reader(input)?)?,
        "esop" => {
            let EsopInput {
                grants,
                assumptions,
            } = serde_json::from_reader(input)?;
            calculate_esop_json(grants, assumptions)?
        }
        "esop-parse" => parse_esop_workbook_json(serde_json::from_reader(input)?)?,
        "workbook" => {
            let WorkbookInput { dump, fetched_at } = serde_json::from_reader(input)?;
            parse_used_range_json(dump, fetched_at.as_deref())?
        }
        _ => return Err(format!("unknown fixture mode: {mode}").into()),
    };
    serde_json::to_writer(io::stdout().lock(), &value)?;
    println!();
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}
