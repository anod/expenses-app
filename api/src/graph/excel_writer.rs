//! Excel backup writer, a port of the former Node API's `graph/excelWriter.ts`.
//!
//! The database state is rendered into two grids (the anchor-period sheet and the flat `StateRaw`
//! tables) that are written into the workbook with Graph range PATCH calls. The JS semantics the
//! Node renderer relies on (`Number#toFixed`, `localeCompare`, UTF-16 string comparison, `Date`
//! overflow) are reproduced explicitly so both implementations produce identical cells.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::clock::{iso_millis, Clock};
use crate::core_bridge;
use crate::error::ApiError;
use crate::graph::client::GraphClient;
use crate::graph::reader::worksheet_path;
use crate::graph::resolver::{DriveItemRef, WorkbookResolver};
use crate::jscollate::locale_compare;
use crate::jsfmt::number_to_string;
use crate::model::{Cadence, RecurringTemplate, StateSnapshot};
use crate::zod::{js_trim, string_to_number};

const COLUMN_LETTERS: &[u8; 26] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_LENGTHS: [f64; 12] = [
    31.0, 28.0, 31.0, 30.0, 31.0, 30.0, 31.0, 31.0, 30.0, 31.0, 30.0, 31.0,
];
const CARD_SPENT_LABEL: &str = "карта потрачено";
const CARD_BALANCE_LABEL: &str = "карта остаток";
const CARD_BILL_PREFIX: &str = "excel:l:cardbill:";
const DEFAULT_TARGET_SHEET: &str = "Snapshot";
const DEFAULT_RAW_SHEET: &str = "StateRaw";
const RAW_SHEET_WIDTH: usize = 8;

/// One worksheet cell. Graph accepts strings and numbers; non-finite numbers serialize as `null`.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Str(String),
    Num(f64),
}

impl Cell {
    fn text(value: impl Into<String>) -> Self {
        Cell::Str(value.into())
    }

    fn blank() -> Self {
        Cell::Str(String::new())
    }

    pub fn to_value(&self) -> Value {
        match self {
            Cell::Str(text) => Value::String(text.clone()),
            Cell::Num(number) => Value::from(*number),
        }
    }
}

pub type SheetGrid = Vec<Vec<Cell>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    #[default]
    Overwrite,
    New,
}

impl SyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMode::Overwrite => "overwrite",
            SyncMode::New => "new",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub mode: SyncMode,
    pub target_sheet: Option<String>,
    pub raw_sheet_name: Option<String>,
}

// ---------- JS-compatible helpers -------------------------------------------------------------

/// Converts a 0-based column index to an Excel letter (A, B, ..., Z, AA, ...).
pub fn col_letter(index: usize) -> String {
    let mut n = index as i64;
    let mut out = String::new();
    loop {
        out.insert(0, COLUMN_LETTERS[(n % 26) as usize] as char);
        n = n / 26 - 1;
        if n < 0 {
            break;
        }
    }
    out
}

/// The A1 address for a grid filled top-left at A1.
pub fn range_a1(rows: usize, cols: usize) -> String {
    format!("A1:{}{}", col_letter(cols.saturating_sub(1)), rows)
}

fn split_numbers(iso: &str) -> Vec<f64> {
    iso.split('-').map(string_to_number).collect()
}

fn pad_start2(text: &str) -> String {
    format!("{text:0>2}")
}

fn month_short(month: f64) -> &'static str {
    let index = month - 1.0;
    if index.fract() == 0.0 && (0.0..12.0).contains(&index) {
        MONTH_SHORT[index as usize]
    } else {
        "undefined"
    }
}

/// Formats `YYYY-MM-DD` as `DD-Mon-YY`, with JS' `undefined` text for missing or invalid parts.
pub fn format_anchor_header(iso: &str) -> String {
    let parts = split_numbers(iso);
    let day = parts
        .get(2)
        .map_or_else(|| "undefined".to_string(), |d| number_to_string(*d));
    let month = parts.get(1).map_or("undefined", |m| month_short(*m));
    let year = number_to_string(parts[0]);
    let year_chars: Vec<char> = year.chars().collect();
    let year_tail: String = year_chars[year_chars.len().saturating_sub(2)..]
        .iter()
        .collect();
    format!("{}-{}-{}", pad_start2(&day), month, year_tail)
}

fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if b < a {
        b
    } else {
        a
    }
}

fn is_leap_year(year: f64) -> bool {
    year.rem_euclid(4.0) == 0.0 && (year.rem_euclid(100.0) != 0.0 || year.rem_euclid(400.0) == 0.0)
}

/// `new Date(year, month, 0).getDate()`: the length of the 1-based `month` of `year`, with the
/// two-digit-year (0..=99 means 1900..=1999) and overflow rules of the JS `Date` constructor.
fn days_in_month_js(year: f64, month: f64) -> f64 {
    if !year.is_finite() || !month.is_finite() {
        return f64::NAN;
    }
    let y = year.trunc();
    let m = month.trunc();
    if y.abs() > 275_760.0 || m.abs() > 1.0e9 {
        return f64::NAN;
    }
    let full_year = if (0.0..=99.0).contains(&y) {
        1900.0 + y
    } else {
        y
    };
    let target = full_year * 12.0 + m - 1.0;
    let target_year = (target / 12.0).floor();
    let target_month = target.rem_euclid(12.0) as usize;
    if target_month == 1 && is_leap_year(target_year) {
        29.0
    } else {
        MONTH_LENGTHS[target_month]
    }
}

/// Adds `months` calendar months to the `YYYY-MM-DD` text `iso`, clamping the day.
pub fn add_months_iso(iso: &str, months: i64) -> String {
    let parts = split_numbers(iso);
    let mut year = parts[0];
    let day = parts.get(2).copied().unwrap_or(f64::NAN);
    let mut month = parts.get(1).copied().unwrap_or(f64::NAN) + months as f64;
    if month > 12.0 {
        let steps = ((month - 12.0) / 12.0).ceil();
        month -= 12.0 * steps;
        year += steps;
    }
    if month < 1.0 {
        let steps = ((1.0 - month) / 12.0).ceil();
        month += 12.0 * steps;
        year -= steps;
    }
    let day = js_min(day, days_in_month_js(year, month));
    format!(
        "{}-{}-{}",
        number_to_string(year),
        pad_start2(&number_to_string(month)),
        pad_start2(&number_to_string(day))
    )
}

/// `Number(x.toFixed(2))`: `toFixed` rounds the exact binary value half up (on the absolute value),
/// which only differs from correct rounding for exact ties such as `0.125`.
pub fn round2(x: f64) -> f64 {
    if !x.is_finite() || x.abs() >= 1e21 {
        return x;
    }
    let magnitude = x.abs();
    let eighths = magnitude * 8.0;
    let text = if eighths.fract() == 0.0 && (eighths as u128) % 2 == 1 {
        let tie = (25 * (eighths as u128) + 1) / 2;
        format!("{}.{:02}", tie / 100, tie % 100)
    } else {
        format!("{magnitude:.2}")
    };
    let rounded: f64 = text.parse().unwrap_or(magnitude);
    if x.is_sign_negative() && rounded != 0.0 {
        -rounded
    } else {
        rounded
    }
}

