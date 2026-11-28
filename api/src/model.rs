//! Entity shapes served by the API.
//!
//! Dates stay raw strings end to end: Node only checks their `YYYY-MM-DD` shape, so a value
//! like `2026-02-30` is stored, echoed and forecast verbatim. Field order matches the object
//! literals the Node `StateRepo` builds, so serialized JSON is byte-identical.

use serde::ser::{SerializeMap, Serializer};
use serde::Serialize;
use std::fmt;

pub const DEFAULT_ESOP_STOCK_SYMBOL: &str = "MSFT";
pub const DEFAULT_ESOP_FX_SYMBOL: &str = "USDILS=X";

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub bank_balance: f64,
    pub as_of: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditCard {
    pub id: String,
    pub name: String,
    pub current_debit: f64,
    pub as_of: String,
    pub billing_day_of_month: i64,
    pub excel_owned: bool,
    /// `credit` or `debit`; rows read from the database always carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavingsPot {
    pub id: String,
    pub name: String,
    pub balance: f64,
    pub as_of: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Cadence {
    Monthly { day: i64, month_end_policy: String },
    Weekly { day_of_week: i64 },
    MonthlyPrediction,
}

impl Cadence {
    /// The `cadence` column value.
    pub fn kind(&self) -> &'static str {
        match self {
            Cadence::Monthly { .. } => "monthly",
            Cadence::Weekly { .. } => "weekly",
            Cadence::MonthlyPrediction => "monthly_prediction",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecurringTemplate {
    pub id: String,
    pub description: String,
    pub amount: f64,
    pub channel: String,
    pub cadence: Cadence,
    pub start_date: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_price: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skips: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub id: String,
    pub description: String,
    pub amount: f64,
    pub channel: String,
    pub date: String,
    /// `pending` or `cleared`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurring_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendingBudget {
    pub monthly_allowance: f64,
    pub remaining: f64,
    pub as_of: String,
}

/// `settings.spendingBudget` as the Node repo exposes it: the built-in defaults carry no key at
/// all, while a stored row always has the key (an object, or `null` when unset).
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetSlot {
    Absent,
    Null,
    Set(SpendingBudget),
}

impl BudgetSlot {
    pub fn get(&self) -> Option<&SpendingBudget> {
        match self {
            BudgetSlot::Set(budget) => Some(budget),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub threshold: f64,
    pub timezone: String,
    pub horizon_months: i64,
    pub currency: String,
    pub esop_stock_symbol: String,
    pub esop_fx_symbol: String,
    pub spending_budget: BudgetSlot,
    /// The OneDrive sharing URL is a capability token: never logged, hence the manual `Debug`.
    pub workbook_url: Option<String>,
}

impl Settings {
    /// `DEFAULT_SETTINGS` in the Node repo (returned while no settings row exists).
    pub fn defaults() -> Self {
        Settings {
            threshold: 2000.0,
            timezone: "Asia/Jerusalem".to_string(),
            horizon_months: 6,
            currency: "ILS".to_string(),
            esop_stock_symbol: DEFAULT_ESOP_STOCK_SYMBOL.to_string(),
            esop_fx_symbol: DEFAULT_ESOP_FX_SYMBOL.to_string(),
            spending_budget: BudgetSlot::Absent,
            workbook_url: None,
        }
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("threshold", &self.threshold)
            .field("timezone", &self.timezone)
            .field("horizon_months", &self.horizon_months)
            .field("currency", &self.currency)
            .field("esop_stock_symbol", &self.esop_stock_symbol)
            .field("esop_fx_symbol", &self.esop_fx_symbol)
            .field("spending_budget", &self.spending_budget)
            .field(
                "workbook_url",
                &self.workbook_url.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Serialize for Settings {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("threshold", &self.threshold)?;
        map.serialize_entry("timezone", &self.timezone)?;
        map.serialize_entry("horizonMonths", &self.horizon_months)?;
        map.serialize_entry("currency", &self.currency)?;
        map.serialize_entry("esopStockSymbol", &self.esop_stock_symbol)?;
        map.serialize_entry("esopFxSymbol", &self.esop_fx_symbol)?;
        match &self.spending_budget {
            BudgetSlot::Absent => {}
            BudgetSlot::Null => {
                map.serialize_entry("spendingBudget", &Option::<SpendingBudget>::None)?
            }
            BudgetSlot::Set(budget) => map.serialize_entry("spendingBudget", budget)?,
        }
        if let Some(url) = &self.workbook_url {
            if !url.is_empty() {
                map.serialize_entry("workbookUrl", url)?;
            }
        }
        map.end()
    }
}

/// Everything the Excel backup renders.
#[derive(Debug, Clone)]
pub struct StateSnapshot {
    pub account: Account,
    pub cards: Vec<CreditCard>,
    pub pots: Vec<SavingsPot>,
    pub recurring: Vec<RecurringTemplate>,
    pub ledger: Vec<LedgerEntry>,
    pub settings: Settings,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsfmt;
    use serde_json::json;

    fn render<T: Serialize>(value: &T) -> String {
        jsfmt::to_string(value)
    }

    #[test]
    fn settings_key_order_and_budget_slot() {
        let mut s = Settings::defaults();
        assert_eq!(
            render(&s),
            r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X"}"#
        );
        s.spending_budget = BudgetSlot::Null;
        s.workbook_url = Some("https://example.invalid/x".to_string());
        assert_eq!(
            render(&s),
            r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X","spendingBudget":null,"workbookUrl":"https://example.invalid/x"}"#
        );
        s.spending_budget = BudgetSlot::Set(SpendingBudget {
            monthly_allowance: 90.01,
            remaining: 30.02,
            as_of: "2026-05-01".to_string(),
        });
        s.workbook_url = Some(String::new());
        assert_eq!(
            render(&s),
            r#"{"threshold":2000,"timezone":"Asia/Jerusalem","horizonMonths":6,"currency":"ILS","esopStockSymbol":"MSFT","esopFxSymbol":"USDILS=X","spendingBudget":{"monthlyAllowance":90.01,"remaining":30.02,"asOf":"2026-05-01"}}"#
        );
    }

    #[test]
    fn debug_redacts_workbook_url() {
        let mut s = Settings::defaults();
        s.workbook_url = Some("https://example.invalid/secret-token".to_string());
        assert!(!format!("{s:?}").contains("secret-token"));
    }

    #[test]
    fn recurring_serializes_like_node() {
        let t = RecurringTemplate {
            id: "r1".into(),
            description: "Rent".into(),
            amount: -100.0,
            channel: "bank".into(),
            cadence: Cadence::Monthly {
                day: 5,
                month_end_policy: "clamp".into(),
            },
            start_date: "2026-01-01".into(),
            end_date: None,
            full_price: Some(1200.5),
            skips: vec!["2026-02-05".into()],
        };
        assert_eq!(
            render(&t),
            r#"{"id":"r1","description":"Rent","amount":-100,"channel":"bank","cadence":{"kind":"monthly","day":5,"monthEndPolicy":"clamp"},"startDate":"2026-01-01","fullPrice":1200.5,"skips":["2026-02-05"]}"#
        );
        let weekly = Cadence::Weekly { day_of_week: 3 };
        assert_eq!(render(&weekly), r#"{"kind":"weekly","dayOfWeek":3}"#);
        assert_eq!(
            render(&Cadence::MonthlyPrediction),
            r#"{"kind":"monthly_prediction"}"#
        );
        assert_eq!(
            serde_json::to_value(&weekly).unwrap(),
            json!({"kind":"weekly","dayOfWeek":3})
        );
    }

    #[test]
    fn ledger_and_card_optional_keys() {
        let entry = LedgerEntry {
            id: "l".into(),
            description: "d".into(),
            amount: -0.0,
            channel: "bank".into(),
            date: "2026-02-30".into(),
            status: "pending".into(),
            recurring_id: None,
            occurrence_key: None,
        };
        assert_eq!(
            render(&entry),
            r#"{"id":"l","description":"d","amount":0,"channel":"bank","date":"2026-02-30","status":"pending"}"#
        );
        let card = CreditCard {
            id: "c".into(),
            name: "n".into(),
            current_debit: 1.5,
            as_of: "2026-01-01".into(),
            billing_day_of_month: 31,
            excel_owned: false,
            mode: Some("credit".into()),
        };
        assert_eq!(
            render(&card),
            r#"{"id":"c","name":"n","currentDebit":1.5,"asOf":"2026-01-01","billingDayOfMonth":31,"excelOwned":false,"mode":"credit"}"#
        );
    }
}
