use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// A `YYYY-MM-DD` date kept verbatim, like the TS `IsoDate` string.
///
/// Deserialization does not validate: stored values such as `2026-02-30` round-trip
/// unchanged. Ordering is JS string comparison (`compareIso`), and the date helpers
/// in [`crate::dates`] reproduce the JS `Date.UTC` normalization the TS code relies on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IsoDate(String);

impl IsoDate {
    /// Wraps a stored or client-supplied value without any validation.
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// `^\d{4}-\d{2}-\d{2}$` with ASCII digits, the API schema's `isoDate` shape.
    pub fn is_shape_valid(s: &str) -> bool {
        let b = s.as_bytes();
        b.len() == 10
            && b.iter().enumerate().all(|(i, c)| match i {
                4 | 7 => *c == b'-',
                _ => c.is_ascii_digit(),
            })
    }

    /// Shape-valid and a real proleptic Gregorian date (years 0000-9999).
    pub fn is_calendar_valid(s: &str) -> bool {
        Self::calendar_parts(s).is_some()
    }

    /// The calendar date, or `None` for shape- or calendar-invalid values.
    pub fn to_naive(&self) -> Option<chrono::NaiveDate> {
        Self::calendar_parts(&self.0)
    }

    fn calendar_parts(s: &str) -> Option<chrono::NaiveDate> {
        if !Self::is_shape_valid(s) {
            return None;
        }
        let (y, m, d) = (
            s[0..4].parse().ok()?,
            s[5..7].parse().ok()?,
            s[8..10].parse().ok()?,
        );
        chrono::NaiveDate::from_ymd_opt(y, m, d)
    }
}