fn js_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `date > prev && date <= anchor` on plain JS strings.
fn in_period(date: &str, prev_anchor: &str, anchor: &str) -> bool {
    js_cmp(date, prev_anchor) == Ordering::Greater && js_cmp(date, anchor) != Ordering::Greater
}

fn period_of(date: &str, anchors: &[String]) -> Option<usize> {
    (0..anchors.len().saturating_sub(1)).find(|&i| in_period(date, &anchors[i], &anchors[i + 1]))
}

/// `String(value).slice(-2)` on UTF-16 code units.
fn last_two_units(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[units.len().saturating_sub(2)..])
}

/// `/^excel:l:cardbill:([^:]+):/` capture group.
fn card_bill_source(id: &str) -> Option<&str> {
    let rest = id.strip_prefix(CARD_BILL_PREFIX)?;
    let end = rest.find(':')?;
    (end > 0).then(|| &rest[..end])
}

/// A stable merge sort that, unlike `slice::sort_by`, tolerates inconsistent comparators.
fn stable_sort<T>(items: Vec<T>, cmp: &mut impl FnMut(&T, &T) -> Ordering) -> Vec<T> {
    if items.len() <= 1 {
        return items;
    }
    let mut left = items;
    let right = left.split_off(left.len() / 2);
    let left = stable_sort(left, cmp);
    let right = stable_sort(right, cmp);
    let mut merged = Vec::with_capacity(left.len() + right.len());
    let mut left = left.into_iter().peekable();
    let mut right = right.into_iter().peekable();
    loop {
        let take_right = match (left.peek(), right.peek()) {
            (Some(l), Some(r)) => Some(cmp(r, l) == Ordering::Less),
            (Some(_), None) => Some(false),
            (None, Some(_)) => Some(true),
            (None, None) => None,
        };
        match take_right {
            Some(true) => merged.extend(right.next()),
            Some(false) => merged.extend(left.next()),
            None => break,
        }
    }
    merged
}

// ---------- Anchor sheet renderer -------------------------------------------------------------

struct AnchorRow {
    source: String,
    label: String,
    day: Option<f64>,
    /// One value per anchor column (the last column never receives a value).
    values: Vec<Option<f64>>,
}

struct RowTable {
    rows: Vec<AnchorRow>,
    index: HashMap<String, usize>,
    width: usize,
}

impl RowTable {
    fn new(width: usize) -> Self {
        RowTable {
            rows: Vec::new(),
            index: HashMap::new(),
            width,
        }
    }

    /// Rows are keyed by `source|label|day`; equal keys share one row.
    fn ensure(&mut self, source: &str, label: &str, day: Option<f64>) -> usize {
        let key = format!(
            "{source}|{label}|{}",
            day.map(number_to_string).unwrap_or_default()
        );
        if let Some(&existing) = self.index.get(&key) {
            return existing;
        }
        let position = self.rows.len();
        self.rows.push(AnchorRow {
            source: source.to_string(),
            label: label.to_string(),
            day,
            values: vec![None; self.width],
        });
        self.index.insert(key, position);
        position
    }

    fn add(&mut self, row: usize, period: usize, value: f64) {
        let slot = &mut self.rows[row].values[period];
        *slot = Some(slot.unwrap_or(0.0) + value);
    }
}

/// The anchor dates: the `asOf` snapshot followed by one anchor per horizon month.
pub fn compute_anchors(state: &StateSnapshot) -> Vec<String> {
    let as_of = state.account.as_of.as_str();
    let horizon = state.settings.horizon_months.max(1);
    let mut anchors = vec![as_of.to_string()];
    for months in 1..=horizon {
        anchors.push(add_months_iso(as_of, months));
    }
    anchors
}

fn compare_rows(a: &AnchorRow, b: &AnchorRow) -> Ordering {
    let book = |row: &AnchorRow| {
        u8::from(row.label != CARD_SPENT_LABEL && row.label != CARD_BALANCE_LABEL)
    };
    let (a_book, b_book) = (book(a), book(b));
    if a_book != b_book {
        return a_book.cmp(&b_book);
    }
    if a.source != b.source {
        return locale_compare(&a.source, &b.source);
    }
    locale_compare(&a.label, &b.label)
}

/// Builds the anchor-column layout: Excel-style rows with per-period values.
pub fn render_anchor_sheet(state: &StateSnapshot) -> Result<SheetGrid, ApiError> {
    let anchors = compute_anchors(state);
    let width = anchors.len();
    let mut table = RowTable::new(width);

    let recurring_by_id: HashMap<&str, &RecurringTemplate> = state
        .recurring
        .iter()
        .map(|template| (template.id.as_str(), template))
        .collect();
    let templates = serde_json::to_value(&state.recurring)
        .map_err(|err| ApiError::Internal(err.to_string()))?;
    let occurrences =
        core_bridge::generate_virtual_occurrences(templates, &anchors[0], &anchors[width - 1])
            .map_err(ApiError::Internal)?;
    for entry in occurrences
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let recurring_id = entry
            .get("recurringId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if recurring_id.is_empty() {
            continue;
        }
        let Some(template) = recurring_by_id.get(recurring_id) else {
            continue;
        };
        let (source, label) = core_bridge::parse_description(&template.description);
        let day = match &template.cadence {
            Cadence::Monthly { day, .. } => Some(*day as f64),
            _ => None,
        };
        let row = table.ensure(&source, &label, day);
        let date = entry
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(period) = period_of(date, &anchors) {
            let amount = entry.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
            table.add(row, period, amount);
        }
    }

    for entry in &state.ledger {
        if entry.status == "cleared" {
            continue;
        }
        let day = string_to_number(&last_two_units(&entry.date));
        let mut day = (!day.is_nan()).then_some(day);
        let (source, label) = match card_bill_source(&entry.id) {
            Some(card) => {
                day = None;
                (card.to_string(), CARD_SPENT_LABEL.to_string())
            }
            None => core_bridge::parse_description(&entry.description),
        };
        let row = table.ensure(&source, &label, day);
        if let Some(period) = period_of(&entry.date, &anchors) {
            table.add(row, period, entry.amount);
        }
    }

    // Column i shows the projected balance at anchor i: the previous balance plus the previous
    // column's sum.
    let mut balances = vec![state.account.bank_balance];
    for column in 1..width {
        let mut delta = 0.0;
        for row in &table.rows {
            delta += row.values[column - 1].unwrap_or(0.0);
        }
        balances.push(balances[column - 1] + delta);
    }

    for card in &state.cards {
        table.ensure(&card.id, CARD_BALANCE_LABEL, None);
    }

    let mut header = vec![
        Cell::text("source"),
        Cell::text("day"),
        Cell::text("description"),
    ];
    header.extend(
        anchors
            .iter()
            .map(|anchor| Cell::text(format_anchor_header(anchor))),
    );
    let mut balance_row = vec![Cell::blank(), Cell::blank(), Cell::text("счет")];
    balance_row.extend(balances.iter().map(|balance| Cell::Num(round2(*balance))));

    let rows = stable_sort(table.rows, &mut |a, b| compare_rows(a, b));
    let mut grid = vec![header, balance_row];
    for row in rows {
        let mut cells = vec![
            Cell::Str(row.source),
            row.day.map_or_else(Cell::blank, Cell::Num),
            Cell::Str(row.label),
        ];
        cells.extend(row.values.iter().map(|value| match value {
            None => Cell::blank(),
            Some(value) => Cell::Num(round2(*value)),
        }));
        grid.push(cells);
    }
    Ok(grid)
}

