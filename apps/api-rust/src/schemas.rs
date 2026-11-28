//! The request schemas of the Node API (`forecast/schemas.ts`, `esop/routes.ts`,
//! `demo/routes.ts`, `backup/routes.ts`) written against `zod.rs`, so a rejected request carries
//! the same issue list as the zod original.
//!
//! Dates stay raw strings: Node validates them by shape only (`YYYY-MM-DD`), so `2026-02-30` is
//! accepted, stored and echoed verbatim. Only `spendingBudget.asOf` is checked as a real
//! calendar date.

use crate::jsval::JsVal;
use crate::zod::{Abort, Maybe, NumCheck, Res, StrCheck, Zctx};

const ISO_MESSAGE: &str = "must be YYYY-MM-DD";
const CHANNEL_MESSAGE: &str = "channel must be \"bank\", \"cc:<cardId>\" or \"savings:<potId>\"";
const BUDGET_AMOUNT_MESSAGE: &str = "must be a nonnegative amount in whole cents";
const CALENDAR_MESSAGE: &str = "must be a real calendar date";
const CADENCE_OR_DAY_MESSAGE: &str = "either `cadence` or top-level `day` must be provided";
const PAIR_MESSAGE: &str = "recurringId and occurrenceKey must be both set or both null";

/// `/^\d{4}-\d{2}-\d{2}$/` (ASCII digits only, no trailing-newline tolerance).
pub fn iso_date_ok(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

/// `/^(bank|cc:.+|savings:.+)$/` — `.` excludes the JavaScript line terminators.
pub fn channel_ok(text: &str) -> bool {
    if text == "bank" {
        return true;
    }
    let rest = text
        .strip_prefix("cc:")
        .or_else(|| text.strip_prefix("savings:"));
    match rest {
        Some(rest) => !rest.is_empty() && !rest.contains(['\n', '\r', '\u{2028}', '\u{2029}']),
        None => false,
    }
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Node's `spendingBudget.asOf` refinement:
/// `Number.isFinite(Date.parse(d + 'T00:00:00Z')) && new Date(d + 'T00:00:00Z').toISOString()
/// .slice(0, 10) === d`. For a shape-valid date that means a real proleptic Gregorian day
/// (year 0000 allowed).
pub fn is_calendar_valid(text: &str) -> bool {
    if !iso_date_ok(text) {
        return false;
    }
    let year: i64 = text[0..4].parse().unwrap_or(-1);
    let month: i64 = text[5..7].parse().unwrap_or(0);
    let day: i64 = text[8..10].parse().unwrap_or(0);
    if !(1..=12).contains(&month) || day < 1 {
        return false;
    }
    let days_in_month = match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    day <= days_in_month
}

/// `Math.round` for a non-negative number.
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `isSpendingBudgetAmount` from the shared package.
pub fn is_spending_budget_amount(value: f64) -> bool {
    if !value.is_finite() || value < 0.0 {
        return false;
    }
    let cents = value * 100.0;
    let rounded = js_round(cents);
    rounded <= 9_007_199_254_740_991.0 && (cents - rounded).abs() < 1e-7
}

/// `{ ...body, id }` as the PATCH routes build it before parsing: the URL id replaces any `id` in
/// the body, whatever its type, and an array body contributes no named keys.
pub fn with_id(body: &JsVal, id: &str) -> JsVal {
    let mut entries: Vec<(String, JsVal)> = match body {
        JsVal::Obj(entries) => entries
            .iter()
            .filter(|(key, _)| key != "id")
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    entries.push(("id".to_string(), JsVal::Str(id.to_string())));
    JsVal::Obj(entries)
}

fn iso_date_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Regex(iso_date_ok, Some(ISO_MESSAGE))])
}

fn channel_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Regex(channel_ok, Some(CHANNEL_MESSAGE))])
}

fn id_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Min(1), StrCheck::Max(64)])
}

fn finite_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<f64> {
    cx.number(v, &[NumCheck::Finite])
}

fn nonnegative_finite_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<f64> {
    cx.number(v, &[NumCheck::Min(0.0, true), NumCheck::Finite])
}

fn int_range(cx: &mut Zctx, v: Option<&JsVal>, min: f64, max: f64) -> Res<i64> {
    let value = cx.number(
        v,
        &[
            NumCheck::Int,
            NumCheck::Min(min, true),
            NumCheck::Max(max, true),
        ],
    )?;
    Ok(value as i64)
}

