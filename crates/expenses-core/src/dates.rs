//! Port of `packages/shared/src/forecast/dates.ts`.
//!
//! Dates stay raw strings. The arithmetic reproduces the JS built-ins the TS helpers
//! rely on (`Date.UTC` with its 0-99 year mapping and month/day overflow, number to
//! string conversion, UTF-16 string comparison), so shape-valid but calendar-invalid
//! values such as `2026-02-30` give the same results as Node.

use crate::{CoreError, IsoDate};
use chrono::{DateTime, Utc};
use std::cmp::Ordering;

pub const PREDICTION_POSTING_DAY: u32 = 10;

/// Nested `firstBillingDay*` calls that fit V8's default stack on Node 22 when called
/// from a shallow caller (5989 overflow). The TS recursion only gets this deep for
/// billing day 1 searched strictly after a date, which never terminates before year
/// 10000; Node then throws `RangeError: Maximum call stack size exceeded`.
pub const JS_MAX_CALL_DEPTH: usize = 5977;

const MS_PER_DAY: f64 = 86_400_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IsoParts {
    pub y: u32,
    pub m: u32,
    pub d: u32,
}

/// `parseIso`: shape check only, components are not range checked.
pub fn parse_iso(s: &str) -> Result<IsoParts, CoreError> {
    if !IsoDate::is_shape_valid(s) {
        return Err(CoreError(format!("invalid ISO date: {s}")));
    }
    let num = |from: usize, to: usize| s[from..to].parse().expect("shape-checked digits");
    Ok(IsoParts {
        y: num(0, 4),
        m: num(5, 7),
        d: num(8, 10),
    })
}

/// `String(n)` for a JS number.
pub fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if (1e-6..1e21).contains(&n.abs()) {
        return n.to_string();
    }
    let s = format!("{n:e}");
    match s.split_once('e') {
        Some((mantissa, exp)) if !exp.starts_with('-') => format!("{mantissa}e+{exp}"),
        _ => s,
    }
}

fn pad2(n: f64) -> String {
    if n < 10.0 {
        format!("0{}", js_number_to_string(n))
    } else {
        js_number_to_string(n)
    }
}

/// `formatIso`: the year is not padded, so years below 1000 do not re-parse.
pub fn format_iso(y: f64, m: f64, d: f64) -> IsoDate {
    IsoDate::from_raw(format!(
        "{}-{}-{}",
        js_number_to_string(y),
        pad2(m),
        pad2(d)
    ))
}