// ---------- StateRaw sheet renderer -----------------------------------------------------------

fn padded(mut cells: Vec<Cell>) -> Vec<Cell> {
    while cells.len() < RAW_SHEET_WIDTH {
        cells.push(Cell::blank());
    }
    cells
}

fn texts(items: &[&str]) -> Vec<Cell> {
    items.iter().map(|item| Cell::text(*item)).collect()
}

/// Builds the flat-tables sheet with every domain table, sections separated by blank rows.
pub fn render_state_raw_sheet(state: &StateSnapshot) -> SheetGrid {
    let mut out: SheetGrid = Vec::new();

    out.push(padded(texts(&["# account"])));
    out.push(padded(texts(&["bankBalance", "asOf"])));
    out.push(padded(vec![
        Cell::Num(state.account.bank_balance),
        Cell::text(&state.account.as_of),
    ]));
    out.push(padded(Vec::new()));

    out.push(padded(texts(&["# cards"])));
    out.push(padded(texts(&[
        "id",
        "name",
        "currentDebit",
        "asOf",
        "billingDayOfMonth",
        "mode",
    ])));
    for card in &state.cards {
        out.push(padded(vec![
            Cell::text(&card.id),
            Cell::text(&card.name),
            Cell::Num(card.current_debit),
            Cell::text(&card.as_of),
            Cell::Num(card.billing_day_of_month as f64),
            Cell::text(card.mode.as_deref().unwrap_or("credit")),
        ]));
    }
    out.push(padded(Vec::new()));

    out.push(padded(texts(&["# pots"])));
    out.push(padded(texts(&["id", "name", "balance", "asOf"])));
    for pot in &state.pots {
        out.push(padded(vec![
            Cell::text(&pot.id),
            Cell::text(&pot.name),
            Cell::Num(pot.balance),
            Cell::text(&pot.as_of),
        ]));
    }
    out.push(padded(Vec::new()));

    out.push(padded(texts(&["# recurring"])));
    out.push(padded(texts(&[
        "id",
        "description",
        "amount",
        "channel",
        "day",
        "monthEndPolicy",
        "startDate",
        "endDate",
    ])));
    let mut non_monthly_skipped = 0usize;
    for template in &state.recurring {
        let Cadence::Monthly {
            day,
            month_end_policy,
        } = &template.cadence
        else {
            non_monthly_skipped += 1;
            continue;
        };
        out.push(padded(vec![
            Cell::text(&template.id),
            Cell::text(&template.description),
            Cell::Num(template.amount),
            Cell::text(&template.channel),
            Cell::Num(*day as f64),
            Cell::text(month_end_policy),
            Cell::text(&template.start_date),
            Cell::text(template.end_date.as_deref().unwrap_or_default()),
        ]));
    }
    if non_monthly_skipped > 0 {
        out.push(padded(vec![Cell::text(format!(
            "# warning: {non_monthly_skipped} non-monthly templates excluded — not round-trippable in current Excel format"
        ))]));
    }
    out.push(padded(Vec::new()));

    out.push(padded(texts(&["# ledger"])));
    out.push(padded(texts(&[
        "id",
        "date",
        "description",
        "amount",
        "channel",
        "status",
        "recurringId",
        "occurrenceKey",
    ])));
    for entry in &state.ledger {
        out.push(padded(vec![
            Cell::text(&entry.id),
            Cell::text(&entry.date),
            Cell::text(&entry.description),
            Cell::Num(entry.amount),
            Cell::text(&entry.channel),
            Cell::text(&entry.status),
            Cell::text(entry.recurring_id.as_deref().unwrap_or_default()),
            Cell::text(entry.occurrence_key.as_deref().unwrap_or_default()),
        ]));
    }
    out.push(padded(Vec::new()));

    out.push(padded(texts(&["# settings"])));
    out.push(padded(texts(&[
        "threshold",
        "horizonMonths",
        "currency",
        "timezone",
    ])));
    out.push(padded(vec![
        Cell::Num(state.settings.threshold),
        Cell::Num(state.settings.horizon_months as f64),
        Cell::text(&state.settings.currency),
        Cell::text(&state.settings.timezone),
    ]));

    out
}

// ---------- Writer service --------------------------------------------------------------------

