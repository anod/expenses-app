use chrono::{SecondsFormat, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde::{de::Error, Deserialize, Deserializer, Serialize};
use std::{borrow::Cow, sync::LazyLock};

/// ECMAScript `WhiteSpace` and `LineTerminator`, as used by `trim()`, `\s` and
/// `Number()`. Unlike `char::is_whitespace` it includes U+FEFF and excludes U+0085.
pub(crate) fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// The members of the JS `\s` class, for use inside a regex character class.
macro_rules! js_ws {
    () => {
        r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}"
    };
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawCellValue {
    Text(String),
    Number(f64),
    Bool(bool),
    Null,
}
pub type Rows = Vec<Vec<RawCellValue>>;

// Both workbook parsers return an empty-range warning for a missing/non-array
// values matrix. Within a matrix, Graph may return a blank row as null.
fn range_values<'de, D: Deserializer<'de>>(d: D) -> Result<Rows, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    if !value.is_array() {
        return Ok(Vec::new());
    }
    let rows: Vec<Option<Vec<RawCellValue>>> =
        serde_json::from_value(value).map_err(D::Error::custom)?;
    Ok(rows.into_iter().map(Option::unwrap_or_default).collect())
}

impl RawCellValue {
    /// `String(value)`.
    pub(crate) fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Text(s) => s.into(),
            Self::Number(n) => crate::dates::js_number_to_string(*n).into(),
            Self::Bool(b) => if *b { "true" } else { "false" }.into(),
            Self::Null => "".into(),
        }
    }
}

/// A finite `Number(text)`, or `None` where JS gives NaN or an infinity.
pub(crate) fn js_number(text: &str) -> Option<f64> {
    let text = js_trim(text);
    if text.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            return radix_literal(digits, radix);
        }
    }
    text.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// A `0x`/`0o`/`0b` literal rounded to the nearest double, ties to even, like V8.
fn radix_literal(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let bits = radix.trailing_zeros();
    let (mut n, mut extra, mut sticky) = (0u128, 0i64, false);
    for c in digits.chars() {
        let digit = c.to_digit(radix)?;
        if n >> 120 != 0 {
            sticky |= digit != 0;
            extra += i64::from(bits);
        } else {
            n = (n << bits) | u128::from(digit);
        }
    }
    if n == 0 {
        return Some(0.0);
    }
    let len = 128 - n.leading_zeros();
    let (mut mantissa, mut exponent) = if len <= 53 {
        (n as u64, extra)
    } else {
        let shift = len - 53;
        let mantissa = (n >> shift) as u64;
        let rest = n & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        let up = rest > half || (rest == half && (sticky || mantissa & 1 == 1));
        (mantissa + u64::from(up), extra + i64::from(shift))
    };
    if mantissa == 1 << 53 {
        mantissa >>= 1;
        exponent += 1;
    }
    if exponent > 1023 {
        return None;
    }
    let value = mantissa as f64 * f64::from_bits(((exponent + 1023) as u64) << 52);
    value.is_finite().then_some(value)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawUsedRange {
    pub address: String,
    pub row_count: usize,
    pub column_count: usize,
    #[serde(default, deserialize_with = "range_values")]
    pub values: Rows,
    pub formulas: Option<Rows>,
    pub number_format: Option<Vec<Vec<String>>>,
    pub text: Option<Rows>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbookInfo {
    pub name: String,
    pub worksheet: String,
    pub last_modified_date_time: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawWorkbookDump {
    pub workbook: WorkbookInfo,
    pub used_range: RawUsedRange,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbookCurrency {
    pub code: Option<String>,
    pub symbol: Option<String>,
    pub locale: Option<String>,
    pub raw_format: Option<String>,
}

/// Fields in the TS key order; `lastModifiedDateTime` is always present (null when unknown).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbookMeta {
    pub name: String,
    pub worksheet: String,
    pub range: String,
    pub row_count: usize,
    pub column_count: usize,
    pub last_modified_date_time: Option<String>,
    pub fetched_at: String,
    pub currency: WorkbookCurrency,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonthColumn {
    pub key: String,
    pub label: String,
    pub column_index: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmountCell {
    pub row_index: usize,
    pub column_index: usize,
    pub value: Option<f64>,
    pub is_formula: bool,
    pub formula: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowKind {
    Balance,
    Expense,
    Derived,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpenseRow {
    pub row_index: usize,
    pub source: String,
    pub day: Option<f64>,
    pub label: String,
    pub label_trimmed: String,
    pub kind: RowKind,
    pub amounts: IndexMap<String, AmountCell>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkbookSnapshot {
    pub workbook: WorkbookMeta,
    pub months: Vec<MonthColumn>,
    pub balance_row: Option<ExpenseRow>,
    pub rows: Vec<ExpenseRow>,
    pub warnings: Vec<String>,
}

pub(crate) const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

pub fn normalize_month_label(label: &str) -> String {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^([0-9]{1,2})[-",
            js_ws!(),
            r"]([A-Za-z]{3})[-",
            js_ws!(),
            r"]([0-9]{2,4})$"
        ))
        .unwrap()
    });
    if let Some(m) = LABEL.captures(js_trim(label)) {
        if let Some(month) = MONTHS
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&m[2]))
        {
            let day = m[1].parse::<u32>().unwrap();
            let mut year = m[3].parse::<u32>().unwrap();
            if year < 100 {
                year += 2000;
            }
            return format!("{year}-{:02}-{day:02}", month + 1);
        }
    }
    label.to_owned()
}

pub fn parse_description(description: &str) -> (&str, &str) {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^\[([^\]]+)\][",
            js_ws!(),
            r"]+([^\r\n\x{2028}\x{2029}]*)$"
        ))
        .unwrap()
    });
    if let Some(m) = PREFIX.captures(description) {
        (m.get(1).unwrap().as_str(), m.get(2).unwrap().as_str())
    } else {
        ("", description)
    }
}

