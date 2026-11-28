//! Port of `packages/shared/src/forecast/paymentProgress.ts`.

use crate::dates::*;
use crate::{round_cents, Cadence, CoreError, IsoDate, RecurringTemplate};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Safety bound of the TS loops: ~1000 monthly years or ~230 weekly years.
const MAX_SCHEDULED_OCCURRENCES: usize = 12_000;

fn first_scheduled_occurrence(start: &IsoDate, cadence: &Cadence) -> Result<IsoDate, CoreError> {
    match *cadence {
        Cadence::Monthly { day, .. } => first_billing_day_on_or_after(start, day),
        Cadence::MonthlyPrediction => {
            let cursor = monthly_prediction_date(start)?;
            if cursor < *start {
                monthly_prediction_date(&add_months(start, 1)?)
            } else {
                Ok(cursor)
            }
        }
        Cadence::Weekly { day_of_week } => {
            let diff = (i64::from(day_of_week) - i64::from(weekday_of_iso(start)?) + 7) % 7;
            if diff == 0 {
                Ok(start.clone())
            } else {
                add_days(start, diff)
            }
        }
    }
}

fn next_scheduled_occurrence(cadence: &Cadence, current: &IsoDate) -> Result<IsoDate, CoreError> {
    match *cadence {
        Cadence::Monthly { day, .. } => first_billing_day_on_or_after(&add_days(current, 1)?, day),
        Cadence::MonthlyPrediction => monthly_prediction_date(&add_months(current, 1)?),
        Cadence::Weekly { .. } => add_days(current, 7),
    }
}

/// The inclusive end date for a fixed number of scheduled payments. Payment 1 is the
/// first occurrence on or after `start`.
pub fn end_date_for_payment_count(
    start: &IsoDate,
    cadence: &Cadence,
    payment_count: u32,
) -> Result<IsoDate, CoreError> {
    if payment_count < 1 {
        return Err(CoreError(format!(
            "paymentCount must be >= 1 (got {payment_count})"
        )));
    }
    let mut cursor = first_scheduled_occurrence(start, cadence)?;
    for _ in 1..payment_count {
        cursor = next_scheduled_occurrence(cadence, &cursor)?;
    }
    Ok(cursor)
}

/// `!template.endDate`: open-ended (missing or empty) templates have no count.
fn closed_end(t: &RecurringTemplate) -> Option<&IsoDate> {
    t.end_date.as_ref().filter(|end| !end.is_empty())
}

/// Scheduled occurrences from start through end, ignoring skips; `None` when open-ended.
pub fn scheduled_payment_count(t: &RecurringTemplate) -> Result<Option<u32>, CoreError> {
    let Some(end) = closed_end(t) else {
        return Ok(None);
    };
    if *end < t.start_date {
        return Ok(Some(0));
    }
    let mut total = 0;
    let mut cursor = first_scheduled_occurrence(&t.start_date, &t.cadence)?;
    for _ in 0..MAX_SCHEDULED_OCCURRENCES {
        if cursor > *end {
            break;
        }
        total += 1;
        cursor = next_scheduled_occurrence(&t.cadence, &cursor)?;
    }
    Ok(Some(total))
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentProgress {
    /// Non-skipped scheduled occurrences from start through end, inclusive.
    pub total: u32,
    /// Non-skipped occurrences on or before `asOf`.
    pub paid: u32,
}

/// Progress of a fixed-term template; skipped dates count toward neither total nor paid.
pub fn payment_progress(
    t: &RecurringTemplate,
    as_of: &IsoDate,
) -> Result<Option<PaymentProgress>, CoreError> {
    let Some(end) = closed_end(t) else {
        return Ok(None);
    };
    let mut progress = PaymentProgress::default();
    if *end < t.start_date {
        return Ok(Some(progress));
    }
    let skips: HashSet<&IsoDate> = t.skips.iter().flatten().collect();
    let mut cursor = first_scheduled_occurrence(&t.start_date, &t.cadence)?;
    for _ in 0..MAX_SCHEDULED_OCCURRENCES {
        if cursor > *end {
            break;
        }
        if !skips.contains(&cursor) {
            progress.total += 1;
            if cursor <= *as_of {
                progress.paid += 1;
            }
        }
        cursor = next_scheduled_occurrence(&t.cadence, &cursor)?;
    }
    Ok(Some(progress))
}

pub fn installment_per_payment(full_price: f64, count: u32) -> Result<f64, CoreError> {
    if count < 1 {
        return Err(CoreError(format!(
            "installment count must be >= 1 (got {count})"
        )));
    }
    Ok(round_cents(full_price / f64::from(count)))
}

pub fn installment_final_payment(full_price: f64, count: u32) -> Result<f64, CoreError> {
    let per = installment_per_payment(full_price, count)?;
    Ok(round_cents(full_price - per * f64::from(count - 1)))
}
