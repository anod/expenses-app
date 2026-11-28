use super::{parse_date, EsopGrant, EsopMarketAssumptions, EsopUnlock, EsopWorkbookParseResult};
use crate::{
    dates::{civil_from_days, js_number_to_string},
    js_round,
    workbook::{js_number, js_trim, RawCellValue as Cell, RawUsedRange, Rows},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use regex::Regex;
use std::sync::LazyLock;

const MS_PER_DAY: i64 = 86_400_000;

/// The epoch milliseconds of `new Date(Math.round((serial - 25569) * MS_PER_DAY))`,
/// or `None` for an Invalid Date. JS dates reach year 275760, beyond chrono's range.
fn excel_timestamp(serial: f64) -> Option<i64> {
    let millis = js_round((serial - 25_569.0) * 86_400_000.0);
    (millis.is_finite() && millis.abs() <= 8.64e15).then_some(millis as i64)
}

/// `Date.prototype.toISOString`, with `±YYYYYY` years outside 0000-9999.
fn iso_timestamp(millis: i64) -> String {
    let (days, ms) = (millis.div_euclid(MS_PER_DAY), millis.rem_euclid(MS_PER_DAY));
    let (y, m, d) = civil_from_days(days);
    let year = if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else if y < 0 {
        format!("-{:06}", -y)
    } else {
        format!("+{y:06}")
    };
    format!(
        "{year}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// `excelSerialToIsoDate`: the first 10 characters of the ISO timestamp.
pub fn excel_serial_to_iso_date(serial: f64) -> Option<String> {
    let mut iso = iso_timestamp(excel_timestamp(serial)?);
    iso.truncate(10);
    Some(iso)
}

pub fn excel_serial_to_iso_date_time(serial: f64) -> Option<String> {
    Some(iso_timestamp(excel_timestamp(serial)?))
}

fn number(cell: Option<&Cell>) -> Option<f64> {
    match cell? {
        Cell::Number(n) => Some(*n),
        Cell::Text(s) if !js_trim(s).is_empty() => js_number(&s.replace(',', "")),
        _ => None,
    }
}

fn header(cell: Option<&Cell>) -> String {
    cell.map(|c| js_trim(&c.text()).to_lowercase())
        .unwrap_or_default()
}

fn updated_at(cell: Option<&Cell>) -> Option<String> {
    match cell? {
        Cell::Number(n) => excel_serial_to_iso_date_time(*n),
        Cell::Text(s) => {
            let s = js_trim(s);
            let valid = DateTime::parse_from_rfc3339(s).is_ok()
                || DateTime::parse_from_rfc2822(s).is_ok()
                || parse_date(s).is_some()
                || [
                    "%Y-%m-%dT%H:%M:%S%.f",
                    "%Y-%m-%d %H:%M:%S%.f",
                    "%Y-%m-%dT%H:%M",
                    "%m/%d/%Y %H:%M:%S",
                ]
                .iter()
                .any(|fmt| NaiveDateTime::parse_from_str(s, fmt).is_ok())
                || ["%m/%d/%Y", "%Y/%m/%d", "%b %d, %Y"]
                    .iter()
                    .any(|fmt| NaiveDate::parse_from_str(s, fmt).is_ok());
            valid.then(|| s.into())
        }
        _ => None,
    }
}

struct Header {
    row: usize,
    price: usize,
    date: usize,
    amount: usize,
    unlocks: Vec<(usize, String)>,
}

fn unlock_header(raw: &Cell, text: Option<&Cell>) -> Option<String> {
    static ISO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[0-9]{4}-[0-9]{2}-[0-9]{2}").unwrap());
    if let Some(serial) = number(Some(raw)).filter(|n| (40_000.0..=80_000.0).contains(n)) {
        return excel_serial_to_iso_date(serial);
    }
    [Some(raw), text]
        .into_iter()
        .flatten()
        .find_map(|c| match c {
            Cell::Text(s) => ISO.find(s).map(|m| m.as_str().into()),
            _ => None,
        })
}

fn find_header(range: &RawUsedRange) -> Option<Header> {
    for (row, raw) in range.values.iter().enumerate() {
        let text = range.text.as_ref().and_then(|rows| rows.get(row));
        let names: Vec<_> = text
            .unwrap_or(raw)
            .iter()
            .map(|c| header(Some(c)))
            .collect();
        let pos = |s: &str| names.iter().position(|v| v == s);
        if let (Some(price), Some(date), Some(amount)) =
            (pos("grant price"), pos("grant date"), pos("amount"))
        {
            let unlocks = raw
                .iter()
                .enumerate()
                .filter(|(i, _)| ![price, date, amount].contains(i))
                .filter_map(|(i, c)| Some((i, unlock_header(c, text.and_then(|r| r.get(i)))?)))
                .collect();
            return Some(Header {
                row,
                price,
                date,
                amount,
                unlocks,
            });
        }
    }
    None
}

fn grants(values: &Rows, h: Header, warnings: &mut Vec<String>) -> Vec<EsopGrant> {
    let mut rows = Vec::new();
    for (index, row) in values.iter().enumerate().skip(h.row + 1) {
        let cells = [row.get(h.price), row.get(h.date), row.get(h.amount)];
        let [Some(price), Some(serial), Some(amount)] = cells.map(number) else {
            if !rows.is_empty() {
                break;
            }
            if cells
                .iter()
                .flatten()
                .any(|c| !js_trim(&c.text()).is_empty())
            {
                warnings.push(format!(
                    "Skipped ESOP row {}: grant price, date, or amount is not numeric",
                    index + 1
                ));
            }
            continue;
        };
        let Some(grant_date) = excel_serial_to_iso_date(serial) else {
            warnings.push(format!(
                "Skipped ESOP row {}: invalid Excel date serial {}",
                index + 1,
                js_number_to_string(serial)
            ));
            continue;
        };
        let mut unlocks: Vec<_> = h
            .unlocks
            .iter()
            .filter_map(|(i, date)| {
                Some(EsopUnlock {
                    date: date.clone(),
                    amount: number(row.get(*i)).filter(|n| *n > 0.0)?,
                })
            })
            .collect();
        unlocks.sort_by(|a, b| a.date.cmp(&b.date));
        rows.push(EsopGrant {
            id: format!("excel:{}", index + 1),
            grant_price_usd: price,
            grant_date,
            amount,
            unlocks: (!unlocks.is_empty()).then_some(unlocks),
        });
    }
    if rows.is_empty() {
        warnings.push("No ESOP grant rows detected".into());
    }
    rows
}

fn assumptions(values: &Rows, warnings: &mut Vec<String>) -> EsopMarketAssumptions {
    let pos = |label: &str| values.iter().position(|row| header(row.first()) == label);
    let cell = |r: usize, c: usize| values.get(r).and_then(|row| row.get(c));
    let value = |label, fallback| {
        pos(label)
            .and_then(|i| number(cell(i, 3)))
            .or_else(|| number(cell(fallback, 3)))
    };
    let rate_row = pos("$/nis rate").unwrap_or(11);
    let rate = number(cell(rate_row, 3));
    let price = number(cell(rate_row + 1, 3));
    let tax = value("income tax", 14);
    if rate.is_none() {
        warnings.push("USD/NIS rate could not be parsed from ESOP sheet".into());
    }
    if price.is_none() {
        warnings.push("Current stock price could not be parsed from ESOP sheet".into());
    }
    if tax.is_none() {
        warnings.push("Income tax rate could not be parsed from ESOP sheet".into());
    }
    EsopMarketAssumptions {
        usd_nis_rate: rate.unwrap_or_default(),
        current_price_usd: price.unwrap_or_default(),
        lock_down_days: value("lock down period", 13).unwrap_or(730.0).abs(),
        income_tax_rate: tax.unwrap_or_default(),
        usd_nis_rate_updated_at: Some(updated_at(cell(rate_row, 4))),
        current_price_usd_updated_at: Some(updated_at(cell(rate_row + 1, 4))),
    }
}

pub fn parse_esop_used_range(range: &RawUsedRange) -> EsopWorkbookParseResult {
    let mut warnings = Vec::new();
    if let Some(h) = find_header(range) {
        let grants = grants(&range.values, h, &mut warnings);
        return EsopWorkbookParseResult {
            assumptions: assumptions(&range.values, &mut warnings),
            grants,
            warnings,
        };
    }
    warnings.push(
        if range.values.is_empty() {
            "ESOP usedRange.values is empty"
        } else {
            "ESOP header row not found"
        }
        .into(),
    );
    EsopWorkbookParseResult {
        assumptions: EsopMarketAssumptions {
            usd_nis_rate: 0.0,
            current_price_usd: 0.0,
            lock_down_days: 730.0,
            income_tax_rate: 0.0,
            usd_nis_rate_updated_at: Some(None),
            current_price_usd_updated_at: Some(None),
        },
        grants: Vec::new(),
        warnings,
    }
}