pub fn parse_currency_format(format: Option<&str>) -> WorkbookCurrency {
    static CURRENCY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[\$([^\]\-]+)(?:-([A-Za-z]{2,3}(?:-[A-Za-z0-9]+)*))?\]").unwrap()
    });
    const SYMBOLS: [(&str, &str); 6] = [
        ("ILS", "₪"),
        ("USD", "$"),
        ("EUR", "€"),
        ("GBP", "£"),
        ("RUB", "₽"),
        ("JPY", "¥"),
    ];
    let mut currency = WorkbookCurrency {
        raw_format: format.map(str::to_owned),
        ..Default::default()
    };
    if let Some(m) = format.and_then(|s| CURRENCY.captures(s)) {
        let token = js_trim(&m[1]);
        currency.locale = m.get(2).map(|s| s.as_str().to_owned());
        if let Some((code, symbol)) = SYMBOLS
            .iter()
            .find(|(code, symbol)| *symbol == token || code.eq_ignore_ascii_case(token))
        {
            currency.code = Some((*code).into());
            currency.symbol = Some((*symbol).into());
        } else if token.len() == 3 && token.bytes().all(|c| c.is_ascii_alphabetic()) {
            currency.code = Some(token.to_ascii_uppercase());
        } else if !token.is_empty() {
            currency.symbol = Some(token.into());
        }
    }
    currency
}

fn amount(cell: Option<&RawCellValue>) -> Option<f64> {
    match cell? {
        RawCellValue::Number(n) => Some(*n),
        RawCellValue::Text(s) if !js_trim(s).is_empty() => {
            let clean: String = s
                .chars()
                .filter(|c| !is_js_whitespace(*c) && !",₪$€£¥".contains(*c))
                .collect();
            if let Some(s) = clean.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                js_number(&format!("-{s}"))
            } else {
                js_number(&clean)
            }
        }
        _ => None,
    }
}

fn label(cell: Option<&RawCellValue>) -> String {
    cell.map(RawCellValue::text)
        .filter(|s| !js_trim(s).is_empty())
        .unwrap_or_default()
        .into_owned()
}

fn balance_index(range: &RawUsedRange, months: &[MonthColumn]) -> Option<usize> {
    // Not `(?i)`: Unicode case folding would also accept `ſ`, which JS `/i` rejects.
    static SUM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(concat!(r"^=[Ss][Uu][Mm][", js_ws!(), r"]*\(")).unwrap());
    if let Some(formulas) = &range.formulas {
        if !months.is_empty() {
            for (i, row) in formulas.iter().enumerate().skip(1) {
                let count = months.iter().filter(|m| matches!(row.get(m.column_index), Some(RawCellValue::Text(s)) if SUM.is_match(s))).count();
                if count >= months.len().div_ceil(2) {
                    return Some(i);
                }
            }
        }
    }
    range
        .values
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, row)| {
            matches!(
                js_trim(&label(row.get(2))).to_lowercase().as_str(),
                "счет" | "balance" | "итого" | "total"
            )
            .then_some(i)
        })
}

