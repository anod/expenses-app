use crate::{workbook::MONTHS, CoreError};
use chrono::{Days, NaiveDate};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;

mod parser;
pub use parser::{excel_serial_to_iso_date, excel_serial_to_iso_date_time, parse_esop_used_range};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EsopUnlock {
    pub date: String,
    pub amount: f64,
}

/// Field order follows the object the TS workbook parser builds.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopGrant {
    pub id: String,
    pub grant_price_usd: f64,
    pub grant_date: String,
    pub amount: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unlocks: Option<Vec<EsopUnlock>>,
}

fn present_nullable<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopMarketAssumptions {
    pub usd_nis_rate: f64,
    pub current_price_usd: f64,
    pub lock_down_days: f64,
    pub income_tax_rate: f64,
    // Demo grants omit timestamps, parsed workbook grants return explicit null.
    #[serde(
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub usd_nis_rate_updated_at: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "present_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub current_price_usd_updated_at: Option<Option<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopAssumptions {
    #[serde(flatten)]
    pub market: EsopMarketAssumptions,
    pub as_of: String,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopTotals {
    pub gross_nis: f64,
    pub income_tax_nis: f64,
    pub stock_tax_nis: f64,
    pub net_nis: f64,
    pub effective_tax_rate: Option<f64>,
}

impl EsopTotals {
    fn sum<'a>(rows: impl Iterator<Item = &'a EsopComputedGrant>) -> Self {
        let mut totals = Self::default();
        for row in rows {
            totals.gross_nis += row.value.gross_nis;
            totals.income_tax_nis += row.value.income_tax_nis;
            totals.stock_tax_nis += row.value.stock_tax_nis;
            totals.net_nis += row.value.net_nis;
        }
        totals.effective_tax_rate = tax_rate(totals.gross_nis, totals.net_nis);
        totals
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopComputedGrant {
    #[serde(flatten)]
    pub grant: EsopGrant,
    pub age_days: i64,
    pub held_amount: f64,
    #[serde(flatten)]
    pub value: EsopTotals,
    pub stock_tax_rate: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopUnblockForecast {
    pub date: String,
    pub label: String,
    pub unlocked_amount: f64,
    pub total_amount: f64,
    pub sum_nis: f64,
    pub net_nis: f64,
    pub sum_delta_nis: f64,
    pub net_delta_nis: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EsopPastUnlock {
    pub date: String,
    pub label: String,
    pub amount: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsopCalculationResult {
    pub assumptions: EsopAssumptions,
    pub grants: Vec<EsopGrant>,
    pub computed: Vec<EsopComputedGrant>,
    pub totals: EsopTotals,
    pub past_lockdown_totals: EsopTotals,
    pub unblock_forecasts: Vec<EsopUnblockForecast>,
    pub past_unlocks: Vec<EsopPastUnlock>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EsopWorkbookParseResult {
    pub assumptions: EsopMarketAssumptions,
    pub grants: Vec<EsopGrant>,
    pub warnings: Vec<String>,
}

fn iso_shape(s: &str) -> bool {
    s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    if !iso_shape(s) {
        return None;
    }
    let (year, month, day) = (
        s[..4].parse().ok()?,
        s[5..7].parse().ok()?,
        s[8..].parse::<u32>().ok()?,
    );
    if !(1..=31).contains(&day) {
        return None;
    }
    // ECMAScript ISO timestamps permit overflow within the 1..31 day field.
    NaiveDate::from_ymd_opt(year, month, 1)?.checked_add_days(Days::new(u64::from(day - 1)))
}

pub fn esop_unlock_label(s: &str) -> String {
    if !iso_shape(s) {
        return s.into();
    }
    let m = &s[5..7];
    let month = m
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| MONTHS.get(i))
        .copied()
        .unwrap_or(m);
    format!("{month} {}, {}", s[8..].parse::<u32>().unwrap(), &s[..4])
}

fn tax_rate(gross: f64, net: f64) -> Option<f64> {
    (gross != 0.0).then(|| 1.0 - net / gross)
}

/// `Math.max(0, x)`, which keeps NaN where `f64::max` would return 0.
fn js_max0(x: f64) -> f64 {
    if x.is_nan() {
        f64::NAN
    } else if x > 0.0 {
        x
    } else {
        0.0
    }
}

fn value_grant(
    grant: &EsopGrant,
    held_amount: f64,
    a: &EsopMarketAssumptions,
    date: NaiveDate,
) -> Result<EsopComputedGrant, CoreError> {
    let grant_date = parse_date(&grant.grant_date).ok_or_else(|| {
        CoreError(format!(
            "Invalid ESOP grant date for {}: {}",
            grant.id, grant.grant_date
        ))
    })?;
    let age_days = (date - grant_date).num_days();
    let gross_nis = held_amount * a.usd_nis_rate * a.current_price_usd;
    let income_tax_nis = held_amount * grant.grant_price_usd * a.usd_nis_rate * a.income_tax_rate;
    let stock_tax_rate = if age_days as f64 >= a.lock_down_days {
        0.25
    } else {
        a.income_tax_rate
    };
    let stock_tax_nis = js_max0(
        held_amount
            * (a.current_price_usd - grant.grant_price_usd)
            * a.usd_nis_rate
            * stock_tax_rate,
    );
    let net_nis = gross_nis - income_tax_nis - stock_tax_nis;
    Ok(EsopComputedGrant {
        grant: grant.clone(),
        age_days,
        held_amount,
        stock_tax_rate,
        value: EsopTotals {
            gross_nis,
            income_tax_nis,
            stock_tax_nis,
            net_nis,
            effective_tax_rate: tax_rate(gross_nis, net_nis),
        },
    })
}

fn unlock_amount(grant: &EsopGrant, date: &str) -> f64 {
    grant
        .unlocks
        .iter()
        .flatten()
        .filter(|u| u.date == date)
        .fold(0.0, |sum, u| sum + u.amount)
}

pub fn calculate_esop(
    grants: &[EsopGrant],
    mut assumptions: EsopAssumptions,
) -> Result<EsopCalculationResult, CoreError> {
    let as_of = parse_date(&assumptions.as_of)
        .ok_or_else(|| CoreError(format!("Invalid ESOP asOf date: {}", assumptions.as_of)))?;
    assumptions.market.lock_down_days = assumptions.market.lock_down_days.abs();
    let milestones: BTreeSet<_> = grants
        .iter()
        .flat_map(|g| g.unlocks.iter().flatten())
        .filter(|u| u.amount > 0.0 && iso_shape(&u.date))
        .map(|u| u.date.as_str())
        .collect();
    let (passed, future): (Vec<_>, Vec<_>) = milestones
        .into_iter()
        .partition(|&date| date <= assumptions.as_of.as_str());
    let mut warnings = Vec::new();
    let mut computed = Vec::new();
    for grant in grants {
        let held = grant.amount
            + passed
                .iter()
                .fold(0.0, |sum, date| sum + unlock_amount(grant, date));
        let row = value_grant(grant, held, &assumptions.market, as_of)?;
        if row.age_days < 0 {
            warnings.push(format!(
                "Grant {} is dated after asOf ({} > {})",
                grant.id, grant.grant_date, assumptions.as_of
            ));
        }
        computed.push(row);
    }
    let totals = EsopTotals::sum(computed.iter());
    let past_lockdown_totals = EsopTotals::sum(
        computed
            .iter()
            .filter(|r| r.age_days as f64 >= assumptions.market.lock_down_days),
    );
    let past_unlocks = passed
        .into_iter()
        .map(|date| EsopPastUnlock {
            date: date.into(),
            label: esop_unlock_label(date),
            amount: grants
                .iter()
                .fold(0.0, |sum, g| sum + unlock_amount(g, date)),
        })
        .collect();
    let mut cumulative = vec![0.0; grants.len()];
    let mut unblock_forecasts = Vec::new();
    for date in future {
        let on = parse_date(date)
            .ok_or_else(|| CoreError(format!("Invalid ESOP forecast date: {date}")))?;
        let mut future_rows = Vec::new();
        let mut total_amount = 0.0;
        for (i, grant) in grants.iter().enumerate() {
            cumulative[i] += unlock_amount(grant, date);
            let held = computed[i].held_amount + cumulative[i];
            total_amount += held;
            future_rows.push(value_grant(grant, held, &assumptions.market, on)?);
        }
        let value = EsopTotals::sum(future_rows.iter());
        unblock_forecasts.push(EsopUnblockForecast {
            date: date.into(),
            label: format!("After {}", esop_unlock_label(date)),
            unlocked_amount: cumulative.iter().sum(),
            total_amount,
            sum_nis: value.gross_nis,
            net_nis: value.net_nis,
            sum_delta_nis: value.gross_nis - totals.gross_nis,
            net_delta_nis: value.net_nis - totals.net_nis,
        });
    }
    Ok(EsopCalculationResult {
        assumptions,
        grants: grants.to_vec(),
        computed,
        totals,
        past_lockdown_totals,
        unblock_forecasts,
        past_unlocks,
        warnings,
    })
}
