use crate::{CoreError, IsoDate};
use chrono::{DateTime, Datelike, Days, Months, Utc};

pub const PREDICTION_POSTING_DAY: u32 = 10;

pub fn parse_iso(s: &str) -> Result<IsoDate, CoreError> {
    let d = s
        .parse::<IsoDate>()
        .ok()
        .filter(|d| s.len() == 10 && d.to_string() == s);
    d.ok_or_else(|| CoreError(format!("invalid ISO date: {s}")))
}

fn out_of_range() -> CoreError {
    CoreError("date out of range".into())
}

pub fn add_months(date: IsoDate, n: i32) -> Result<IsoDate, CoreError> {
    let months = Months::new(n.unsigned_abs());
    if n < 0 {
        date.checked_sub_months(months)
    } else {
        date.checked_add_months(months)
    }
    .ok_or_else(out_of_range)
}

pub fn add_days(date: IsoDate, n: i64) -> Result<IsoDate, CoreError> {
    let days = Days::new(n.unsigned_abs());
    if n < 0 {
        date.checked_sub_days(days)
    } else {
        date.checked_add_days(days)
    }
    .ok_or_else(out_of_range)
}

pub fn days_in_month(year: i32, month: u32) -> Result<u32, CoreError> {
    (28..=31)
        .rev()
        .find(|&day| IsoDate::from_ymd_opt(year, month, day).is_some())
        .ok_or_else(out_of_range)
}

pub fn clamp_day_in_month(year: i32, month: u32, day: u32) -> Result<u32, CoreError> {
    if !(1..=31).contains(&day) {
        return Err(CoreError(format!("invalid day: {day}")));
    }
    Ok(day.min(days_in_month(year, month)?))
}

fn clamped(date: IsoDate, day: u32) -> Result<IsoDate, CoreError> {
    date.with_day(clamp_day_in_month(date.year(), date.month(), day)?)
        .ok_or_else(out_of_range)
}

pub fn first_billing_day_on_or_after(date: IsoDate, day: u32) -> Result<IsoDate, CoreError> {
    let current = clamped(date, day)?;
    if current >= date {
        Ok(current)
    } else {
        clamped(add_months(date, 1)?, day)
    }
}

pub fn first_billing_day_strictly_after(date: IsoDate, day: u32) -> Result<IsoDate, CoreError> {
    first_billing_day_on_or_after(add_days(date, 1)?, day)
}

pub fn monthly_prediction_date(date: IsoDate) -> IsoDate {
    date.with_day(PREDICTION_POSTING_DAY)
        .expect("every month has a tenth")
}

pub fn schedule_date_for_anchor_column(
    date: IsoDate,
    day: Option<u32>,
) -> Result<IsoDate, CoreError> {
    let day = day.unwrap_or(PREDICTION_POSTING_DAY);
    clamped(
        if day <= PREDICTION_POSTING_DAY {
            add_months(date, 1)?
        } else {
            date
        },
        day,
    )
}

pub fn weekday_of_iso(date: IsoDate) -> u32 {
    date.weekday().num_days_from_sunday()
}

pub fn today_in_zone(timezone: &str, now: DateTime<Utc>) -> Result<IsoDate, CoreError> {
    let tz = timezone
        .parse::<chrono_tz::Tz>()
        .map_err(|_| CoreError(format!("Invalid time zone specified: {timezone}")))?;
    Ok(now.with_timezone(&tz).date_naive())
}
