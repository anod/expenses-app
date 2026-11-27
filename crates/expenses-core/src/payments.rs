use crate::dates::*;
use crate::{round_cents, Cadence, CoreError, IsoDate, RecurringTemplate};
use serde::{Deserialize, Serialize};

pub(crate) fn first_on_or_after(start: IsoDate, cadence: &Cadence) -> Result<IsoDate, CoreError> {
    match *cadence {
        Cadence::Monthly { day, .. } => first_billing_day_on_or_after(start, day),
        Cadence::MonthlyPrediction => first_billing_day_on_or_after(start, PREDICTION_POSTING_DAY),
        Cadence::Weekly { day_of_week } if day_of_week <= 6 => add_days(
            start,
            i64::from((day_of_week + 7 - weekday_of_iso(start)) % 7),
        ),
        Cadence::Weekly { day_of_week } => {
            Err(CoreError(format!("invalid dayOfWeek {day_of_week}")))
        }
    }
}

pub(crate) fn next(current: IsoDate, cadence: &Cadence) -> Result<IsoDate, CoreError> {
    match *cadence {
        Cadence::Weekly { .. } => add_days(current, 7),
        _ => first_on_or_after(add_days(current, 1)?, cadence),
    }
}

pub fn end_date_for_payment_count(
    start: IsoDate,
    cadence: &Cadence,
    count: u32,
) -> Result<IsoDate, CoreError> {
    if count == 0 {
        return Err(CoreError("paymentCount must be >= 1 (got 0)".into()));
    }
    let first = first_on_or_after(start, cadence)?;
    if matches!(cadence, Cadence::Weekly { .. }) {
        return add_days(first, i64::from(count - 1) * 7);
    }
    let offset = i32::try_from(count - 1).map_err(|_| CoreError("date out of range".into()))?;
    let month = add_months(first, offset)?;
    let day = match *cadence {
        Cadence::Monthly { day, .. } => day,
        _ => PREDICTION_POSTING_DAY,
    };
    use chrono::Datelike;
    Ok(month
        .with_day(clamp_day_in_month(month.year(), month.month(), day)?)
        .unwrap())
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentProgress {
    pub total: u32,
    pub paid: u32,
}

fn count_payments(
    t: &RecurringTemplate,
    as_of: Option<IsoDate>,
) -> Result<Option<PaymentProgress>, CoreError> {
    let Some(end) = t.end_date else {
        return Ok(None);
    };
    let mut progress = PaymentProgress::default();
    if end >= t.start_date {
        let mut date = first_on_or_after(t.start_date, &t.cadence)?;
        for _ in 0..12_000 {
            if date > end {
                break;
            }
            if as_of.is_none() || !t.skips.as_deref().unwrap_or_default().contains(&date) {
                progress.total += 1;
                if as_of.is_some_and(|as_of| date <= as_of) {
                    progress.paid += 1;
                }
            }
            date = next(date, &t.cadence)?;
        }
    }
    Ok(Some(progress))
}

pub fn scheduled_payment_count(t: &RecurringTemplate) -> Result<Option<u32>, CoreError> {
    Ok(count_payments(t, None)?.map(|p| p.total))
}

pub fn payment_progress(
    t: &RecurringTemplate,
    as_of: IsoDate,
) -> Result<Option<PaymentProgress>, CoreError> {
    count_payments(t, Some(as_of))
}

pub fn installment_per_payment(full_price: f64, count: u32) -> Result<f64, CoreError> {
    if count == 0 {
        return Err(CoreError("installment count must be >= 1 (got 0)".into()));
    }
    Ok(round_cents(full_price / f64::from(count)))
}

pub fn installment_final_payment(full_price: f64, count: u32) -> Result<f64, CoreError> {
    let per = installment_per_payment(full_price, count)?;
    Ok(round_cents(full_price - per * f64::from(count - 1)))
}