fn detect_currency(row: Option<&Vec<String>>, months: &[MonthColumn]) -> WorkbookCurrency {
    let Some(row) = row else {
        return WorkbookCurrency::default();
    };
    for month in months {
        let parsed = parse_currency_format(row.get(month.column_index).map(String::as_str));
        if parsed.code.is_some() || parsed.symbol.is_some() {
            return parsed;
        }
    }
    WorkbookCurrency {
        raw_format: row.get(3).cloned(),
        ..Default::default()
    }
}

pub fn parse_workbook_dump(dump: &RawWorkbookDump, fetched_at: Option<&str>) -> WorkbookSnapshot {
    let range = &dump.used_range;
    let mut snapshot = WorkbookSnapshot {
        workbook: WorkbookMeta {
            name: dump.workbook.name.clone(),
            worksheet: dump.workbook.worksheet.clone(),
            range: range.address.clone(),
            row_count: range.row_count,
            column_count: range.column_count,
            last_modified_date_time: dump.workbook.last_modified_date_time.clone(),
            fetched_at: fetched_at
                .map(str::to_owned)
                .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            currency: WorkbookCurrency::default(),
        },
        months: Vec::new(),
        balance_row: None,
        rows: Vec::new(),
        warnings: Vec::new(),
    };
    let Some(header) = range.values.first() else {
        snapshot.warnings.push("usedRange.values is empty".into());
        return snapshot;
    };
    for (column_index, cell) in header.iter().enumerate().skip(3) {
        let label = js_trim(&cell.text()).to_owned();
        if !label.is_empty() {
            snapshot.months.push(MonthColumn {
                column_index,
                key: normalize_month_label(&label),
                label,
            });
        }
    }
    if snapshot.months.is_empty() {
        snapshot
            .warnings
            .push("No month columns detected in header row".into());
    }
    let balance = balance_index(range, &snapshot.months);
    if balance.is_none() {
        snapshot
            .warnings
            .push("Balance row could not be detected".into());
    }
    let currency = detect_currency(
        balance.and_then(|i| range.number_format.as_ref()?.get(i)),
        &snapshot.months,
    );
    if currency.code.is_none() && currency.symbol.is_none() {
        snapshot
            .warnings
            .push("Currency could not be determined from numberFormat".into());
    }
    snapshot.workbook.currency = currency;
    for (row_index, row) in range.values.iter().enumerate().skip(1) {
        let raw_label = label(row.get(2));
        let trimmed = js_trim(&raw_label);
        let lower = trimmed.to_lowercase();
        let kind = if Some(row_index) == balance {
            RowKind::Balance
        } else if ["остаток", "remainder", "balance left", "остается"]
            .iter()
            .any(|s| lower.contains(s))
        {
            RowKind::Derived
        } else {
            RowKind::Expense
        };
        let mut amounts = IndexMap::new();
        for m in &snapshot.months {
            // `amounts['__proto__'] = ...` replaces the prototype; no own key is added.
            if m.key == "__proto__" {
                continue;
            }
            let column_index = m.column_index;
            let formula = range
                .formulas
                .as_ref()
                .and_then(|fs| fs.get(row_index)?.get(column_index))
                .and_then(|c| match c {
                    RawCellValue::Text(f) if f.starts_with('=') => Some(f.clone()),
                    _ => None,
                });
            amounts.insert(
                m.key.clone(),
                AmountCell {
                    row_index,
                    column_index,
                    value: amount(row.get(column_index)),
                    is_formula: formula.is_some(),
                    formula,
                },
            );
        }
        // JS objects list array-index keys (such as Excel serial headers) first.
        amounts.sort_by(|a, _, b, _| crate::js_key_rank(a).cmp(&crate::js_key_rank(b)));
        if trimmed.is_empty() && amounts.values().all(|a| a.value.is_none()) {
            continue;
        }
        let parsed = ExpenseRow {
            row_index,
            source: label(row.first()),
            day: amount(row.get(1)),
            label_trimmed: trimmed.into(),
            label: raw_label,
            kind,
            amounts,
        };
        if kind == RowKind::Balance {
            snapshot.balance_row = Some(parsed);
        } else {
            snapshot.rows.push(parsed);
        }
    }
    snapshot
}
