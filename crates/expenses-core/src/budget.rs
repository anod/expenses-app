//! Port of `packages/shared/src/forecast/spendingBudget.ts`.

use crate::dates::*;
use crate::{js_round, model::*, CoreError};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// `isSpendingBudgetAmount`: finite, nonnegative, whole cents within the safe-integer range.
pub fn is_spending_budget_amount(value: f64) -> bool {
    let cents = js_round(value * 100.0);
    value.is_finite()
        && value >= 0.0
        && cents <= 9_007_199_254_740_991.0
        && (value * 100.0 - cents).abs() < 1e-7
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Allocation {
    pub date: IsoDate,
    pub amount: f64,
}

/// `Date.parse(`${date}T00:00:00Z`)` in whole days. V8's ISO parser takes the four-digit
/// year literally (no 1900 mapping), months 1-12 and days 1-31, letting the day overflow
/// into the next month. The budget only parses dates produced by the date helpers, so
/// the legacy-parser fallback for other strings is not emulated (NaN).
fn parse_utc_midnight_days(date: &str) -> f64 {
    match parse_iso(date) {
        Ok(p) if (1..=12).contains(&p.m) && (1..=31).contains(&p.d) => {
            (days_from_civil(p.y.into(), p.m.into(), 1) + i64::from(p.d) - 1) as f64
        }
        _ => f64::NAN,
    }
}

fn days_between(from: &str, to: &str) -> f64 {
    js_round(parse_utc_midnight_days(to) - parse_utc_midnight_days(from))
}

/// Allocate integer cents per day; the closing day of a period absorbs the remainder.
pub fn spending_budget_allocations(
    budget: &SpendingBudget,
    from: &IsoDate,
    through: &IsoDate,
) -> Result<Vec<Allocation>, CoreError> {
    if !is_spending_budget_amount(budget.monthly_allowance)
        || !is_spending_budget_amount(budget.remaining)
    {
        return Err(CoreError(
            "spending budget amounts must be finite, nonnegative amounts in whole cents".into(),
        ));
    }
    let snapshot_end = first_billing_day_strictly_after(&budget.as_of, PREDICTION_POSTING_DAY)?;
    let mut allocations = Vec::new();
    let mut date = if *from > budget.as_of {
        from.clone()
    } else {
        add_days(&budget.as_of, 1)?
    };
    while date <= *through {
        let period_end = first_billing_day_on_or_after(&date, PREDICTION_POSTING_DAY)?;
        let is_snapshot = period_end == snapshot_end;
        let period_start = if is_snapshot {
            add_days(&budget.as_of, 1)?
        } else {
            add_days(&add_months(&period_end, -1)?, 1)?
        };
        let total_cents = js_round(
            if is_snapshot {
                budget.remaining
            } else {
                budget.monthly_allowance
            } * 100.0,
        );
        let day_count = days_between(&period_start, &period_end) + 1.0;
        let daily_cents = (total_cents / day_count).floor();
        let cents = if date == period_end {
            total_cents - daily_cents * (day_count - 1.0)
        } else {
            daily_cents
        };
        let next = add_days(&date, 1)?;
        allocations.push(Allocation {
            date,
            amount: cents / 100.0,
        });
        date = next;
    }
    Ok(allocations)
}

/// `projectSpendingBudget`: what is left of the allowance for the rest of today's period.
pub fn project_spending_budget(
    budget: &SpendingBudget,
    today: &IsoDate,
) -> Result<SpendingBudgetForecast, CoreError> {
    let period_end = first_billing_day_strictly_after(today, PREDICTION_POSTING_DAY)?;
    let remaining_cents = spending_budget_allocations(budget, &add_days(today, 1)?, &period_end)?
        .iter()
        .fold(0.0, |sum, a| sum + js_round(a.amount * 100.0));
    Ok(SpendingBudgetForecast {
        budget: budget.clone(),
        remaining_today: remaining_cents / 100.0,
        period_end,
    })
}

/// Group expected cash outflows into forecast periods ending on the 10th.
pub fn build_forecast_periods(days: &[DailyProjection]) -> Result<Vec<ForecastPeriod>, CoreError> {
    let mut periods: IndexMap<IsoDate, ForecastPeriod> = IndexMap::new();
    for day in days {
        let end_date = first_billing_day_on_or_after(&day.date, PREDICTION_POSTING_DAY)?;
        if !periods.contains_key(&end_date) {
            let start_date = add_days(&add_months(&end_date, -1)?, 1)?;
            let period = ForecastPeriod {
                partial: day.date != start_date,
                start_date,
                end_date: end_date.clone(),
                covered_start: day.date.clone(),
                covered_end: day.date.clone(),
                scheduled_outflows: 0.0,
                additional_allowance: 0.0,
                total_outflows: 0.0,
            };
            periods.insert(end_date.clone(), period);
        }
        let period = &mut periods[&end_date];
        period.covered_end = day.date.clone();
        for charge in &day.charges {
            if charge.amount >= 0.0 {
                continue;
            }
            let field = if matches!(charge.source, ChargeSource::SpendingBudget) {
                &mut period.additional_allowance
            } else {
                &mut period.scheduled_outflows
            };
            *field = (js_round(*field * 100.0) - js_round(charge.amount * 100.0)) / 100.0;
        }
    }
    for period in periods.values_mut() {
        period.partial = period.partial || period.covered_end != period.end_date;
        period.total_outflows = (js_round(period.scheduled_outflows * 100.0)
            + js_round(period.additional_allowance * 100.0))
            / 100.0;
    }
    Ok(periods.into_values().collect())
}
