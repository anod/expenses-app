use crate::dates::*;
use crate::{js_round, model::*, CoreError};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

pub fn is_spending_budget_amount(value: f64) -> bool {
    let cents = value * 100.0;
    value >= 0.0
        && js_round(cents) <= 9_007_199_254_740_991.0
        && (cents - js_round(cents)).abs() < 1e-7
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Allocation {
    pub date: IsoDate,
    pub amount: f64,
}

pub fn spending_budget_allocations(
    budget: &SpendingBudget,
    from: IsoDate,
    through: IsoDate,
) -> Result<Vec<Allocation>, CoreError> {
    if !is_spending_budget_amount(budget.monthly_allowance)
        || !is_spending_budget_amount(budget.remaining)
    {
        return Err(CoreError(
            "spending budget amounts must be finite, nonnegative amounts in whole cents".into(),
        ));
    }
    let snapshot_end = first_billing_day_strictly_after(budget.as_of, PREDICTION_POSTING_DAY)?;
    let mut date = from.max(add_days(budget.as_of, 1)?);
    let mut allocations = Vec::new();
    while date <= through {
        let end = first_billing_day_on_or_after(date, PREDICTION_POSTING_DAY)?;
        let (before_start, amount) = if end == snapshot_end {
            (budget.as_of, budget.remaining)
        } else {
            (add_months(end, -1)?, budget.monthly_allowance)
        };
        let total = js_round(amount * 100.0) as i64;
        let count = (end - before_start).num_days();
        let daily = total / count;
        while date <= through.min(end) {
            let cents = if date == end {
                total - daily * (count - 1)
            } else {
                daily
            };
            allocations.push(Allocation {
                date,
                amount: cents as f64 / 100.0,
            });
            date = add_days(date, 1)?;
        }
    }
    Ok(allocations)
}

pub fn project_spending_budget(
    budget: &SpendingBudget,
    today: IsoDate,
) -> Result<SpendingBudgetForecast, CoreError> {
    let period_end = first_billing_day_strictly_after(today, PREDICTION_POSTING_DAY)?;
    let remaining_cents: f64 =
        spending_budget_allocations(budget, add_days(today, 1)?, period_end)?
            .iter()
            .map(|a| js_round(a.amount * 100.0))
            .sum();
    Ok(SpendingBudgetForecast {
        budget: budget.clone(),
        period_end,
        remaining_today: remaining_cents / 100.0,
    })
}

pub fn build_forecast_periods(days: &[DailyProjection]) -> Result<Vec<ForecastPeriod>, CoreError> {
    let mut periods = IndexMap::new();
    for day in days {
        let end_date = first_billing_day_on_or_after(day.date, PREDICTION_POSTING_DAY)?;
        let start_date = add_days(add_months(end_date, -1)?, 1)?;
        let p = periods.entry(end_date).or_insert(ForecastPeriod {
            start_date,
            end_date,
            covered_start: day.date,
            covered_end: day.date,
            partial: day.date != start_date,
            scheduled_outflows: 0.0,
            additional_allowance: 0.0,
            total_outflows: 0.0,
        });
        p.covered_end = day.date;
        for c in day.charges.iter().filter(|c| c.amount < 0.0) {
            let field = if matches!(c.source, ChargeSource::SpendingBudget) {
                &mut p.additional_allowance
            } else {
                &mut p.scheduled_outflows
            };
            *field = (js_round(*field * 100.0) - js_round(c.amount * 100.0)) / 100.0;
        }
    }
    for p in periods.values_mut() {
        p.partial |= p.covered_end != p.end_date;
        p.total_outflows = (js_round(p.scheduled_outflows * 100.0)
            + js_round(p.additional_allowance * 100.0))
            / 100.0;
    }
    Ok(periods.into_values().collect())
}