impl Ord for IsoDate {
    fn cmp(&self, other: &Self) -> Ordering {
        crate::dates::compare_iso(&self.0, &other.0)
    }
}
impl PartialOrd for IsoDate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl From<String> for IsoDate {
    fn from(raw: String) -> Self {
        Self(raw)
    }
}
impl From<&str> for IsoDate {
    fn from(raw: &str) -> Self {
        Self(raw.to_owned())
    }
}
impl From<&String> for IsoDate {
    fn from(raw: &String) -> Self {
        Self(raw.clone())
    }
}
impl From<chrono::NaiveDate> for IsoDate {
    fn from(date: chrono::NaiveDate) -> Self {
        Self(date.format("%Y-%m-%d").to_string())
    }
}
impl From<IsoDate> for String {
    fn from(date: IsoDate) -> Self {
        date.0
    }
}
impl std::str::FromStr for IsoDate {
    type Err = crate::CoreError;
    /// Shape check only (like `parseIso`); calendar-invalid values are accepted.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if Self::is_shape_valid(s) {
            Ok(Self(s.to_owned()))
        } else {
            Err(crate::CoreError(format!("invalid ISO date: {s}")))
        }
    }
}
impl std::fmt::Display for IsoDate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl AsRef<str> for IsoDate {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
impl std::ops::Deref for IsoDate {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl PartialEq<str> for IsoDate {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}
impl PartialEq<&str> for IsoDate {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}
impl PartialEq<String> for IsoDate {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Channel {
    Bank,
    Card(String),
    Savings(String),
}

impl TryFrom<String> for Channel {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s == "bank" {
            Ok(Self::Bank)
        } else if let Some(id) = s.strip_prefix("cc:") {
            Ok(Self::Card(id.into()))
        } else if let Some(id) = s.strip_prefix("savings:") {
            Ok(Self::Savings(id.into()))
        } else {
            Err("expected bank, cc:<cardId> or savings:<potId>")
        }
    }
}
impl From<Channel> for String {
    fn from(channel: Channel) -> Self {
        channel.to_string()
    }
}
impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bank => f.write_str("bank"),
            Self::Card(id) => write!(f, "cc:{id}"),
            Self::Savings(id) => write!(f, "savings:{id}"),
        }
    }
}
impl std::str::FromStr for Channel {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.to_owned().try_into()
    }
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub bank_balance: f64,
    pub as_of: IsoDate,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardMode {
    Credit,
    Debit,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditCard {
    pub id: String,
    pub name: String,
    pub current_debit: f64,
    pub as_of: IsoDate,
    pub billing_day_of_month: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<CardMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excel_owned: Option<bool>,
}

impl CreditCard {
    pub fn is_debit(&self) -> bool {
        self.mode == Some(CardMode::Debit)
    }
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavingsPot {
    pub id: String,
    pub name: String,
    pub balance: f64,
    pub as_of: IsoDate,
}

#[derive(PartialEq, Clone, Copy, Default, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MonthEndPolicy {
    #[default]
    Clamp,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Cadence {
    Monthly {
        day: u32,
        #[serde(default)]
        month_end_policy: MonthEndPolicy,
    },
    Weekly {
        day_of_week: u32,
    },
    MonthlyPrediction,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecurringTemplate {
    pub id: String,
    pub description: String,
    pub amount: f64,
    pub channel: Channel,
    pub cadence: Cadence,
    pub start_date: IsoDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<IsoDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skips: Option<Vec<IsoDate>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryStatus {
    Pending,
    Cleared,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub id: String,
    pub description: String,
    pub amount: f64,
    pub channel: Channel,
    pub date: IsoDate,
    pub status: EntryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurring_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence_key: Option<String>,
}

pub fn occurrence_key_of(recurring_id: &str, date: impl AsRef<str>) -> String {
    format!("{recurring_id}@{}", date.as_ref())
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendingBudget {
    pub monthly_allowance: f64,
    pub remaining: f64,
    pub as_of: IsoDate,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendingBudgetForecast {
    #[serde(flatten)]
    pub budget: SpendingBudget,
    pub remaining_today: f64,
    pub period_end: IsoDate,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastPeriod {
    pub start_date: IsoDate,
    pub end_date: IsoDate,
    pub covered_start: IsoDate,
    pub covered_end: IsoDate,
    pub partial: bool,
    pub scheduled_outflows: f64,
    pub additional_allowance: f64,
    pub total_outflows: f64,
}

#[derive(PartialEq, Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Currency {
    ILS,
}

#[derive(PartialEq, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub threshold: f64,
    pub timezone: String,
    pub horizon_months: i32,
    pub currency: Currency,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workbook_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub esop_stock_symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub esop_fx_symbol: Option<String>,
    pub spending_budget: Option<SpendingBudget>,
}
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("threshold", &self.threshold)
            .field("timezone", &self.timezone)
            .field("horizon_months", &self.horizon_months)
            .field("currency", &self.currency)
            .field(
                "workbook_url",
                &self.workbook_url.as_ref().map(|_| "[REDACTED]"),
            )
            .field("esop_stock_symbol", &self.esop_stock_symbol)
            .field("esop_fx_symbol", &self.esop_fx_symbol)
            .field("spending_budget", &self.spending_budget)
            .finish()
    }
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ChargeSource {
    SpendingBudget,
    Ledger {
        entry_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        recurring_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        occurrence_key: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pot_id: Option<String>,
    },
    CcBill {
        card_id: String,
        billed_entries: Vec<LedgerEntry>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        accounted_entries: Vec<LedgerEntry>,
    },
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
pub struct ProjectionCharge {
    pub description: String,
    pub amount: f64,
    pub source: ChargeSource,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyProjection {
    pub date: IsoDate,
    pub balance: f64,
    pub delta: f64,
    pub charges: Vec<ProjectionCharge>,
    pub is_anchor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForecastStatus {
    Safe,
    Warning,
    Breach,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardDailyBalance {
    pub date: IsoDate,
    pub outstanding: f64,
    pub is_billing_day: bool,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardForecast {
    pub card_id: String,
    pub name: String,
    pub billing_day_of_month: u32,
    pub as_of: IsoDate,
    pub snapshot_debit: f64,
    pub opening_debit: f64,
    pub days: Vec<CardDailyBalance>,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
pub struct PotDailyBalance {
    pub date: IsoDate,
    pub balance: f64,
    pub delta: f64,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PotForecast {
    pub pot_id: String,
    pub name: String,
    pub as_of: IsoDate,
    pub snapshot_balance: f64,
    pub opening_balance: f64,
    pub closing_balance: f64,
    pub contributed_in_window: f64,
    pub days: Vec<PotDailyBalance>,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
pub struct ForecastInput {
    pub templates: Vec<RecurringTemplate>,
    pub persisted: Vec<LedgerEntry>,
    pub account: Account,
    pub cards: Vec<CreditCard>,
    pub settings: Settings,
    pub today: IsoDate,
    #[serde(default)]
    pub pots: Vec<SavingsPot>,
}

#[derive(PartialEq, Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastResult {
    pub start_date: IsoDate,
    pub end_date: IsoDate,
    pub days: Vec<DailyProjection>,
    pub prior_days: Vec<DailyProjection>,
    pub status: ForecastStatus,
    pub min_balance: f64,
    pub min_balance_date: IsoDate,
    pub cards: Vec<CardForecast>,
    pub pots: Vec<PotForecast>,
    pub spending_budget: Option<SpendingBudgetForecast>,
    /// Emitted as `{ asOf, bankBalance }`, the TS result literal's key order.
    #[serde(serialize_with = "serialize_result_account")]
    pub account: Account,
}

fn serialize_result_account<S: serde::Serializer>(a: &Account, s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;
    let mut out = s.serialize_struct("Account", 2)?;
    out.serialize_field("asOf", &a.as_of)?;
    out.serialize_field("bankBalance", &a.bank_balance)?;
    out.end()
}