fn sheet_name_or(candidate: Option<&str>, default: &str) -> String {
    candidate
        .map(js_trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(default)
        .to_string()
}

/// The names in a `GET …/worksheets?$select=id,name` response, failing with the TypeError text the
/// Node implementation produces for shapes it cannot iterate.
fn sheet_names_of(response: &Value) -> Result<HashSet<String>, ApiError> {
    let value = match response {
        Value::Null => {
            return Err(ApiError::Internal(
                "Cannot read properties of null (reading 'value')".to_string(),
            ))
        }
        Value::Object(map) => map.get("value"),
        _ => None,
    };
    let items = match value {
        None | Some(Value::Null) => return Ok(HashSet::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(ApiError::Internal(
                "sheets.map is not a function".to_string(),
            ))
        }
    };
    let mut names = HashSet::new();
    for item in items {
        match item {
            Value::Null => {
                return Err(ApiError::Internal(
                    "Cannot read properties of null (reading 'name')".to_string(),
                ))
            }
            Value::Object(map) => {
                if let Some(Value::String(name)) = map.get("name") {
                    names.insert(name.clone());
                }
            }
            _ => {}
        }
    }
    Ok(names)
}

pub struct ExcelWriter {
    client: Arc<GraphClient>,
    resolver: Arc<WorkbookResolver>,
    clock: Clock,
}

impl ExcelWriter {
    pub fn new(client: Arc<GraphClient>, resolver: Arc<WorkbookResolver>, clock: Clock) -> Self {
        ExcelWriter {
            client,
            resolver,
            clock,
        }
    }

    pub fn writes_enabled(&self) -> bool {
        self.client.writes_enabled()
    }

    /// Renders `state` and writes it into the target and raw sheets of the workbook.
    pub async fn sync(
        &self,
        state: &StateSnapshot,
        access_token: &str,
        options: &SyncOptions,
    ) -> Result<Value, ApiError> {
        let target_sheet = sheet_name_or(options.target_sheet.as_deref(), DEFAULT_TARGET_SHEET);
        let raw_sheet = sheet_name_or(options.raw_sheet_name.as_deref(), DEFAULT_RAW_SHEET);
        let mode = options.mode;

        let reference = self.resolver.resolve(access_token).await?;
        let mut sheet_names = self.list_sheets(&reference, access_token).await?;

        let final_target = if mode == SyncMode::New && sheet_names.contains(&target_sheet) {
            self.unique_name(&target_sheet, &sheet_names)
        } else {
            target_sheet
        };

        for name in [&final_target, &raw_sheet] {
            if sheet_names.contains(name) {
                self.clear_sheet(&reference, access_token, name).await?;
            } else {
                self.add_sheet(&reference, access_token, name).await?;
                sheet_names.insert(name.clone());
            }
        }

        let anchor_grid = render_anchor_sheet(state)?;
        let raw_grid = render_state_raw_sheet(state);

        self.write_grid(&reference, access_token, &final_target, &anchor_grid)
            .await?;
        self.write_grid(&reference, access_token, &raw_sheet, &raw_grid)
            .await?;

        let mut result = Map::new();
        if let Some(name) = &reference.name {
            result.insert("workbook".to_string(), Value::String(name.clone()));
        }
        result.insert("targetSheet".to_string(), Value::String(final_target));
        result.insert("rawSheet".to_string(), Value::String(raw_sheet));
        result.insert("mode".to_string(), json!(mode.as_str()));
        result.insert("anchorRows".to_string(), json!(anchor_grid.len()));
        result.insert(
            "anchorCols".to_string(),
            json!(anchor_grid.first().map_or(0, Vec::len)),
        );
        result.insert("rawRows".to_string(), json!(raw_grid.len()));
        result.insert(
            "syncedAt".to_string(),
            Value::String(iso_millis((self.clock)())),
        );
        Ok(Value::Object(result))
    }

    fn unique_name(&self, base: &str, taken: &HashSet<String>) -> String {
        let stamp: String = iso_millis((self.clock)())
            .replace([':', '.'], "-")
            .chars()
            .take(19)
            .collect();
        let mut name = format!("{base}-{stamp}");
        let mut counter = 2;
        while taken.contains(&name) {
            name = format!("{base}-{stamp}-{counter}");
            counter += 1;
        }
        name
    }

    async fn list_sheets(
        &self,
        reference: &DriveItemRef,
        access_token: &str,
    ) -> Result<HashSet<String>, ApiError> {
        let path = format!(
            "/drives/{}/items/{}/workbook/worksheets?$select=id,name",
            reference.drive_id, reference.item_id
        );
        let response = self.client.get(access_token, &path).await?;
        sheet_names_of(&response)
    }

    async fn add_sheet(
        &self,
        reference: &DriveItemRef,
        access_token: &str,
        name: &str,
    ) -> Result<(), ApiError> {
        let path = format!(
            "/drives/{}/items/{}/workbook/worksheets/add",
            reference.drive_id, reference.item_id
        );
        self.client
            .post(access_token, &path, &json!({ "name": name }))
            .await?;
        Ok(())
    }

    /// Clearing a sheet without a used range fails with 400 (or 404); that is not an error.
    async fn clear_sheet(
        &self,
        reference: &DriveItemRef,
        access_token: &str,
        name: &str,
    ) -> Result<(), ApiError> {
        let path = format!("{}/usedRange/clear", worksheet_path(reference, name));
        match self
            .client
            .post(access_token, &path, &json!({ "applyTo": "all" }))
            .await
        {
            Ok(_) => Ok(()),
            Err(ApiError::Graph(err)) if err.status == 400 || err.status == 404 => Ok(()),
            Err(err) => Err(err),
        }
    }

    async fn write_grid(
        &self,
        reference: &DriveItemRef,
        access_token: &str,
        name: &str,
        grid: &SheetGrid,
    ) -> Result<(), ApiError> {
        let Some(first) = grid.first() else {
            return Ok(());
        };
        let address = range_a1(grid.len(), first.len());
        let path = format!(
            "{}/range(address='{}')",
            worksheet_path(reference, name),
            address
        );
        let values: Vec<Value> = grid
            .iter()
            .map(|row| Value::Array(row.iter().map(Cell::to_value).collect()))
            .collect();
        self.client
            .patch(access_token, &path, &json!({ "values": values }))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::graph::client::GraphClientOptions;
    use crate::graph::resolver::SharingUrl;
    use crate::jsfmt;
    use crate::model::{Account, CreditCard, LedgerEntry, SavingsPot, Settings};
    use crate::testkit::{MockResponse, MockServer, Recorded};
    use chrono::{TimeZone, Utc};
    use std::time::Duration;

    const WORKSHEETS: &str = "/drives/fixture-drive/items/fixture-item/workbook/worksheets";

    fn txt(value: &str) -> Cell {
        Cell::Str(value.to_string())
    }

    fn num(value: f64) -> Cell {
        Cell::Num(value)
    }

    fn template(
        id: &str,
        description: &str,
        amount: f64,
        channel: &str,
        cadence: Cadence,
        start_date: &str,
    ) -> RecurringTemplate {
        RecurringTemplate {
            id: id.to_string(),
            description: description.to_string(),
            amount,
            channel: channel.to_string(),
            cadence,
            start_date: start_date.to_string(),
            end_date: None,
            full_price: None,
            skips: Vec::new(),
        }
    }

    fn monthly(
        id: &str,
        description: &str,
        amount: f64,
        day: i64,
        start_date: &str,
    ) -> RecurringTemplate {
        template(
            id,
            description,
            amount,
            "bank",
            Cadence::Monthly {
                day,
                month_end_policy: "clamp".to_string(),
            },
            start_date,
        )
    }

    fn entry(id: &str, description: &str, amount: f64, date: &str, status: &str) -> LedgerEntry {
        LedgerEntry {
            id: id.to_string(),
            description: description.to_string(),
            amount,
            channel: "bank".to_string(),
            date: date.to_string(),
            status: status.to_string(),
            recurring_id: None,
            occurrence_key: None,
        }
    }

    fn card(id: &str, name: &str, current_debit: f64, mode: Option<&str>) -> CreditCard {
        CreditCard {
            id: id.to_string(),
            name: name.to_string(),
            current_debit,
            as_of: "2026-05-10".to_string(),
            billing_day_of_month: 2,
            excel_owned: false,
            mode: mode.map(str::to_string),
        }
    }

    fn bare_state(bank_balance: f64, horizon_months: i64) -> StateSnapshot {
        StateSnapshot {
            account: Account {
                bank_balance,
                as_of: "2026-05-10".to_string(),
            },
            cards: Vec::new(),
            pots: Vec::new(),
            recurring: Vec::new(),
            ledger: Vec::new(),
            settings: Settings {
                threshold: 2000.0,
                horizon_months,
                currency: "ILS".to_string(),
                timezone: "Asia/Jerusalem".to_string(),
                ..Settings::defaults()
            },
        }
    }

    fn base_state() -> StateSnapshot {
        let mut state = bare_state(29900.0, 3);
        state.cards = vec![card("cal", "Cal", 11000.0, None)];
        state.recurring = vec![
            monthly("excel:r:_:zp:1", "зп", 26000.0, 1, "2026-05-01"),
            monthly(
                "excel:r:_:mortgage:10",
                "машканта",
                -11000.0,
                10,
                "2026-05-10",
            ),
        ];
        state.ledger = vec![
            entry(
                "excel:l:cardbill:cal:2026-05",
                "Cal bill",
                -11000.0,
                "2026-06-02",
                "pending",
            ),
            entry(
                "excel:l:cal:cal-debt:2026-06",
                "[cal] cal debt",
                -1036.0,
                "2026-07-02",
                "pending",
            ),
        ];
        state
    }

    fn find_row<'a>(grid: &'a SheetGrid, label: &str) -> Option<&'a Vec<Cell>> {
        grid.iter().find(|row| row.get(2) == Some(&txt(label)))
    }

    #[test]
    fn column_letters_and_ranges() {
        assert_eq!(col_letter(0), "A");
        assert_eq!(col_letter(25), "Z");
        assert_eq!(col_letter(26), "AA");
        assert_eq!(col_letter(27), "AB");
        assert_eq!(col_letter(701), "ZZ");
        assert_eq!(col_letter(702), "AAA");
        assert_eq!(range_a1(1, 1), "A1:A1");
        assert_eq!(range_a1(3, 5), "A1:E3");
        assert_eq!(range_a1(10, 27), "A1:AA10");
    }

    #[test]
    fn add_months_clamps_and_rolls_the_year() {
        assert_eq!(add_months_iso("2026-05-10", 1), "2026-06-10");
        assert_eq!(add_months_iso("2026-12-10", 1), "2027-01-10");
        assert_eq!(add_months_iso("2026-01-31", 1), "2026-02-28");
        assert_eq!(add_months_iso("2024-01-31", 1), "2024-02-29");
        assert_eq!(add_months_iso("2026-11-30", 3), "2027-02-28");
        assert_eq!(add_months_iso("2026-05-10", -5), "2025-12-10");
        // Malformed dates follow the JS Date overflow rules instead of failing.
        assert_eq!(add_months_iso("2026-13-45", 1), "2027-02-28");
        assert_eq!(add_months_iso("0000-00-00", 1), "0-01-00");
        assert_eq!(add_months_iso("2026", 1), "2026-NaN-NaN");
    }

    #[test]
    fn anchor_headers_follow_the_sheet_style() {
        assert_eq!(format_anchor_header("2026-05-10"), "10-May-26");
        assert_eq!(format_anchor_header("2027-01-01"), "01-Jan-27");
        assert_eq!(format_anchor_header("2026-13-45"), "45-undefined-26");
        assert_eq!(format_anchor_header("0000-00-00"), "00-undefined-0");
        assert_eq!(format_anchor_header("2026"), "undefined-undefined-26");
    }

    #[test]
    fn to_fixed_rounding_matches_javascript() {
        let cases = [
            (0.125, 0.13),
            (0.375, 0.38),
            (-0.125, -0.13),
            (1.005, 1.0),
            (2.675, 2.67),
            (0.005, 0.01),
            (29900.0, 29900.0),
            (-11000.0, -11000.0),
            (1e21, 1e21),
        ];
        for (input, expected) in cases {
            assert_eq!(round2(input), expected, "round2({input})");
        }
        let negative_zero = round2(-0.004);
        assert_eq!(negative_zero, 0.0);
        assert!(negative_zero.is_sign_positive());
        assert!(round2(f64::NAN).is_nan());
    }

    #[test]
    fn descriptions_split_into_source_and_label() {
        let parse = |text: &str| core_bridge::parse_description(text);
        assert_eq!(
            parse("[cal] арнона"),
            ("cal".to_string(), "арнона".to_string())
        );
        assert_eq!(parse("songsterr"), (String::new(), "songsterr".to_string()));
        assert_eq!(parse("[cal]X"), (String::new(), "[cal]X".to_string()));
        assert_eq!(
            parse("[cal]   арнона"),
            ("cal".to_string(), "арнона".to_string())
        );
    }

    #[test]
    fn card_bill_ids_expose_the_card() {
        assert_eq!(
            card_bill_source("excel:l:cardbill:cal:2026-05"),
            Some("cal")
        );
        assert_eq!(card_bill_source("excel:l:cardbill::2026-05"), None);
        assert_eq!(card_bill_source("excel:l:cardbill:cal"), None);
        assert_eq!(card_bill_source("excel:l:cal:cal-debt:2026-06"), None);
    }

    #[test]
    fn anchors_follow_the_horizon() {
        assert_eq!(
            compute_anchors(&base_state()),
            ["2026-05-10", "2026-06-10", "2026-07-10", "2026-08-10"]
        );
        assert_eq!(
            compute_anchors(&bare_state(0.0, 0)),
            ["2026-05-10", "2026-06-10"]
        );
    }

    #[test]
    fn anchor_sheet_matches_the_node_layout() {
        let grid = render_anchor_sheet(&base_state()).unwrap();
        assert_eq!(
            grid[0],
            vec![
                txt("source"),
                txt("day"),
                txt("description"),
                txt("10-May-26"),
                txt("10-Jun-26"),
                txt("10-Jul-26"),
                txt("10-Aug-26"),
            ]
        );
        assert_eq!(
            grid[1],
            vec![
                txt(""),
                txt(""),
                txt("счет"),
                num(29900.0),
                num(33900.0),
                num(47864.0),
                num(62864.0),
            ]
        );
        let expected_rows = vec![
            vec![
                txt("cal"),
                txt(""),
                txt("карта остаток"),
                txt(""),
                txt(""),
                txt(""),
                txt(""),
            ],
            vec![
                txt("cal"),
                txt(""),
                txt("карта потрачено"),
                num(-11000.0),
                txt(""),
                txt(""),
                txt(""),
            ],
            vec![
                txt(""),
                num(1.0),
                txt("зп"),
                num(26000.0),
                num(26000.0),
                num(26000.0),
                txt(""),
            ],
            vec![
                txt(""),
                num(10.0),
                txt("машканта"),
                num(-11000.0),
                num(-11000.0),
                num(-11000.0),
                txt(""),
            ],
            vec![
                txt("cal"),
                num(2.0),
                txt("cal debt"),
                txt(""),
                num(-1036.0),
                txt(""),
                txt(""),
            ],
        ];
        assert_eq!(&grid[2..], expected_rows.as_slice());
    }

    #[test]
    fn monthly_prediction_rows_use_the_card_source() {
        let mut state = base_state();
        state.recurring.push(template(
            "pred",
            "[cal] супер",
            -1120.0,
            "cc:cal",
            Cadence::MonthlyPrediction,
            "2026-06-10",
        ));
        let grid = render_anchor_sheet(&state).unwrap();
        let row = find_row(&grid, "супер").expect("prediction row");
        assert_eq!(row[0], txt("cal"));
        assert_eq!(row[1], txt(""));
        assert_eq!(
            &row[3..],
            &[num(-1120.0), num(-1120.0), num(-1120.0), txt("")]
        );
    }

    #[test]
    fn skipped_occurrences_leave_their_period_empty() {
        let mut state = bare_state(0.0, 3);
        let mut water = template(
            "water",
            "[cal] вода",
            -132.0,
            "cc:cal",
            Cadence::Monthly {
                day: 28,
                month_end_policy: "clamp".to_string(),
            },
            "2026-05-28",
        );
        water.end_date = Some("2026-08-28".to_string());
        water.skips = vec!["2026-06-28".to_string()];
        state.recurring = vec![water];
        let grid = render_anchor_sheet(&state).unwrap();
        let row = find_row(&grid, "вода").expect("water row");
        assert_eq!(&row[3..], &[num(-132.0), txt(""), num(-132.0), txt("")]);
    }

    #[test]
    fn weekly_templates_sum_every_occurrence_in_a_period() {
        let mut state = bare_state(0.0, 3);
        state.recurring = vec![template(
            "psych",
            "[cal] психолог",
            -200.0,
            "cc:cal",
            Cadence::Weekly { day_of_week: 5 },
            "2026-05-15",
        )];
        let grid = render_anchor_sheet(&state).unwrap();
        let row = find_row(&grid, "психолог").expect("weekly row");
        assert_eq!(row[0], txt("cal"));
        assert_eq!(row[1], txt(""));
        assert_eq!(
            &row[3..],
            &[num(-800.0), num(-1000.0), num(-800.0), txt("")]
        );
    }

    #[test]
    fn balances_carry_forward_between_anchors() {
        let mut state = bare_state(1000.0, 2);
        state.settings.threshold = 0.0;
        state.ledger = vec![entry("l-x", "x", -100.0, "2026-06-01", "pending")];
        let grid = render_anchor_sheet(&state).unwrap();
        assert_eq!(&grid[1][3..], &[num(1000.0), num(900.0), num(900.0)]);
    }

    #[test]
    fn cleared_ledger_entries_are_not_exported() {
        let mut state = bare_state(0.0, 2);
        state.ledger = vec![entry(
            "l-1",
            "[cal] арнона",
            -697.0,
            "2026-06-04",
            "cleared",
        )];
        let grid = render_anchor_sheet(&state).unwrap();
        assert!(find_row(&grid, "арнона").is_none());
        assert_eq!(grid.len(), 2);
    }

    #[test]
    fn occurrences_outside_every_period_still_create_their_row() {
        // The mortgage template occurs exactly on the first anchor, which no period contains.
        let mut state = bare_state(0.0, 1);
        state.recurring = vec![monthly("m", "машканта", -11000.0, 10, "2026-05-10")];
        let grid = render_anchor_sheet(&state).unwrap();
        let row = find_row(&grid, "машканта").expect("mortgage row");
        assert_eq!(&row[3..], &[num(-11000.0), txt("")]);

        let mut state = bare_state(0.0, 1);
        state.recurring = vec![monthly("late", "late", -5.0, 10, "2026-05-10")];
        state.recurring[0].end_date = Some("2026-05-10".to_string());
        let grid = render_anchor_sheet(&state).unwrap();
        let row = find_row(&grid, "late").expect("row for the occurrence on the first anchor");
        assert_eq!(&row[3..], &[txt(""), txt("")]);
    }

    #[test]
    fn raw_sheet_lists_every_section_in_a_rectangle() {
        let mut state = base_state();
        state.pots = vec![SavingsPot {
            id: "p1".to_string(),
            name: "Pot".to_string(),
            balance: 101.25,
            as_of: "2026-05-10".to_string(),
        }];
        let grid = render_state_raw_sheet(&state);
        let firsts: Vec<&Cell> = grid.iter().map(|row| &row[0]).collect();
        for marker in [
            "# account",
            "# cards",
            "# pots",
            "# recurring",
            "# ledger",
            "# settings",
        ] {
            assert!(firsts.contains(&&txt(marker)), "missing {marker}");
        }
        assert!(grid.iter().all(|row| row.len() == RAW_SHEET_WIDTH));
        assert_eq!(grid.len(), 25);
        let pot = grid
            .iter()
            .find(|row| row[0] == txt("p1"))
            .expect("pot row");
        assert_eq!(
            &pot[..4],
            &[txt("p1"), txt("Pot"), num(101.25), txt("2026-05-10")]
        );
        let mortgage = grid
            .iter()
            .find(|row| row[0] == txt("excel:r:_:mortgage:10"))
            .expect("recurring row");
        assert_eq!(
            &mortgage[2..],
            &[
                num(-11000.0),
                txt("bank"),
                num(10.0),
                txt("clamp"),
                txt("2026-05-10"),
                txt(""),
            ]
        );
        let settings = grid.last().unwrap();
        assert_eq!(
            &settings[..4],
            &[num(2000.0), num(3.0), txt("ILS"), txt("Asia/Jerusalem")]
        );
    }

    #[test]
    fn raw_sheet_warns_about_non_monthly_templates() {
        let mut state = bare_state(0.0, 1);
        state.recurring = vec![template(
            "pred",
            "supermarket prediction",
            -1500.0,
            "bank",
            Cadence::MonthlyPrediction,
            "2026-05-01",
        )];
        let grid = render_state_raw_sheet(&state);
        assert!(grid.iter().any(|row| matches!(
            &row[0],
            Cell::Str(text) if text.contains("non-monthly templates excluded")
        )));
        assert!(grid.iter().all(|row| row[0] != txt("pred")));
    }

    #[test]
    fn raw_sheet_includes_the_card_mode() {
        let mut state = bare_state(0.0, 1);
        state.cards = vec![card("cal", "Cal", 0.0, Some("debit"))];
        let grid = render_state_raw_sheet(&state);
        let header = grid
            .iter()
            .find(|row| {
                row[0] == txt("id") && row[1] == txt("name") && row[2] == txt("currentDebit")
            })
            .expect("card header");
        assert_eq!(header[5], txt("mode"));
        let row = grid
            .iter()
            .find(|row| row[0] == txt("cal") && row[1] == txt("Cal"))
            .expect("card row");
        assert_eq!(row[5], txt("debit"));

        state.cards[0].mode = None;
        let grid = render_state_raw_sheet(&state);
        let row = grid.iter().find(|row| row[0] == txt("cal")).unwrap();
        assert_eq!(row[5], txt("credit"));
    }

    #[test]
    fn sheet_names_tolerate_the_shapes_node_accepts() {
        let names = |value: Value| sheet_names_of(&value);
        assert_eq!(names(json!({})).unwrap(), HashSet::new());
        assert_eq!(names(json!({ "value": null })).unwrap(), HashSet::new());
        assert_eq!(names(json!("text")).unwrap(), HashSet::new());
        assert_eq!(names(json!([1, 2])).unwrap(), HashSet::new());
        let listed = names(json!({ "value": [{ "name": "A" }, { "name": 5 }, 7, { "id": "x" }] }));
        assert_eq!(listed.unwrap(), HashSet::from(["A".to_string()]));
    }

    #[test]
    fn sheet_names_fail_like_the_node_type_errors() {
        let message = |value: Value| match sheet_names_of(&value) {
            Err(ApiError::Internal(message)) => message,
            other => panic!("expected an internal error, got {other:?}"),
        };
        assert_eq!(
            message(Value::Null),
            "Cannot read properties of null (reading 'value')"
        );
        assert_eq!(
            message(json!({ "value": {} })),
            "sheets.map is not a function"
        );
        assert_eq!(
            message(json!({ "value": "" })),
            "sheets.map is not a function"
        );
        assert_eq!(
            message(json!({ "value": [null] })),
            "Cannot read properties of null (reading 'name')"
        );
    }

    #[test]
    fn sheet_names_are_trimmed_and_defaulted() {
        assert_eq!(sheet_name_or(None, "Snapshot"), "Snapshot");
        assert_eq!(sheet_name_or(Some(""), "Snapshot"), "Snapshot");
        assert_eq!(sheet_name_or(Some(" \t "), "Snapshot"), "Snapshot");
        assert_eq!(sheet_name_or(Some("  My Sheet "), "Snapshot"), "My Sheet");
    }

    #[test]
    fn stable_sort_keeps_equal_elements_in_order() {
        let items = vec![(2, 'a'), (1, 'b'), (2, 'c'), (1, 'd'), (0, 'e')];
        let sorted = stable_sort(items, &mut |a, b| a.0.cmp(&b.0));
        assert_eq!(
            sorted,
            vec![(0, 'e'), (1, 'b'), (1, 'd'), (2, 'a'), (2, 'c')]
        );
        let always_equal = stable_sort(vec![3, 1, 2], &mut |_, _| Ordering::Equal);
        assert_eq!(always_equal, vec![3, 1, 2]);
    }

    // ---- sync against a mock Graph ------------------------------------------------------------

    fn item() -> Value {
        json!({
            "id": "fixture-item",
            "name": "synthetic.xlsx",
            "parentReference": { "driveId": "fixture-drive" },
            "lastModifiedDateTime": "2026-01-02T03:04:05.000Z",
            "webUrl": "https://example.invalid/synthetic"
        })
    }

    fn graph_failure(status: u16) -> MockResponse {
        MockResponse::json(
            status,
            json!({ "error": { "code": "SyntheticGraphError", "message": "synthetic graph failure" } }),
        )
    }

    fn graph_script(
        sheets: &[&str],
        clear_status: u16,
    ) -> impl Fn(&Recorded) -> MockResponse + Send + Sync + 'static {
        let listing = json!({
            "value": sheets
                .iter()
                .enumerate()
                .map(|(index, name)| json!({ "id": format!("sheet-{index}"), "name": name }))
                .collect::<Vec<_>>()
        });
        move |request: &Recorded| {
            let path = request.path();
            if path.starts_with("/shares/") {
                return MockResponse::json(200, item());
            }
            match request.method.as_str() {
                "GET" if path == WORKSHEETS => MockResponse::json(200, listing.clone()),
                "POST" if path == format!("{WORKSHEETS}/add") => {
                    MockResponse::json(201, json!({ "id": "new", "name": "added" }))
                }
                "POST" if path.ends_with("/usedRange/clear") => {
                    if clear_status == 200 {
                        MockResponse::json(200, json!({}))
                    } else {
                        graph_failure(clear_status)
                    }
                }
                "PATCH" if path.contains("/range(address='") => MockResponse::json(200, json!({})),
                _ => graph_failure(404),
            }
        }
    }

    fn writer_for(server: &MockServer, writes_enabled: bool) -> ExcelWriter {
        let mut options = GraphClientOptions::new(server.origin.clone(), Duration::from_secs(2));
        options.max_retries = 0;
        options.writes_enabled = writes_enabled;
        let client = Arc::new(GraphClient::new(options).unwrap());
        let resolver = Arc::new(WorkbookResolver::new(
            Arc::clone(&client),
            SharingUrl::Fixed(Some("https://onedrive/x".to_string())),
        ));
        let clock = fixed_clock(Utc.with_ymd_and_hms(2026, 5, 15, 20, 0, 0).unwrap());
        ExcelWriter::new(client, resolver, clock)
    }

    fn calls(server: &MockServer) -> Vec<(String, String)> {
        server
            .requests()
            .iter()
            .map(|request| (request.method.clone(), request.path().to_string()))
            .collect()
    }

    fn call(method: &str, path: String) -> (String, String) {
        (method.to_string(), path)
    }

    fn named(names: (&str, &str)) -> SyncOptions {
        SyncOptions {
            mode: SyncMode::Overwrite,
            target_sheet: Some(names.0.to_string()),
            raw_sheet_name: Some(names.1.to_string()),
        }
    }

    #[tokio::test]
    async fn sync_adds_missing_sheets_then_writes_both_grids() {
        let server = MockServer::start(graph_script(&["Sheet1", "ESOP"], 200)).await;
        let writer = writer_for(&server, true);
        let result = writer
            .sync(
                &base_state(),
                "token-1",
                &named(("SyntheticBackup", "SyntheticRaw")),
            )
            .await
            .unwrap();

        assert_eq!(
            jsfmt::to_string(&result),
            r#"{"workbook":"synthetic.xlsx","targetSheet":"SyntheticBackup","rawSheet":"SyntheticRaw","mode":"overwrite","anchorRows":7,"anchorCols":7,"rawRows":24,"syncedAt":"2026-05-15T20:00:00.000Z"}"#
        );

        let requests = server.requests();
        assert!(requests[0].path().starts_with("/shares/u!"));
        assert_eq!(
            calls(&server)[1..],
            [
                call("GET", WORKSHEETS.to_string()),
                call("POST", format!("{WORKSHEETS}/add")),
                call("POST", format!("{WORKSHEETS}/add")),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('SyntheticBackup')/range(address='A1:G7')")
                ),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('SyntheticRaw')/range(address='A1:H24')")
                ),
            ]
        );
        assert_eq!(
            requests[1].path_and_query,
            format!("{WORKSHEETS}?$select=id,name")
        );
        assert_eq!(requests[2].json(), json!({ "name": "SyntheticBackup" }));
        assert_eq!(requests[3].json(), json!({ "name": "SyntheticRaw" }));
        for request in &requests {
            assert_eq!(
                request.header("authorization").as_deref(),
                Some("Bearer token-1")
            );
        }
        let anchor_values = requests[4].json()["values"].clone();
        assert_eq!(anchor_values.as_array().unwrap().len(), 7);
        assert_eq!(
            anchor_values[0],
            json!([
                "source",
                "day",
                "description",
                "10-May-26",
                "10-Jun-26",
                "10-Jul-26",
                "10-Aug-26"
            ])
        );
        let raw_values = requests[5].json()["values"].clone();
        assert_eq!(raw_values.as_array().unwrap().len(), 24);
        assert_eq!(raw_values[0][0], json!("# account"));
    }

    #[tokio::test]
    async fn sync_clears_existing_sheets_with_default_names() {
        let server = MockServer::start(graph_script(&["Snapshot", "StateRaw"], 200)).await;
        let writer = writer_for(&server, true);
        let result = writer
            .sync(&base_state(), "t", &SyncOptions::default())
            .await
            .unwrap();
        assert_eq!(result["targetSheet"], json!("Snapshot"));
        assert_eq!(result["rawSheet"], json!("StateRaw"));
        assert_eq!(
            calls(&server)[2..],
            [
                call("POST", format!("{WORKSHEETS}('Snapshot')/usedRange/clear")),
                call("POST", format!("{WORKSHEETS}('StateRaw')/usedRange/clear")),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('Snapshot')/range(address='A1:G7')")
                ),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('StateRaw')/range(address='A1:H24')")
                ),
            ]
        );
        assert_eq!(server.requests()[2].json(), json!({ "applyTo": "all" }));
    }

    #[tokio::test]
    async fn new_mode_renames_an_existing_target_with_a_timestamp() {
        let server = MockServer::start(graph_script(&["Snapshot", "StateRaw"], 200)).await;
        let writer = writer_for(&server, true);
        let options = SyncOptions {
            mode: SyncMode::New,
            ..SyncOptions::default()
        };
        let result = writer.sync(&base_state(), "t", &options).await.unwrap();
        assert_eq!(result["targetSheet"], json!("Snapshot-2026-05-15T20-00-00"));
        assert_eq!(result["mode"], json!("new"));
        let requests = server.requests();
        assert_eq!(
            requests[2].json(),
            json!({ "name": "Snapshot-2026-05-15T20-00-00" })
        );
        assert_eq!(
            requests[3].path(),
            format!("{WORKSHEETS}('StateRaw')/usedRange/clear")
        );

        let taken = MockServer::start(graph_script(
            &["Snapshot", "Snapshot-2026-05-15T20-00-00"],
            200,
        ))
        .await;
        let result = writer_for(&taken, true)
            .sync(&base_state(), "t", &options)
            .await
            .unwrap();
        assert_eq!(
            result["targetSheet"],
            json!("Snapshot-2026-05-15T20-00-00-2")
        );
    }

    #[tokio::test]
    async fn new_mode_keeps_a_free_target_name() {
        let server = MockServer::start(graph_script(&["Sheet1"], 200)).await;
        let options = SyncOptions {
            mode: SyncMode::New,
            ..SyncOptions::default()
        };
        let result = writer_for(&server, true)
            .sync(&base_state(), "t", &options)
            .await
            .unwrap();
        assert_eq!(result["targetSheet"], json!("Snapshot"));
    }

    #[tokio::test]
    async fn raw_sheet_sharing_the_target_name_is_cleared_after_the_add() {
        let server = MockServer::start(graph_script(&["Sheet1"], 200)).await;
        writer_for(&server, true)
            .sync(&base_state(), "t", &named(("Same", "Same")))
            .await
            .unwrap();
        assert_eq!(
            calls(&server)[2..],
            [
                call("POST", format!("{WORKSHEETS}/add")),
                call("POST", format!("{WORKSHEETS}('Same')/usedRange/clear")),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('Same')/range(address='A1:G7')")
                ),
                call(
                    "PATCH",
                    format!("{WORKSHEETS}('Same')/range(address='A1:H24')")
                ),
            ]
        );
    }

    #[tokio::test]
    async fn clearing_an_empty_sheet_is_not_an_error() {
        for status in [400, 404] {
            let server = MockServer::start(graph_script(&["Snapshot", "StateRaw"], status)).await;
            let result = writer_for(&server, true)
                .sync(&base_state(), "t", &SyncOptions::default())
                .await;
            assert!(result.is_ok(), "clear status {status}: {result:?}");
            let patches = server
                .requests()
                .iter()
                .filter(|request| request.method == "PATCH")
                .count();
            assert_eq!(patches, 2);
        }
    }

    #[tokio::test]
    async fn other_clear_failures_propagate_and_stop_the_sync() {
        for status in [401, 403, 500] {
            let server = MockServer::start(graph_script(&["Snapshot", "StateRaw"], status)).await;
            let err = writer_for(&server, true)
                .sync(&base_state(), "t", &SyncOptions::default())
                .await
                .unwrap_err();
            match err {
                ApiError::Graph(graph) => assert_eq!(graph.status, status),
                other => panic!("expected a Graph error, got {other:?}"),
            }
            assert!(server
                .requests()
                .iter()
                .all(|request| request.method != "PATCH"));
        }
    }

    #[tokio::test]
    async fn disabled_writes_fail_before_any_mutating_request() {
        let server = MockServer::start(graph_script(&["Snapshot", "StateRaw"], 200)).await;
        let writer = writer_for(&server, false);
        assert!(!writer.writes_enabled());
        let err = writer
            .sync(&base_state(), "t", &SyncOptions::default())
            .await
            .unwrap_err();
        let (status, body) = err.status_and_body();
        assert_eq!(status, 403);
        assert_eq!(body["error"], json!("GRAPH_WRITES_DISABLED"));
        assert!(server
            .requests()
            .iter()
            .all(|request| request.method == "GET"));

        let fresh = MockServer::start(graph_script(&["Sheet1"], 200)).await;
        let err = writer_for(&fresh, false)
            .sync(&base_state(), "t", &SyncOptions::default())
            .await
            .unwrap_err();
        assert_eq!(err.status_and_body().0, 403);
        assert!(fresh
            .requests()
            .iter()
            .all(|request| request.method == "GET"));
    }

    #[tokio::test]
    async fn an_unresolvable_workbook_stops_before_listing_sheets() {
        let server = MockServer::start(|_: &Recorded| graph_failure(404)).await;
        let err = writer_for(&server, true)
            .sync(&base_state(), "t", &SyncOptions::default())
            .await
            .unwrap_err();
        match err {
            ApiError::Graph(graph) => assert_eq!(graph.status, 404),
            other => panic!("expected a Graph error, got {other:?}"),
        }
        assert_eq!(server.requests().len(), 1);
    }
}