fn clamp_policy(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.defaulted(v, "clamp".to_string(), |cx, v| {
        cx.literal_str(v, "clamp").map(|()| "clamp".to_string())
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountInput {
    pub bank_balance: f64,
    pub as_of: String,
}

pub fn account_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<AccountInput> {
    let obj = cx.object(v)?;
    let bank_balance = cx.field(obj, "bankBalance", finite_s);
    let as_of = cx.field(obj, "asOf", iso_date_s);
    let (Ok(bank_balance), Ok(as_of)) = (bank_balance, as_of) else {
        return Err(Abort);
    };
    Ok(AccountInput {
        bank_balance,
        as_of,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardInput {
    pub id: Option<String>,
    pub name: String,
    pub current_debit: f64,
    pub as_of: String,
    pub billing_day_of_month: i64,
    pub mode: Option<String>,
}

pub fn card_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<CardInput> {
    let obj = cx.object(v)?;
    let id = cx.field(obj, "id", |cx, v| cx.optional(v, id_s));
    let name = cx.field(obj, "name", id_s);
    let current_debit = cx.field(obj, "currentDebit", nonnegative_finite_s);
    let as_of = cx.field(obj, "asOf", iso_date_s);
    let billing_day_of_month = cx.field(obj, "billingDayOfMonth", |cx, v| {
        int_range(cx, v, 1.0, 31.0)
    });
    let mode = cx.field(obj, "mode", |cx, v| {
        cx.optional(v, |cx, v| cx.enum_of(v, &["credit", "debit"]))
    });
    let (Ok(id), Ok(name), Ok(current_debit), Ok(as_of), Ok(billing_day_of_month), Ok(mode)) =
        (id, name, current_debit, as_of, billing_day_of_month, mode)
    else {
        return Err(Abort);
    };
    Ok(CardInput {
        id,
        name,
        current_debit,
        as_of,
        billing_day_of_month,
        mode,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PotInput {
    pub id: Option<String>,
    pub name: String,
    pub balance: f64,
    pub as_of: String,
}

pub fn pot_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<PotInput> {
    let obj = cx.object(v)?;
    let id = cx.field(obj, "id", |cx, v| cx.optional(v, id_s));
    let name = cx.field(obj, "name", id_s);
    let balance = cx.field(obj, "balance", nonnegative_finite_s);
    let as_of = cx.field(obj, "asOf", iso_date_s);
    let (Ok(id), Ok(name), Ok(balance), Ok(as_of)) = (id, name, balance, as_of) else {
        return Err(Abort);
    };
    Ok(PotInput {
        id,
        name,
        balance,
        as_of,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum CadenceInput {
    Monthly { day: i64, month_end_policy: String },
    Weekly { day_of_week: i64 },
    MonthlyPrediction,
}

const CADENCE_KINDS: [&str; 3] = ["monthly", "weekly", "monthly_prediction"];

/// `z.discriminatedUnion('kind', [...])`
pub fn cadence_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<CadenceInput> {
    let obj = cx.object(v)?;
    let kind = match obj.get("kind") {
        Some(JsVal::Str(kind)) => CADENCE_KINDS.iter().position(|known| known == kind),
        _ => None,
    };
    match kind {
        Some(0) => {
            let kind = cx.field(obj, "kind", |cx, v| cx.literal_str(v, "monthly"));
            let day = cx.field(obj, "day", |cx, v| int_range(cx, v, 1.0, 31.0));
            let policy = cx.field(obj, "monthEndPolicy", clamp_policy);
            let (Ok(()), Ok(day), Ok(month_end_policy)) = (kind, day, policy) else {
                return Err(Abort);
            };
            Ok(CadenceInput::Monthly {
                day,
                month_end_policy,
            })
        }
        Some(1) => {
            let kind = cx.field(obj, "kind", |cx, v| cx.literal_str(v, "weekly"));
            let day_of_week = cx.field(obj, "dayOfWeek", |cx, v| int_range(cx, v, 0.0, 6.0));
            let (Ok(()), Ok(day_of_week)) = (kind, day_of_week) else {
                return Err(Abort);
            };
            Ok(CadenceInput::Weekly { day_of_week })
        }
        Some(_) => {
            cx.field(obj, "kind", |cx, v| cx.literal_str(v, "monthly_prediction"))?;
            Ok(CadenceInput::MonthlyPrediction)
        }
        None => Err(cx.invalid_discriminator("kind", &CADENCE_KINDS)),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecurringInput {
    pub id: Option<String>,
    pub description: String,
    pub amount: f64,
    pub channel: String,
    pub start_date: String,
    pub end_date: Option<String>,
    pub full_price: Option<f64>,
    pub cadence: Option<CadenceInput>,
    pub day: Option<i64>,
    pub month_end_policy: String,
}

pub fn recurring_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<RecurringInput> {
    let obj = cx.object(v)?;
    let id = cx.field(obj, "id", |cx, v| cx.optional(v, id_s));
    let description = cx.field(obj, "description", |cx, v| {
        cx.string(v, &[StrCheck::Min(1), StrCheck::Max(200)])
    });
    let amount = cx.field(obj, "amount", finite_s);
    let channel = cx.field(obj, "channel", channel_s);
    let start_date = cx.field(obj, "startDate", iso_date_s);
    let end_date = cx.field(obj, "endDate", |cx, v| cx.optional(v, iso_date_s));
    let full_price = cx.field(obj, "fullPrice", |cx, v| cx.optional(v, finite_s));
    let cadence = cx.field(obj, "cadence", |cx, v| cx.optional(v, cadence_input));
    let day = cx.field(obj, "day", |cx, v| {
        cx.optional(v, |cx, v| int_range(cx, v, 1.0, 31.0))
    });
    let month_end_policy = cx.field(obj, "monthEndPolicy", clamp_policy);
    let (
        Ok(id),
        Ok(description),
        Ok(amount),
        Ok(channel),
        Ok(start_date),
        Ok(end_date),
        Ok(full_price),
        Ok(cadence),
        Ok(day),
        Ok(month_end_policy),
    ) = (
        id,
        description,
        amount,
        channel,
        start_date,
        end_date,
        full_price,
        cadence,
        day,
        month_end_policy,
    )
    else {
        return Err(Abort);
    };
    if cadence.is_none() && day.is_none() {
        cx.custom(CADENCE_OR_DAY_MESSAGE);
    }
    Ok(RecurringInput {
        id,
        description,
        amount,
        channel,
        start_date,
        end_date,
        full_price,
        cadence,
        day,
        month_end_policy,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct LedgerInput {
    pub id: Option<String>,
    pub description: String,
    pub amount: f64,
    pub channel: String,
    pub date: String,
    pub status: String,
    pub recurring_id: Option<String>,
    pub occurrence_key: Option<String>,
}

pub fn ledger_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<LedgerInput> {
    let obj = cx.object(v)?;
    let id = cx.field(obj, "id", |cx, v| cx.optional(v, id_s));
    let description = cx.field(obj, "description", |cx, v| {
        cx.string(v, &[StrCheck::Min(1), StrCheck::Max(200)])
    });
    let amount = cx.field(obj, "amount", finite_s);
    let channel = cx.field(obj, "channel", channel_s);
    let date = cx.field(obj, "date", iso_date_s);
    let status = cx.field(obj, "status", |cx, v| {
        cx.defaulted(v, "pending".to_string(), |cx, v| {
            cx.enum_of(v, &["pending", "cleared"])
        })
    });
    let recurring_id = cx.field(obj, "recurringId", |cx, v| {
        cx.optional(v, |cx, v| cx.string(v, &[StrCheck::Min(1)]))
    });
    let occurrence_key = cx.field(obj, "occurrenceKey", |cx, v| {
        cx.optional(v, |cx, v| cx.string(v, &[StrCheck::Min(1)]))
    });
    let (
        Ok(id),
        Ok(description),
        Ok(amount),
        Ok(channel),
        Ok(date),
        Ok(status),
        Ok(recurring_id),
        Ok(occurrence_key),
    ) = (
        id,
        description,
        amount,
        channel,
        date,
        status,
        recurring_id,
        occurrence_key,
    )
    else {
        return Err(Abort);
    };
    if recurring_id.is_none() != occurrence_key.is_none() {
        cx.custom(PAIR_MESSAGE);
    }
    Ok(LedgerInput {
        id,
        description,
        amount,
        channel,
        date,
        status,
        recurring_id,
        occurrence_key,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct BudgetInput {
    pub monthly_allowance: f64,
    pub remaining: f64,
    pub as_of: String,
}

fn budget_amount_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<f64> {
    let value = cx.number(v, &[])?;
    if !is_spending_budget_amount(value) {
        cx.custom(BUDGET_AMOUNT_MESSAGE);
    }
    Ok(value)
}

fn budget_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<BudgetInput> {
    let obj = cx.object(v)?;
    let monthly_allowance = cx.field(obj, "monthlyAllowance", budget_amount_s);
    let remaining = cx.field(obj, "remaining", budget_amount_s);
    let as_of = cx.field(obj, "asOf", |cx, v| {
        let date = iso_date_s(cx, v)?;
        if !is_calendar_valid(&date) {
            cx.custom(CALENDAR_MESSAGE);
        }
        Ok(date)
    });
    let (Ok(monthly_allowance), Ok(remaining), Ok(as_of)) = (monthly_allowance, remaining, as_of)
    else {
        return Err(Abort);
    };
    Ok(BudgetInput {
        monthly_allowance,
        remaining,
        as_of,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingsInput {
    pub threshold: Option<f64>,
    pub timezone: Option<String>,
    pub horizon_months: Option<i64>,
    pub currency: Option<String>,
    /// Trimmed; `Some("")` is an explicit clear.
    pub workbook_url: Option<String>,
    pub esop_stock_symbol: Option<String>,
    pub esop_fx_symbol: Option<String>,
    pub spending_budget: Maybe<BudgetInput>,
}

fn symbol_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Trim, StrCheck::Min(1), StrCheck::Max(64)])
}

pub fn settings_input(cx: &mut Zctx, v: Option<&JsVal>) -> Res<SettingsInput> {
    let obj = cx.object(v)?;
    let threshold = cx.field(obj, "threshold", |cx, v| {
        cx.optional(v, nonnegative_finite_s)
    });
    let timezone = cx.field(obj, "timezone", |cx, v| cx.optional(v, id_s));
    let horizon_months = cx.field(obj, "horizonMonths", |cx, v| {
        cx.optional(v, |cx, v| int_range(cx, v, 1.0, 24.0))
    });
    let currency = cx.field(obj, "currency", |cx, v| {
        cx.optional(v, |cx, v| {
            cx.literal_str(v, "ILS").map(|()| "ILS".to_string())
        })
    });
    // `z.string().trim().max(2048).optional().or(z.literal(''))`
    let workbook_url = cx.field(obj, "workbookUrl", |cx, v| {
        cx.union(
            v,
            |cx, v| {
                cx.optional(v, |cx, v| {
                    cx.string(v, &[StrCheck::Trim, StrCheck::Max(2048)])
                })
            },
            |cx, v| cx.literal_str(v, "").map(|()| Some(String::new())),
        )
    });
    let esop_stock_symbol = cx.field(obj, "esopStockSymbol", |cx, v| cx.optional(v, symbol_s));
    let esop_fx_symbol = cx.field(obj, "esopFxSymbol", |cx, v| cx.optional(v, symbol_s));
    let spending_budget = cx.field(obj, "spendingBudget", |cx, v| {
        cx.nullable_optional(v, budget_input)
    });
    let (
        Ok(threshold),
        Ok(timezone),
        Ok(horizon_months),
        Ok(currency),
        Ok(workbook_url),
        Ok(esop_stock_symbol),
        Ok(esop_fx_symbol),
        Ok(spending_budget),
    ) = (
        threshold,
        timezone,
        horizon_months,
        currency,
        workbook_url,
        esop_stock_symbol,
        esop_fx_symbol,
        spending_budget,
    )
    else {
        return Err(Abort);
    };
    Ok(SettingsInput {
        threshold,
        timezone,
        horizon_months,
        currency,
        workbook_url,
        esop_stock_symbol,
        esop_fx_symbol,
        spending_budget,
    })
}

/// `z.object({ enabled: z.boolean() }).strict()`
pub fn demo_body(cx: &mut Zctx, v: Option<&JsVal>) -> Res<bool> {
    let obj = cx.object(v)?;
    let enabled = cx.field(obj, "enabled", |cx, v| cx.boolean(v));
    cx.strict_keys(obj, &["enabled"]);
    enabled
}

#[derive(Debug, Clone, PartialEq)]
pub struct BackupBody {
    pub target_sheet: Option<String>,
    pub raw_sheet_name: Option<String>,
    pub mode: Option<String>,
}

fn sheet_name_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Trim, StrCheck::Min(1), StrCheck::Max(31)])
}

pub fn backup_body(cx: &mut Zctx, v: Option<&JsVal>) -> Res<BackupBody> {
    let obj = cx.object(v)?;
    let target_sheet = cx.field(obj, "targetSheet", |cx, v| cx.optional(v, sheet_name_s));
    let raw_sheet_name = cx.field(obj, "rawSheetName", |cx, v| cx.optional(v, sheet_name_s));
    let mode = cx.field(obj, "mode", |cx, v| {
        cx.optional(v, |cx, v| cx.enum_of(v, &["overwrite", "new"]))
    });
    cx.strict_keys(obj, &["targetSheet", "rawSheetName", "mode"]);
    let (Ok(target_sheet), Ok(raw_sheet_name), Ok(mode)) = (target_sheet, raw_sheet_name, mode)
    else {
        return Err(Abort);
    };
    Ok(BackupBody {
        target_sheet,
        raw_sheet_name,
        mode,
    })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EsopQuery {
    pub usd_nis_rate: Option<f64>,
    pub current_price_usd: Option<f64>,
    pub lock_down_days: Option<f64>,
    pub income_tax_rate: Option<f64>,
    pub as_of: Option<String>,
}

/// `z.coerce.number()` as an optional property: a missing key is `undefined`, which `optional`
/// lets through before the coercion runs.
fn coerced_optional(cx: &mut Zctx, v: Option<&JsVal>, checks: &[NumCheck]) -> Res<Option<f64>> {
    cx.optional(v, |cx, v| cx.coerce_number(v, checks))
}

pub fn esop_query(cx: &mut Zctx, v: Option<&JsVal>) -> Res<EsopQuery> {
    let obj = cx.object(v)?;
    let usd_nis_rate = cx.field(obj, "usdNisRate", |cx, v| {
        coerced_optional(cx, v, &[NumCheck::Min(0.0, false)])
    });
    let current_price_usd = cx.field(obj, "currentPriceUsd", |cx, v| {
        coerced_optional(cx, v, &[NumCheck::Min(0.0, true)])
    });
    let lock_down_days = cx.field(obj, "lockDownDays", |cx, v| {
        coerced_optional(cx, v, &[NumCheck::Min(0.0, false)])
    });
    let income_tax_rate = cx.field(obj, "incomeTaxRate", |cx, v| {
        coerced_optional(cx, v, &[NumCheck::Min(0.0, true), NumCheck::Max(1.0, true)])
    });
    let as_of = cx.field(obj, "asOf", |cx, v| {
        cx.optional(v, |cx, v| {
            cx.string(v, &[StrCheck::Regex(iso_date_ok, None)])
        })
    });
    let (
        Ok(usd_nis_rate),
        Ok(current_price_usd),
        Ok(lock_down_days),
        Ok(income_tax_rate),
        Ok(as_of),
    ) = (
        usd_nis_rate,
        current_price_usd,
        lock_down_days,
        income_tax_rate,
        as_of,
    )
    else {
        return Err(Abort);
    };
    Ok(EsopQuery {
        usd_nis_rate,
        current_price_usd,
        lock_down_days,
        income_tax_rate,
        as_of,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarketQuery {
    pub stock_symbol: String,
    pub fx_symbol: String,
}

fn market_symbol_s(cx: &mut Zctx, v: Option<&JsVal>, default: &str) -> Res<String> {
    cx.defaulted(v, default.to_string(), |cx, v| {
        cx.string(v, &[StrCheck::Trim, StrCheck::Min(1)])
    })
}

/// `MarketQuery` and `MarketUpdateBody` (the same schema for the query string and the body).
pub fn market_query(cx: &mut Zctx, v: Option<&JsVal>) -> Res<MarketQuery> {
    let obj = cx.object(v)?;
    let stock_symbol = cx.field(obj, "stockSymbol", |cx, v| market_symbol_s(cx, v, "MSFT"));
    let fx_symbol = cx.field(obj, "fxSymbol", |cx, v| market_symbol_s(cx, v, "USDILS=X"));
    let (Ok(stock_symbol), Ok(fx_symbol)) = (stock_symbol, fx_symbol) else {
        return Err(Abort);
    };
    Ok(MarketQuery {
        stock_symbol,
        fx_symbol,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarketValuesBody {
    pub usd_nis_rate: f64,
    pub current_price_usd: f64,
}

pub fn market_values_body(cx: &mut Zctx, v: Option<&JsVal>) -> Res<MarketValuesBody> {
    let obj = cx.object(v)?;
    let usd_nis_rate = cx.field(obj, "usdNisRate", |cx, v| {
        cx.coerce_number(v, &[NumCheck::Min(0.0, false)])
    });
    let current_price_usd = cx.field(obj, "currentPriceUsd", |cx, v| {
        cx.coerce_number(v, &[NumCheck::Min(0.0, true)])
    });
    let (Ok(usd_nis_rate), Ok(current_price_usd)) = (usd_nis_rate, current_price_usd) else {
        return Err(Abort);
    };
    Ok(MarketValuesBody {
        usd_nis_rate,
        current_price_usd,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkbookSettingsBody {
    pub lock_down_days: f64,
    pub income_tax_rate: f64,
}

pub fn workbook_settings_body(cx: &mut Zctx, v: Option<&JsVal>) -> Res<WorkbookSettingsBody> {
    let obj = cx.object(v)?;
    let lock_down_days = cx.field(obj, "lockDownDays", |cx, v| {
        cx.coerce_number(v, &[NumCheck::Min(0.0, false)])
    });
    let income_tax_rate = cx.field(obj, "incomeTaxRate", |cx, v| {
        cx.coerce_number(v, &[NumCheck::Min(0.0, true), NumCheck::Max(1.0, true)])
    });
    let (Ok(lock_down_days), Ok(income_tax_rate)) = (lock_down_days, income_tax_rate) else {
        return Err(Abort);
    };
    Ok(WorkbookSettingsBody {
        lock_down_days,
        income_tax_rate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsfmt;
    use crate::jsparse;
    use crate::zod::{parse, ZFail};
    use serde_json::Value;

    fn js(source: &str) -> JsVal {
        let units: Vec<u16> = source.encode_utf16().collect();
        jsparse::parse(&units).expect("valid JSON")
    }

    fn issues<T: std::fmt::Debug>(result: Result<T, ZFail>) -> String {
        match result {
            Err(ZFail::Issues(issues)) => jsfmt::to_string(&Value::Array(issues)),
            other => panic!("expected validation issues, got {other:?}"),
        }
    }

    #[test]
    fn card_type_errors_keep_zod_key_order() {
        let body = js(
            r#"{"id":5,"name":5,"currentDebit":"x","asOf":[],"billingDayOfMonth":"x","mode":5}"#,
        );
        assert_eq!(
            issues(parse(&body, card_input)),
            concat!(
                r#"[{"code":"invalid_type","expected":"string","received":"number","path":["id"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["name"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"string","path":["currentDebit"],"message":"Expected number, received string"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"array","path":["asOf"],"message":"Expected string, received array"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"string","path":["billingDayOfMonth"],"message":"Expected number, received string"},"#,
                r#"{"expected":"'credit' | 'debit'","received":"number","code":"invalid_type","path":["mode"],"message":"Expected 'credit' | 'debit', received number"}]"#,
            )
        );
    }

    #[test]
    fn card_range_errors_are_message_first() {
        let body = js(r#"{"name":"","currentDebit":-1,"asOf":"2000-01-01","billingDayOfMonth":0}"#);
        assert_eq!(
            issues(parse(&body, card_input)),
            concat!(
                r#"[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["name"]},"#,
                r#"{"code":"too_small","minimum":0,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 0","path":["currentDebit"]},"#,
                r#"{"code":"too_small","minimum":1,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 1","path":["billingDayOfMonth"]}]"#,
            )
        );
    }

    #[test]
    fn card_accepts_calendar_invalid_dates_and_strips_unknown_keys() {
        let body = js(
            r#"{"name":"c","currentDebit":1,"asOf":"2026-02-30","billingDayOfMonth":5,"extra":true}"#,
        );
        let card = parse(&body, card_input).expect("shape-valid date is accepted");
        assert_eq!(card.as_of, "2026-02-30");
        assert_eq!(card.mode, None);
    }

    #[test]
    fn recurring_type_errors_end_with_the_literal_issue() {
        let body = js(
            r#"{"id":1,"description":2,"amount":"x","channel":3,"startDate":4,"endDate":5,"fullPrice":"x","cadence":5,"day":"x","monthEndPolicy":"x"}"#,
        );
        let text = issues(parse(&body, recurring_input));
        assert!(text.contains(r#"{"code":"invalid_type","expected":"object","received":"number","path":["cadence"],"message":"Expected object, received number"}"#), "{text}");
        assert!(text.ends_with(r#"{"received":"x","code":"invalid_literal","expected":"clamp","path":["monthEndPolicy"],"message":"Invalid literal value, expected \"clamp\""}]"#), "{text}");
    }

    #[test]
    fn recurring_without_cadence_or_day_is_refined_only_when_not_aborted() {
        let empty = issues(parse(&js("{}"), recurring_input));
        assert_eq!(
            empty,
            concat!(
                r#"[{"code":"invalid_type","expected":"string","received":"undefined","path":["description"],"message":"Required"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"undefined","path":["amount"],"message":"Required"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"undefined","path":["channel"],"message":"Required"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"undefined","path":["startDate"],"message":"Required"}]"#,
            )
        );
        let refined = issues(parse(
            &js(r#"{"description":"r","amount":1,"channel":"bank","startDate":"2000-01-01"}"#),
            recurring_input,
        ));
        assert_eq!(
            refined,
            r#"[{"code":"custom","message":"either `cadence` or top-level `day` must be provided","path":[]}]"#
        );
        let both = issues(parse(
            &js(&format!(
                r#"{{"description":"{}","amount":1,"channel":"bank","startDate":"2000-01-01"}}"#,
                "d".repeat(201)
            )),
            recurring_input,
        ));
        assert!(
            both.contains(r#""too_big""#) && both.contains("either `cadence`"),
            "{both}"
        );
    }

    #[test]
    fn cadence_union_reports_discriminator_and_branch_errors() {
        let base = |cadence: &str| {
            js(&format!(
                r#"{{"description":"r","amount":1,"channel":"bank","startDate":"2000-01-01","cadence":{cadence}}}"#
            ))
        };
        assert_eq!(
            issues(parse(&base(r#"{"kind":"nope"}"#), recurring_input)),
            r#"[{"code":"invalid_union_discriminator","options":["monthly","weekly","monthly_prediction"],"path":["cadence","kind"],"message":"Invalid discriminator value. Expected 'monthly' | 'weekly' | 'monthly_prediction'"}]"#
        );
        assert_eq!(
            issues(parse(&base("{}"), recurring_input)),
            r#"[{"code":"invalid_union_discriminator","options":["monthly","weekly","monthly_prediction"],"path":["cadence","kind"],"message":"Invalid discriminator value. Expected 'monthly' | 'weekly' | 'monthly_prediction'"}]"#
        );
        assert_eq!(
            issues(parse(&base("null"), recurring_input)),
            r#"[{"code":"invalid_type","expected":"object","received":"null","path":["cadence"],"message":"Expected object, received null"}]"#
        );
        assert_eq!(
            issues(parse(
                &base(r#"{"kind":"monthly","day":32,"monthEndPolicy":"x"}"#),
                recurring_input
            )),
            concat!(
                r#"[{"code":"too_big","maximum":31,"type":"number","inclusive":true,"exact":false,"message":"Number must be less than or equal to 31","path":["cadence","day"]},"#,
                r#"{"received":"x","code":"invalid_literal","expected":"clamp","path":["cadence","monthEndPolicy"],"message":"Invalid literal value, expected \"clamp\""}]"#,
            )
        );
        assert_eq!(
            issues(parse(
                &base(r#"{"kind":"weekly","dayOfWeek":-1.5}"#),
                recurring_input
            )),
            concat!(
                r#"[{"code":"invalid_type","expected":"integer","received":"float","message":"Expected integer, received float","path":["cadence","dayOfWeek"]},"#,
                r#"{"code":"too_small","minimum":0,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 0","path":["cadence","dayOfWeek"]}]"#,
            )
        );
        let parsed = parse(
            &base(r#"{"kind":"monthly_prediction","extra":1}"#),
            recurring_input,
        )
        .expect("extra keys are stripped");
        assert_eq!(parsed.cadence, Some(CadenceInput::MonthlyPrediction));
        let monthly = parse(&base(r#"{"kind":"monthly","day":5}"#), recurring_input).unwrap();
        assert_eq!(
            monthly.cadence,
            Some(CadenceInput::Monthly {
                day: 5,
                month_end_policy: "clamp".to_string()
            })
        );
    }

    #[test]
    fn ledger_issues_and_pairing() {
        let body = js(
            r#"{"description":5,"amount":"x","channel":5,"date":5,"status":5,"recurringId":5,"occurrenceKey":5}"#,
        );
        assert_eq!(
            issues(parse(&body, ledger_input)),
            concat!(
                r#"[{"code":"invalid_type","expected":"string","received":"number","path":["description"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"string","path":["amount"],"message":"Expected number, received string"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["channel"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["date"],"message":"Expected string, received number"},"#,
                r#"{"expected":"'pending' | 'cleared'","received":"number","code":"invalid_type","path":["status"],"message":"Expected 'pending' | 'cleared', received number"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["recurringId"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["occurrenceKey"],"message":"Expected string, received number"}]"#,
            )
        );
        let ok = r#""description":"d","amount":1,"date":"2000-01-01""#;
        for (channel, extra) in [
            ("bad", ""),
            ("cc:", ""),
            ("bank\n", ""),
            ("cc:\u{2028}", ""),
        ] {
            let body = js(&format!(
                r#"{{{ok},"channel":{}{extra}}}"#,
                serde_json::to_string(channel).unwrap()
            ));
            assert_eq!(
                issues(parse(&body, ledger_input)),
                r#"[{"validation":"regex","code":"invalid_string","message":"channel must be \"bank\", \"cc:<cardId>\" or \"savings:<potId>\"","path":["channel"]}]"#,
                "channel {channel:?}"
            );
        }
        let pair = issues(parse(
            &js(&format!(r#"{{{ok},"channel":"bank","recurringId":"r"}}"#)),
            ledger_input,
        ));
        assert_eq!(
            pair,
            r#"[{"code":"custom","message":"recurringId and occurrenceKey must be both set or both null","path":[]}]"#
        );
        let empty = issues(parse(
            &js(&format!(
                r#"{{{ok},"channel":"bank","recurringId":"","occurrenceKey":""}}"#
            )),
            ledger_input,
        ));
        assert_eq!(
            empty,
            concat!(
                r#"[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["recurringId"]},"#,
                r#"{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["occurrenceKey"]}]"#,
            )
        );
        let entry = parse(
            &js(&format!(r#"{{{ok},"channel":"savings:p1"}}"#)),
            ledger_input,
        )
        .unwrap();
        assert_eq!(entry.status, "pending");
    }

    #[test]
    fn settings_issues() {
        let body = js(
            r#"{"threshold":"x","timezone":5,"horizonMonths":"x","currency":"USD","workbookUrl":5,"esopStockSymbol":5,"esopFxSymbol":5,"spendingBudget":5}"#,
        );
        assert_eq!(
            issues(parse(&body, settings_input)),
            concat!(
                r#"[{"code":"invalid_type","expected":"number","received":"string","path":["threshold"],"message":"Expected number, received string"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["timezone"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"string","path":["horizonMonths"],"message":"Expected number, received string"},"#,
                r#"{"received":"USD","code":"invalid_literal","expected":"ILS","path":["currency"],"message":"Invalid literal value, expected \"ILS\""},"#,
                r#"{"code":"invalid_union","unionErrors":[{"issues":[{"code":"invalid_type","expected":"string","received":"number","path":["workbookUrl"],"message":"Expected string, received number"}],"name":"ZodError"},{"issues":[{"received":5,"code":"invalid_literal","expected":"","path":["workbookUrl"],"message":"Invalid literal value, expected \"\""}],"name":"ZodError"}],"path":["workbookUrl"],"message":"Invalid input"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["esopStockSymbol"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"number","path":["esopFxSymbol"],"message":"Expected string, received number"},"#,
                r#"{"code":"invalid_type","expected":"object","received":"number","path":["spendingBudget"],"message":"Expected object, received number"}]"#,
            )
        );
        assert_eq!(
            issues(parse(&js(r#"{"workbookUrl":null}"#), settings_input)),
            concat!(
                r#"[{"code":"invalid_union","unionErrors":[{"issues":[{"code":"invalid_type","expected":"string","received":"null","path":["workbookUrl"],"message":"Expected string, received null"}],"name":"ZodError"},"#,
                r#"{"issues":[{"received":null,"code":"invalid_literal","expected":"","path":["workbookUrl"],"message":"Invalid literal value, expected \"\""}],"name":"ZodError"}],"path":["workbookUrl"],"message":"Invalid input"}]"#,
            )
        );
        assert_eq!(
            issues(parse(&js(r#"{"horizonMonths":2.5}"#), settings_input)),
            r#"[{"code":"invalid_type","expected":"integer","received":"float","message":"Expected integer, received float","path":["horizonMonths"]}]"#
        );
        let long = format!(r#"{{"workbookUrl":"{}"}}"#, "u".repeat(2049));
        assert_eq!(
            issues(parse(&js(&long), settings_input)),
            r#"[{"code":"too_big","maximum":2048,"type":"string","inclusive":true,"exact":false,"message":"String must contain at most 2048 character(s)","path":["workbookUrl"]}]"#
        );
    }

    #[test]
    fn settings_workbook_url_and_budget_states() {
        let trimmed = parse(
            &js(r#"{"workbookUrl":"  https://x.example/a  "}"#),
            settings_input,
        )
        .unwrap();
        assert_eq!(trimmed.workbook_url.as_deref(), Some("https://x.example/a"));
        let cleared = parse(&js(r#"{"workbookUrl":"   "}"#), settings_input).unwrap();
        assert_eq!(cleared.workbook_url.as_deref(), Some(""));
        let absent = parse(&js("{}"), settings_input).unwrap();
        assert_eq!(absent.workbook_url, None);
        assert_eq!(absent.spending_budget, Maybe::Undefined);
        let null = parse(&js(r#"{"spendingBudget":null}"#), settings_input).unwrap();
        assert_eq!(null.spending_budget, Maybe::Null);
        let budget = parse(
            &js(r#"{"spendingBudget":{"monthlyAllowance":90.01,"remaining":30.02,"asOf":"2000-02-29"}}"#),
            settings_input,
        )
        .unwrap();
        assert_eq!(
            budget.spending_budget,
            Maybe::Value(BudgetInput {
                monthly_allowance: 90.01,
                remaining: 30.02,
                as_of: "2000-02-29".to_string()
            })
        );
    }

    #[test]
    fn spending_budget_issues() {
        assert_eq!(
            issues(parse(
                &js(
                    r#"{"spendingBudget":{"monthlyAllowance":-1,"remaining":0.001,"asOf":"2026-02-30"}}"#
                ),
                settings_input
            )),
            concat!(
                r#"[{"code":"custom","message":"must be a nonnegative amount in whole cents","path":["spendingBudget","monthlyAllowance"]},"#,
                r#"{"code":"custom","message":"must be a nonnegative amount in whole cents","path":["spendingBudget","remaining"]},"#,
                r#"{"code":"custom","message":"must be a real calendar date","path":["spendingBudget","asOf"]}]"#,
            )
        );
        assert_eq!(
            issues(parse(
                &js(r#"{"spendingBudget":{"monthlyAllowance":"x","remaining":null,"asOf":"x"}}"#),
                settings_input
            )),
            concat!(
                r#"[{"code":"invalid_type","expected":"number","received":"string","path":["spendingBudget","monthlyAllowance"],"message":"Expected number, received string"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"null","path":["spendingBudget","remaining"],"message":"Expected number, received null"},"#,
                r#"{"validation":"regex","code":"invalid_string","message":"must be YYYY-MM-DD","path":["spendingBudget","asOf"]},"#,
                r#"{"code":"custom","message":"must be a real calendar date","path":["spendingBudget","asOf"]}]"#,
            )
        );
        assert_eq!(
            issues(parse(&js(r#"{"spendingBudget":{}}"#), settings_input)),
            concat!(
                r#"[{"code":"invalid_type","expected":"number","received":"undefined","path":["spendingBudget","monthlyAllowance"],"message":"Required"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"undefined","path":["spendingBudget","remaining"],"message":"Required"},"#,
                r#"{"code":"invalid_type","expected":"string","received":"undefined","path":["spendingBudget","asOf"],"message":"Required"}]"#,
            )
        );
    }

    #[test]
    fn demo_and_backup_bodies_are_strict() {
        assert_eq!(
            issues(parse(&js(r#"{"enabled":false,"extra":1}"#), demo_body)),
            r#"[{"code":"unrecognized_keys","keys":["extra"],"path":[],"message":"Unrecognized key(s) in object: 'extra'"}]"#
        );
        assert_eq!(
            issues(parse(&js("[]"), demo_body)),
            r#"[{"code":"invalid_type","expected":"object","received":"array","path":[],"message":"Expected object, received array"}]"#
        );
        assert_eq!(parse(&js(r#"{"enabled":true}"#), demo_body).unwrap(), true);
        let backup = parse(
            &js(r#"{"targetSheet":"  Snap ","mode":"new"}"#),
            backup_body,
        )
        .unwrap();
        assert_eq!(backup.target_sheet.as_deref(), Some("Snap"));
        assert_eq!(backup.mode.as_deref(), Some("new"));
        assert!(matches!(
            parse(&js(r#"{"mode":"x"}"#), backup_body),
            Err(ZFail::Issues(_))
        ));
    }

    #[test]
    fn esop_query_coercion_and_issues() {
        let ok = parse(
            &js(r#"{"usdNisRate":"0x10","currentPriceUsd":"1e2","lockDownDays":"1e3","incomeTaxRate":".5","asOf":"2030-02-30"}"#),
            esop_query,
        )
        .unwrap();
        assert_eq!(ok.usd_nis_rate, Some(16.0));
        assert_eq!(ok.current_price_usd, Some(100.0));
        assert_eq!(ok.lock_down_days, Some(1000.0));
        assert_eq!(ok.income_tax_rate, Some(0.5));
        assert_eq!(ok.as_of.as_deref(), Some("2030-02-30"));
        assert_eq!(
            issues(parse(&js(r#"{"usdNisRate":"x"}"#), esop_query)),
            r#"[{"code":"invalid_type","expected":"number","received":"nan","path":["usdNisRate"],"message":"Expected number, received nan"}]"#
        );
        assert_eq!(
            issues(parse(
                &js(r#"{"usdNisRate":"0","lockDownDays":"","asOf":"xx"}"#),
                esop_query
            )),
            concat!(
                r#"[{"code":"too_small","minimum":0,"type":"number","inclusive":false,"exact":false,"message":"Number must be greater than 0","path":["usdNisRate"]},"#,
                r#"{"code":"too_small","minimum":0,"type":"number","inclusive":false,"exact":false,"message":"Number must be greater than 0","path":["lockDownDays"]},"#,
                r#"{"validation":"regex","code":"invalid_string","message":"Invalid","path":["asOf"]}]"#,
            )
        );
        let infinite = parse(&js(r#"{"usdNisRate":"Infinity"}"#), esop_query).unwrap();
        assert_eq!(infinite.usd_nis_rate, Some(f64::INFINITY));
        assert!(matches!(
            parse(&js(r#"{"usdNisRate":{"toString":"5"}}"#), esop_query),
            Err(ZFail::Thrown(message)) if message == "Cannot convert object to primitive value"
        ));
        assert_eq!(
            issues(parse(&js(r#"{"asOf":["2030-01-01"]}"#), esop_query)),
            r#"[{"code":"invalid_type","expected":"string","received":"array","path":["asOf"],"message":"Expected string, received array"}]"#
        );
    }

    #[test]
    fn market_bodies() {
        let defaults = parse(&js("{}"), market_query).unwrap();
        assert_eq!(defaults.stock_symbol, "MSFT");
        assert_eq!(defaults.fx_symbol, "USDILS=X");
        assert_eq!(
            issues(parse(&js(r#"{"stockSymbol":"  "}"#), market_query)),
            r#"[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["stockSymbol"]}]"#
        );
        assert_eq!(
            issues(parse(&js("{}"), market_values_body)),
            concat!(
                r#"[{"code":"invalid_type","expected":"number","received":"nan","path":["usdNisRate"],"message":"Expected number, received nan"},"#,
                r#"{"code":"invalid_type","expected":"number","received":"nan","path":["currentPriceUsd"],"message":"Expected number, received nan"}]"#,
            )
        );
        assert_eq!(
            issues(parse(
                &js(r#"{"lockDownDays":1,"incomeTaxRate":2}"#),
                workbook_settings_body
            )),
            r#"[{"code":"too_big","maximum":1,"type":"number","inclusive":true,"exact":false,"message":"Number must be less than or equal to 1","path":["incomeTaxRate"]}]"#
        );
    }

    #[test]
    fn predicates() {
        assert!(iso_date_ok("2026-02-30") && iso_date_ok("0000-00-00"));
        assert!(
            !iso_date_ok("2026-02-30\n") && !iso_date_ok("2026-2-03") && !iso_date_ok("٢٠٢٦-٠٢-٣٠")
        );
        assert!(channel_ok("bank") && channel_ok("cc:x") && channel_ok("savings:a b"));
        assert!(
            !channel_ok("bank ")
                && !channel_ok("cc:")
                && !channel_ok("savings:\r")
                && !channel_ok("x")
        );
        assert!(is_calendar_valid("2000-02-29") && is_calendar_valid("0000-02-29"));
        assert!(!is_calendar_valid("1900-02-29") && !is_calendar_valid("2026-02-30"));
        assert!(
            !is_calendar_valid("2026-13-01")
                && !is_calendar_valid("2026-00-10")
                && !is_calendar_valid("2026-01-00")
        );
        assert!(
            is_spending_budget_amount(0.0)
                && is_spending_budget_amount(90.01)
                && is_spending_budget_amount(0.29)
        );
        assert!(!is_spending_budget_amount(-0.01) && !is_spending_budget_amount(0.001));
        assert!(!is_spending_budget_amount(f64::INFINITY) && !is_spending_budget_amount(1e300));
        assert!(!is_spending_budget_amount(1e14));
    }

    #[test]
    fn with_id_overrides_any_body_id() {
        let body = js(r#"{"id":5,"name":"n"}"#);
        let merged = with_id(&body, "abc");
        assert_eq!(merged.get("id"), Some(&JsVal::Str("abc".to_string())));
        assert_eq!(merged.get("name"), Some(&JsVal::Str("n".to_string())));
        let from_array = with_id(&js("[1,2]"), "abc");
        assert_eq!(from_array.js_own_keys(), vec!["id"]);
    }
}
