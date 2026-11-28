//! `StateRepo`: the SQLite-backed state store (`stateRepo.ts`).
//!
//! Statements, binding types and the key order of what it returns mirror the Node
//! implementation, so both servers can read and write the same database file. Dates are plain
//! strings (Node only checks their shape), numbers are bound as `REAL`/`INTEGER` like
//! better-sqlite3 binds them, and statements without an `ORDER BY` keep SQLite's rowid order.

use crate::clock::{today_utc, Clock};
use crate::model::{
    Account, BudgetSlot, Cadence, CreditCard, LedgerEntry, RecurringTemplate, SavingsPot, Settings,
    SpendingBudget, StateSnapshot, DEFAULT_ESOP_FX_SYMBOL, DEFAULT_ESOP_STOCK_SYMBOL,
};
use crate::zod::js_trim;
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::collections::HashMap;

type Result<T> = rusqlite::Result<T>;

pub struct StateRepo {
    conn: Connection,
    clock: Clock,
}

impl StateRepo {
    pub fn new(conn: Connection, clock: Clock) -> Self {
        StateRepo { conn, clock }
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    // ---- account ----

    pub fn get_account(&self) -> Result<Account> {
        let row = self
            .conn
            .query_row(
                "SELECT bank_balance, as_of FROM account WHERE id = 1",
                [],
                |row| {
                    Ok(Account {
                        bank_balance: row.get(0)?,
                        as_of: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_else(|| Account {
            bank_balance: 0.0,
            as_of: today_utc((self.clock)()),
        }))
    }

    pub fn upsert_account(&self, account: &Account) -> Result<()> {
        self.conn.execute(
            "INSERT INTO account(id, bank_balance, as_of) VALUES (1, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET bank_balance=excluded.bank_balance, as_of=excluded.as_of",
            params![account.bank_balance, account.as_of],
        )?;
        Ok(())
    }

    // ---- credit cards ----

    pub fn list_cards(&self) -> Result<Vec<CreditCard>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, current_debit, as_of, billing_day_of_month, excel_owned, mode FROM credit_card",
        )?;
        let rows = stmt.query_map([], card_from_row)?;
        rows.collect()
    }

    pub fn upsert_card(&self, card: &CreditCard) -> Result<()> {
        self.conn.execute(
            "INSERT INTO credit_card(id, name, current_debit, as_of, billing_day_of_month, excel_owned, mode) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, current_debit=excluded.current_debit, \
             as_of=excluded.as_of, billing_day_of_month=excluded.billing_day_of_month, \
             excel_owned=excluded.excel_owned, mode=excluded.mode",
            params![
                card.id,
                card.name,
                card.current_debit,
                card.as_of,
                card.billing_day_of_month,
                if card.excel_owned { 1_i64 } else { 0_i64 },
                card.mode.as_deref().unwrap_or("credit"),
            ],
        )?;
        Ok(())
    }

    pub fn delete_card(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM credit_card WHERE id = ?", params![id])?;
        Ok(())
    }

    // ---- savings pots ----

    pub fn list_pots(&self) -> Result<Vec<SavingsPot>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, balance, as_of FROM savings_pot ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok(SavingsPot {
                id: row.get(0)?,
                name: row.get(1)?,
                balance: row.get(2)?,
                as_of: row.get(3)?,
            })
        })?;
        rows.collect()
    }

    pub fn upsert_pot(&self, pot: &SavingsPot) -> Result<()> {
        self.conn.execute(
            "INSERT INTO savings_pot(id, name, balance, as_of) VALUES (?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, balance=excluded.balance, as_of=excluded.as_of",
            params![pot.id, pot.name, pot.balance, pot.as_of],
        )?;
        Ok(())
    }

    /// Delete a pot together with the recurring templates and ledger entries still on its
    /// channel (they would make the forecast throw on an unresolvable `savings:` channel).
    pub fn delete_pot(&self, id: &str) -> Result<()> {
        let channel = format!("savings:{id}");
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM ledger_entry WHERE channel = ?",
            params![channel],
        )?;
        tx.execute(
            "DELETE FROM recurring_template WHERE channel = ?",
            params![channel],
        )?;
        tx.execute("DELETE FROM savings_pot WHERE id = ?", params![id])?;
        tx.commit()
    }

    // ---- ledger ----

    pub fn list_ledger(&self) -> Result<Vec<LedgerEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, description, amount, channel, date, status, recurring_id, occurrence_key FROM ledger_entry",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LedgerEntry {
                id: row.get(0)?,
                description: row.get(1)?,
                amount: row.get(2)?,
                channel: row.get(3)?,
                date: row.get(4)?,
                status: row.get(5)?,
                recurring_id: row.get(6)?,
                occurrence_key: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub fn upsert_ledger(&self, entry: &LedgerEntry) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ledger_entry(id, description, amount, channel, date, status, recurring_id, occurrence_key) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET description=excluded.description, amount=excluded.amount, \
             channel=excluded.channel, date=excluded.date, status=excluded.status, \
             recurring_id=excluded.recurring_id, occurrence_key=excluded.occurrence_key",
            params![
                entry.id,
                entry.description,
                entry.amount,
                entry.channel,
                entry.date,
                entry.status,
                entry.recurring_id,
                entry.occurrence_key,
            ],
        )?;
        Ok(())
    }

    pub fn delete_ledger(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM ledger_entry WHERE id = ?", params![id])?;
        Ok(())
    }

    /// The persisted override (`id`, `status`) of one occurrence of a recurring template.
    pub fn find_recurring_override(
        &self,
        recurring_id: &str,
        date: &str,
    ) -> Result<Option<(String, String)>> {
        let key = format!("{recurring_id}@{date}");
        self.conn
            .query_row(
                "SELECT id, status FROM ledger_entry WHERE recurring_id = ? AND occurrence_key = ?",
                params![recurring_id, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
    }

    // ---- recurring templates ----

    pub fn list_recurring(&self) -> Result<Vec<RecurringTemplate>> {
        let mut skips: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT recurring_id, occurrence_date FROM recurring_skip ORDER BY occurrence_date",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, date) = row?;
                skips.entry(id).or_default().push(date);
            }
        }
        let mut stmt = self.conn.prepare(
            "SELECT id, description, amount, channel, cadence, day, day_of_week, start_date, end_date, \
             month_end_policy, full_price FROM recurring_template",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let kind: String = row.get(4)?;
            let day: Option<i64> = row.get(5)?;
            let day_of_week: Option<i64> = row.get(6)?;
            let month_end_policy: Option<String> = row.get(9)?;
            let cadence = match kind.as_str() {
                "weekly" => Cadence::Weekly {
                    day_of_week: day_of_week.unwrap_or(0),
                },
                "monthly_prediction" => Cadence::MonthlyPrediction,
                _ => Cadence::Monthly {
                    day: day.unwrap_or(0),
                    month_end_policy: month_end_policy.unwrap_or_else(|| "clamp".to_string()),
                },
            };
            Ok((
                id,
                RecurringTemplate {
                    id: String::new(),
                    description: row.get(1)?,
                    amount: row.get(2)?,
                    channel: row.get(3)?,
                    cadence,
                    start_date: row.get(7)?,
                    end_date: row.get(8)?,
                    full_price: row.get(10)?,
                    skips: Vec::new(),
                },
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, mut template) = row?;
            template.skips = skips.remove(&id).unwrap_or_default();
            template.id = id;
            out.push(template);
        }
        Ok(out)
    }

    /// Upsert a template. Skips are managed separately (`add_skip` / `remove_skip`).
    pub fn upsert_recurring(&self, template: &RecurringTemplate) -> Result<()> {
        let (day, day_of_week, month_end_policy): (Option<i64>, Option<i64>, &str) =
            match &template.cadence {
                Cadence::Monthly {
                    day,
                    month_end_policy,
                } => (Some(*day), None, month_end_policy.as_str()),
                Cadence::Weekly { day_of_week } => (None, Some(*day_of_week), "clamp"),
                Cadence::MonthlyPrediction => (None, None, "clamp"),
            };
        self.conn.execute(
            "INSERT INTO recurring_template(id, description, amount, channel, cadence, day, day_of_week, \
             start_date, end_date, month_end_policy, full_price) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET description=excluded.description, amount=excluded.amount, \
             channel=excluded.channel, cadence=excluded.cadence, day=excluded.day, \
             day_of_week=excluded.day_of_week, start_date=excluded.start_date, end_date=excluded.end_date, \
             month_end_policy=excluded.month_end_policy, full_price=excluded.full_price",
            params![
                template.id,
                template.description,
                template.amount,
                template.channel,
                template.cadence.kind(),
                day,
                day_of_week,
                template.start_date,
                template.end_date,
                month_end_policy,
                template.full_price,
            ],
        )?;
        Ok(())
    }

    /// `ON DELETE CASCADE` on `recurring_skip` removes the skip rows with the template.
    pub fn delete_recurring(&self, id: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM recurring_template WHERE id = ?", params![id])?;
        Ok(())
    }

    /// `true` when the skip was newly recorded.
    pub fn add_skip(&self, recurring_id: &str, date: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO recurring_skip(recurring_id, occurrence_date) VALUES (?, ?)",
            params![recurring_id, date],
        )?;
        Ok(changed > 0)
    }

    /// `true` when a skip was removed.
    pub fn remove_skip(&self, recurring_id: &str, date: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM recurring_skip WHERE recurring_id = ? AND occurrence_date = ?",
            params![recurring_id, date],
        )?;
        Ok(changed > 0)
    }

    // ---- settings ----

    pub fn get_settings(&self) -> Result<Settings> {
        let row = self
            .conn
            .query_row(
                "SELECT threshold, timezone, horizon_months, currency, workbook_url, esop_stock_symbol, \
                 esop_fx_symbol, budget_monthly, budget_remaining, budget_as_of FROM settings WHERE id = 1",
                [],
                |row| {
                    Ok(SettingsRow {
                        threshold: row.get(0)?,
                        timezone: row.get(1)?,
                        horizon_months: row.get(2)?,
                        currency: row.get(3)?,
                        workbook_url: row.get(4)?,
                        esop_stock_symbol: row.get(5)?,
                        esop_fx_symbol: row.get(6)?,
                        budget_monthly: row.get(7)?,
                        budget_remaining: row.get(8)?,
                        budget_as_of: row.get(9)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(Settings::defaults());
        };
        let spending_budget = match (row.budget_as_of, row.budget_monthly, row.budget_remaining) {
            (Some(as_of), Some(monthly_allowance), Some(remaining)) => {
                BudgetSlot::Set(SpendingBudget {
                    monthly_allowance,
                    remaining,
                    as_of,
                })
            }
            _ => BudgetSlot::Null,
        };
        Ok(Settings {
            threshold: row.threshold,
            timezone: row.timezone,
            horizon_months: row.horizon_months,
            currency: row.currency,
            esop_stock_symbol: trimmed_or(row.esop_stock_symbol, DEFAULT_ESOP_STOCK_SYMBOL),
            esop_fx_symbol: trimmed_or(row.esop_fx_symbol, DEFAULT_ESOP_FX_SYMBOL),
            spending_budget,
            workbook_url: row.workbook_url.filter(|url| !url.is_empty()),
        })
    }

    pub fn upsert_settings(&self, settings: &Settings) -> Result<()> {
        let workbook_url: Option<&str> = settings
            .workbook_url
            .as_deref()
            .map(js_trim)
            .filter(|url| !url.is_empty());
        let stock = trimmed_or(
            Some(settings.esop_stock_symbol.clone()),
            DEFAULT_ESOP_STOCK_SYMBOL,
        );
        let fx = trimmed_or(
            Some(settings.esop_fx_symbol.clone()),
            DEFAULT_ESOP_FX_SYMBOL,
        );
        let budget = settings.spending_budget.get();
        self.conn.execute(
            "INSERT INTO settings(id, threshold, timezone, horizon_months, currency, workbook_url, \
             esop_stock_symbol, esop_fx_symbol, budget_monthly, budget_remaining, budget_as_of) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET threshold=excluded.threshold, timezone=excluded.timezone, \
             horizon_months=excluded.horizon_months, currency=excluded.currency, \
             workbook_url=excluded.workbook_url, esop_stock_symbol=excluded.esop_stock_symbol, \
             esop_fx_symbol=excluded.esop_fx_symbol, budget_monthly=excluded.budget_monthly, \
             budget_remaining=excluded.budget_remaining, budget_as_of=excluded.budget_as_of",
            params![
                settings.threshold,
                settings.timezone,
                settings.horizon_months,
                settings.currency,
                workbook_url,
                stock,
                fx,
                budget.map(|b| b.monthly_allowance),
                budget.map(|b| b.remaining),
                budget.map(|b| b.as_of.as_str()),
            ],
        )?;
        Ok(())
    }

    // ---- whole state ----

    pub fn snapshot(&self) -> Result<StateSnapshot> {
        Ok(StateSnapshot {
            account: self.get_account()?,
            cards: self.list_cards()?,
            pots: self.list_pots()?,
            recurring: self.list_recurring()?,
            ledger: self.list_ledger()?,
            settings: self.get_settings()?,
        })
    }
}

struct SettingsRow {
    threshold: f64,
    timezone: String,
    horizon_months: i64,
    currency: String,
    workbook_url: Option<String>,
    esop_stock_symbol: Option<String>,
    esop_fx_symbol: Option<String>,
    budget_monthly: Option<f64>,
    budget_remaining: Option<f64>,
    budget_as_of: Option<String>,
}

/// `value?.trim() || fallback`
fn trimmed_or(value: Option<String>, fallback: &str) -> String {
    match value {
        Some(value) => {
            let trimmed = js_trim(&value);
            if trimmed.is_empty() {
                fallback.to_string()
            } else {
                trimmed.to_string()
            }
        }
        None => fallback.to_string(),
    }
}

fn card_from_row(row: &Row<'_>) -> Result<CreditCard> {
    let mode: Option<String> = row.get(6)?;
    Ok(CreditCard {
        id: row.get(0)?,
        name: row.get(1)?,
        current_debit: row.get(2)?,
        as_of: row.get(3)?,
        billing_day_of_month: row.get(4)?,
        excel_owned: row.get::<_, i64>(5)? == 1,
        mode: Some(
            if mode.as_deref() == Some("debit") {
                "debit"
            } else {
                "credit"
            }
            .to_string(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::db::open_memory;
    use chrono::{TimeZone, Utc};

    fn repo() -> StateRepo {
        let clock = fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap());
        let conn = open_memory(&clock).unwrap();
        StateRepo::new(conn, clock)
    }

    fn template(id: &str, channel: &str, cadence: Cadence) -> RecurringTemplate {
        RecurringTemplate {
            id: id.into(),
            description: format!("template {id}"),
            amount: -10.0,
            channel: channel.into(),
            cadence,
            start_date: "2026-01-01".into(),
            end_date: None,
            full_price: None,
            skips: Vec::new(),
        }
    }

    fn entry(id: &str, channel: &str) -> LedgerEntry {
        LedgerEntry {
            id: id.into(),
            description: "entry".into(),
            amount: 1.0,
            channel: channel.into(),
            date: "2026-02-03".into(),
            status: "pending".into(),
            recurring_id: None,
            occurrence_key: None,
        }
    }

    #[test]
    fn account_defaults_to_today_in_utc_then_round_trips() {
        let repo = repo();
        let default = repo.get_account().unwrap();
        assert_eq!(default.bank_balance, 0.0);
        assert_eq!(default.as_of, "2026-05-01");
        repo.upsert_account(&Account {
            bank_balance: 12345.67,
            as_of: "2026-02-30".into(),
        })
        .unwrap();
        let account = repo.get_account().unwrap();
        assert_eq!(account.bank_balance, 12345.67);
        assert_eq!(account.as_of, "2026-02-30");
    }

    #[test]
    fn cards_round_trip_with_defaults() {
        let repo = repo();
        repo.upsert_card(&CreditCard {
            id: "c1".into(),
            name: "Visa".into(),
            current_debit: 12.5,
            as_of: "2026-01-02".into(),
            billing_day_of_month: 31,
            excel_owned: true,
            mode: None,
        })
        .unwrap();
        repo.upsert_card(&CreditCard {
            id: "c2".into(),
            name: "Debit".into(),
            current_debit: 0.0,
            as_of: "2026-01-02".into(),
            billing_day_of_month: 1,
            excel_owned: false,
            mode: Some("debit".into()),
        })
        .unwrap();
        let cards = repo.list_cards().unwrap();
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].id, "c1");
        assert_eq!(cards[0].mode.as_deref(), Some("credit"));
        assert!(cards[0].excel_owned);
        assert_eq!(cards[1].mode.as_deref(), Some("debit"));
        assert!(!cards[1].excel_owned);
        repo.upsert_card(&CreditCard {
            name: "Renamed".into(),
            ..cards[0].clone()
        })
        .unwrap();
        assert_eq!(repo.list_cards().unwrap()[0].name, "Renamed");
        repo.delete_card("c1").unwrap();
        assert_eq!(repo.list_cards().unwrap().len(), 1);
        // The table CHECK constraints reject out-of-range values.
        let bad = CreditCard {
            billing_day_of_month: 32,
            ..cards[1].clone()
        };
        assert!(repo.upsert_card(&bad).is_err());
    }

    #[test]
    fn pots_sort_by_name_and_deleting_one_removes_its_channel() {
        let repo = repo();
        for (id, name) in [
            ("p-b", "Beta"),
            ("p-a", "Alpha"),
            ("p-up", "Zeta"),
            ("p-lc", "alpha"),
        ] {
            repo.upsert_pot(&SavingsPot {
                id: id.into(),
                name: name.into(),
                balance: 5.0,
                as_of: "2026-01-01".into(),
            })
            .unwrap();
        }
        let names: Vec<_> = repo
            .list_pots()
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        // BINARY collation: upper case sorts before lower case.
        assert_eq!(names, vec!["Alpha", "Beta", "Zeta", "alpha"]);

        repo.upsert_ledger(&entry("l-on", "savings:p-a")).unwrap();
        repo.upsert_ledger(&entry("l-off", "bank")).unwrap();
        repo.upsert_recurring(&template("r-on", "savings:p-a", Cadence::MonthlyPrediction))
            .unwrap();
        repo.upsert_recurring(&template("r-off", "bank", Cadence::MonthlyPrediction))
            .unwrap();
        repo.delete_pot("p-a").unwrap();
        assert_eq!(repo.list_pots().unwrap().len(), 3);
        let ledger: Vec<_> = repo
            .list_ledger()
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(ledger, vec!["l-off"]);
        let recurring: Vec<_> = repo
            .list_recurring()
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(recurring, vec!["r-off"]);
        // Deleting a missing pot is not an error.
        repo.delete_pot("nope").unwrap();
    }

    #[test]
    fn recurring_round_trips_every_cadence_and_manages_skips() {
        let repo = repo();
        let mut monthly = template(
            "r1",
            "bank",
            Cadence::Monthly {
                day: 31,
                month_end_policy: "clamp".into(),
            },
        );
        monthly.end_date = Some("2026-12-31".into());
        monthly.full_price = Some(0.0);
        repo.upsert_recurring(&monthly).unwrap();
        repo.upsert_recurring(&template("r2", "cc:c1", Cadence::Weekly { day_of_week: 3 }))
            .unwrap();
        repo.upsert_recurring(&template("r3", "bank", Cadence::MonthlyPrediction))
            .unwrap();
        assert!(repo.add_skip("r1", "2026-03-31").unwrap());
        assert!(repo.add_skip("r1", "2026-01-31").unwrap());
        assert!(!repo.add_skip("r1", "2026-01-31").unwrap());

        let listed = repo.list_recurring().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].skips, vec!["2026-01-31", "2026-03-31"]);
        assert_eq!(listed[0].full_price, Some(0.0));
        assert_eq!(listed[0].end_date.as_deref(), Some("2026-12-31"));
        assert_eq!(listed[1].cadence, Cadence::Weekly { day_of_week: 3 });
        assert_eq!(listed[2].cadence, Cadence::MonthlyPrediction);
        assert!(listed[1].skips.is_empty());

        // Upserting a template leaves its skips alone.
        repo.upsert_recurring(&RecurringTemplate {
            description: "changed".into(),
            ..monthly.clone()
        })
        .unwrap();
        assert_eq!(repo.list_recurring().unwrap()[0].skips.len(), 2);

        assert!(repo.remove_skip("r1", "2026-01-31").unwrap());
        assert!(!repo.remove_skip("r1", "2026-01-31").unwrap());
        repo.delete_recurring("r1").unwrap();
        let skip_rows: i64 = repo
            .connection()
            .query_row("SELECT COUNT(*) FROM recurring_skip", [], |row| row.get(0))
            .unwrap();
        assert_eq!(skip_rows, 0, "skips cascade with their template");
    }

    #[test]
    fn ledger_constraints_and_override_lookup() {
        let repo = repo();
        repo.upsert_recurring(&template("r1", "bank", Cadence::MonthlyPrediction))
            .unwrap();
        let mut over = entry("o1", "bank");
        over.recurring_id = Some("r1".into());
        over.occurrence_key = Some("r1@2026-02-03".into());
        over.status = "cleared".into();
        repo.upsert_ledger(&over).unwrap();
        assert_eq!(
            repo.find_recurring_override("r1", "2026-02-03").unwrap(),
            Some(("o1".to_string(), "cleared".to_string()))
        );
        assert_eq!(
            repo.find_recurring_override("r1", "2026-02-04").unwrap(),
            None
        );

        // `recurring_id` and `occurrence_key` must be both set or both null.
        let mut half = entry("o2", "bank");
        half.recurring_id = Some("r1".into());
        assert!(repo.upsert_ledger(&half).is_err());

        // A reference to a missing template is a foreign-key violation (surfaces as a 500).
        let mut dangling = entry("o3", "bank");
        dangling.recurring_id = Some("missing".into());
        dangling.occurrence_key = Some("missing@2026-02-03".into());
        let err = repo.upsert_ledger(&dangling).unwrap_err();
        assert_eq!(
            crate::error::sqlite_message(&err),
            "FOREIGN KEY constraint failed"
        );

        // Deleting the template cascades to its overrides.
        repo.delete_recurring("r1").unwrap();
        assert!(repo.list_ledger().unwrap().is_empty());
    }

    #[test]
    fn settings_default_then_round_trip_with_budget_and_url() {
        let repo = repo();
        assert_eq!(repo.get_settings().unwrap(), Settings::defaults());
        assert_eq!(
            repo.get_settings().unwrap().spending_budget,
            BudgetSlot::Absent
        );

        let mut settings = Settings::defaults();
        settings.threshold = 1.5;
        settings.timezone = "UTC".into();
        settings.horizon_months = 3;
        settings.workbook_url = Some("  https://example.invalid/book  ".into());
        settings.esop_stock_symbol = "  ".into();
        repo.upsert_settings(&settings).unwrap();
        let stored = repo.get_settings().unwrap();
        assert_eq!(stored.spending_budget, BudgetSlot::Null);
        assert_eq!(
            stored.workbook_url.as_deref(),
            Some("https://example.invalid/book")
        );
        assert_eq!(stored.esop_stock_symbol, "MSFT");
        assert_eq!(stored.horizon_months, 3);

        settings.workbook_url = Some("   ".into());
        settings.spending_budget = BudgetSlot::Set(SpendingBudget {
            monthly_allowance: 90.01,
            remaining: 30.02,
            as_of: "2026-05-01".into(),
        });
        repo.upsert_settings(&settings).unwrap();
        let stored = repo.get_settings().unwrap();
        assert_eq!(stored.workbook_url, None);
        assert_eq!(
            stored.spending_budget,
            BudgetSlot::Set(SpendingBudget {
                monthly_allowance: 90.01,
                remaining: 30.02,
                as_of: "2026-05-01".into(),
            })
        );

        // Clearing the budget nulls all three columns (the table CHECK needs them together).
        settings.spending_budget = BudgetSlot::Null;
        repo.upsert_settings(&settings).unwrap();
        assert_eq!(
            repo.get_settings().unwrap().spending_budget,
            BudgetSlot::Null
        );
    }

    #[test]
    fn snapshot_collects_everything() {
        let repo = repo();
        repo.upsert_account(&Account {
            bank_balance: 1.0,
            as_of: "2026-01-01".into(),
        })
        .unwrap();
        repo.upsert_ledger(&entry("l1", "bank")).unwrap();
        let snapshot = repo.snapshot().unwrap();
        assert_eq!(snapshot.account.bank_balance, 1.0);
        assert_eq!(snapshot.ledger.len(), 1);
        assert!(
            snapshot.cards.is_empty() && snapshot.pots.is_empty() && snapshot.recurring.is_empty()
        );
    }
}