/// `compareIso`: JS string comparison (UTF-16 code units) of the raw values.
pub fn compare_iso(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.as_bytes().cmp(b.as_bytes())
    } else {
        a.encode_utf16().cmp(b.encode_utf16())
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date (month 1-12).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The proleptic Gregorian `(year, month 1-12, day)` of days since 1970-01-01.
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// V8 `MakeDay`: month and day overflow into neighbouring months and years.
fn make_day(year: f64, month: f64, date: f64) -> f64 {
    if !((-1e6..=1e6).contains(&year) && (-1e7..=1e7).contains(&month) && date.is_finite()) {
        return f64::NAN;
    }
    let (mut y, mut m) = (year.trunc() as i64, month.trunc() as i64);
    y += m / 12;
    m %= 12;
    if m < 0 {
        m += 12;
        y -= 1;
    }
    (days_from_civil(y, m + 1, 1) - 1) as f64 + date.trunc()
}

/// `Date.UTC(year, month, date)`: years 0-99 mean 1900-1999. NaN when out of range.
fn date_utc(year: f64, month: f64, date: f64) -> f64 {
    let year = if !year.is_nan() && (0.0..=99.0).contains(&year.trunc()) {
        1900.0 + year.trunc()
    } else {
        year
    };
    let t = make_day(year, month, date) * MS_PER_DAY;
    if t.is_finite() && t.abs() <= 8.64e15 {
        t.trunc() + 0.0
    } else {
        f64::NAN
    }
}

/// `[getUTCFullYear(), getUTCMonth(), getUTCDate(), getUTCDay()]`.
fn utc_fields(t: f64) -> [f64; 4] {
    if t.is_nan() {
        return [f64::NAN; 4];
    }
    let days = (t / MS_PER_DAY).floor() as i64;
    let (y, m, d) = civil_from_days(days);
    [
        y as f64,
        (m - 1) as f64,
        d as f64,
        (days + 4).rem_euclid(7) as f64,
    ]
}

/// `daysInMonth(y, m1)` = `new Date(Date.UTC(y, m1, 0)).getUTCDate()`.
pub fn days_in_month(y: f64, m1: f64) -> f64 {
    utc_fields(date_utc(y, m1, 0.0))[2]
}

/// `clampDayInMonth`: `Math.min(day, daysInMonth(y, m1))` after validating `day`.
pub fn clamp_day_in_month(y: f64, m1: f64, day: f64) -> Result<f64, CoreError> {
    if !(day.is_finite() && day.trunc() == day && (1.0..=31.0).contains(&day)) {
        return Err(CoreError(format!(
            "invalid day: {}",
            js_number_to_string(day)
        )));
    }
    let max = days_in_month(y, m1);
    Ok(if max.is_nan() { f64::NAN } else { day.min(max) })
}

/// `addMonths`: calendar month arithmetic, clamping the day to the target month.
pub fn add_months(date: &str, n: i32) -> Result<IsoDate, CoreError> {
    let p = parse_iso(date)?;
    let total = f64::from(p.y) * 12.0 + (f64::from(p.m) - 1.0) + f64::from(n);
    let (ny, nm) = ((total / 12.0).floor(), total % 12.0 + 1.0);
    let nd = clamp_day_in_month(ny, nm, f64::from(p.d))?;
    Ok(format_iso(ny, nm, nd))
}

/// `addDays`, via `Date.UTC(y, m - 1, d + n)`.
pub fn add_days(date: &str, n: i64) -> Result<IsoDate, CoreError> {
    let p = parse_iso(date)?;
    let t = date_utc(
        f64::from(p.y),
        f64::from(p.m) - 1.0,
        f64::from(p.d) + n as f64,
    );
    let [y, m, d, _] = utc_fields(t);
    Ok(format_iso(y, m + 1.0, d))
}

/// `weekdayOfIso`: 0 = Sunday.
pub fn weekday_of_iso(date: &str) -> Result<u32, CoreError> {
    let p = parse_iso(date)?;
    let t = date_utc(f64::from(p.y), f64::from(p.m) - 1.0, f64::from(p.d));
    // Four-digit components always give a finite time value.
    Ok(utc_fields(t)[3] as u32)
}

/// `firstBillingDayOnOrAfter`.
pub fn first_billing_day_on_or_after(from: &str, day: u32) -> Result<IsoDate, CoreError> {
    first_billing_day(from, day, Ordering::is_ge)
}

/// `firstBillingDayStrictlyAfter`. Billing day 1 never matches before year 10000,
/// so it ends in `invalid ISO date: 10000-01-01` or a JS stack overflow, like Node.
pub fn first_billing_day_strictly_after(from: &str, day: u32) -> Result<IsoDate, CoreError> {
    first_billing_day(from, day, Ordering::is_gt)
}

/// The TS recursion unrolled; each iteration is one JS call.
fn first_billing_day(
    from: &str,
    day: u32,
    accept: fn(Ordering) -> bool,
) -> Result<IsoDate, CoreError> {
    let mut from = IsoDate::from(from);
    for _ in 0..JS_MAX_CALL_DEPTH {
        let p = parse_iso(&from)?;
        let (y, m) = (f64::from(p.y), f64::from(p.m));
        let candidate = format_iso(y, m, clamp_day_in_month(y, m, f64::from(day))?);
        if accept(compare_iso(&candidate, &from)) {
            return Ok(candidate);
        }
        from = add_months(&format_iso(y, m, 1.0), 1)?;
    }
    Err(CoreError("Maximum call stack size exceeded".into()))
}

/// `monthlyPredictionDate`: the posting day in the same (possibly overflowing) month.
pub fn monthly_prediction_date(month_like: &str) -> Result<IsoDate, CoreError> {
    let p = parse_iso(month_like)?;
    let (y, m) = (f64::from(p.y), f64::from(p.m));
    let d = clamp_day_in_month(y, m, f64::from(PREDICTION_POSTING_DAY))?;
    Ok(format_iso(y, m, d))
}

/// `scheduleDateForAnchorColumn`.
pub fn schedule_date_for_anchor_column(
    month_like: &str,
    day: Option<u32>,
) -> Result<IsoDate, CoreError> {
    let desired = f64::from(day.unwrap_or(PREDICTION_POSTING_DAY));
    let p = parse_iso(month_like)?;
    let (mut y, mut m) = (f64::from(p.y), f64::from(p.m));
    if desired <= f64::from(PREDICTION_POSTING_DAY) {
        m += 1.0;
        if m > 12.0 {
            m = 1.0;
            y += 1.0;
        }
    }
    Ok(format_iso(y, m, clamp_day_in_month(y, m, desired)?))
}

/// `todayInZone`: the calendar date of `now` in a time zone, resolved like
/// `Intl.DateTimeFormat`: IANA names and links (case-insensitive) or a fixed UTC
/// offset such as `+02:00`, `-0500` or `+02`.
pub fn today_in_zone(timezone: &str, now: DateTime<Utc>) -> Result<IsoDate, CoreError> {
    let named = timezone.parse::<chrono_tz::Tz>().ok().or_else(|| {
        chrono_tz::TZ_VARIANTS
            .iter()
            .copied()
            .find(|tz| tz.name().eq_ignore_ascii_case(timezone))
    });
    if let Some(tz) = named {
        return Ok(now.with_timezone(&tz).date_naive().into());
    }
    let minutes = utc_offset_minutes(timezone)
        .ok_or_else(|| CoreError(format!("Invalid time zone specified: {timezone}")))?;
    let local = now
        .checked_add_signed(chrono::TimeDelta::minutes(minutes))
        .ok_or_else(|| CoreError("Invalid time value".into()))?;
    Ok(local.date_naive().into())
}

/// An ECMA-402 offset time zone (`±HH`, `±HHMM` or `±HH:MM`) in minutes east of UTC.
fn utc_offset_minutes(timezone: &str) -> Option<i64> {
    let (sign, rest) = match timezone.as_bytes().split_first()? {
        (b'+', rest) => (1, rest),
        (b'-', rest) => (-1, rest),
        _ => return None,
    };
    let (h, m) = match *rest {
        [h1, h2] => ([h1, h2], [b'0', b'0']),
        [h1, h2, m1, m2] | [h1, h2, b':', m1, m2] => ([h1, h2], [m1, m2]),
        _ => return None,
    };
    let two = |[a, b]: [u8; 2]| {
        (a.is_ascii_digit() && b.is_ascii_digit())
            .then(|| i64::from(a - b'0') * 10 + i64::from(b - b'0'))
    };
    let (h, m) = (two(h)?, two(m)?);
    (h <= 23 && m <= 59).then_some(sign * (h * 60 + m))
}
