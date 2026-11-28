//! Port of `packages/shared/src/forecast/pipeline.ts`.
//!
//! Dates stay raw strings: comparisons use JS string order and the date helpers
//! reproduce the TS `Date.UTC` arithmetic, so shape-valid but calendar-invalid
//! input such as `2026-02-30` behaves exactly as in Node. Statements run in the
//! TS order so the first error raised (and its message) matches too.

use crate::{
    budget::{project_spending_budget, spending_budget_allocations},
    dates::{
        add_days, add_months, clamp_day_in_month, compare_iso, first_billing_day_on_or_after,
        first_billing_day_strictly_after, format_iso, monthly_prediction_date, parse_iso,
        weekday_of_iso,
    },
    model::*,
    payments::{installment_final_payment, installment_per_payment, scheduled_payment_count},
    round_cents, CoreError,
};
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

const ANCHOR_DAY_OF_MONTH: u32 = 10;
const WEEKLY_EXPANSION_LIMIT: u32 = 20_000;

fn gt(a: &str, b: &str) -> bool {
    compare_iso(a, b).is_gt()
}

fn lt(a: &str, b: &str) -> bool {
    compare_iso(a, b).is_lt()
}

fn validate_not_future(date: &str, today: &str, what: &str) -> Result<(), CoreError> {
    if gt(date, today) {
        return Err(CoreError(format!(
            "{what} asOf must not be in the future (got {date}, today={today})"
        )));
    }
    Ok(())
}

fn assert_billing_day(day: u32, ctx: &str) -> Result<(), CoreError> {
    if !(1..=31).contains(&day) {
        return Err(CoreError(format!("{ctx}: invalid day-of-month {day}")));
    }
    Ok(())
}

/// First date `>= from` whose weekday is `day_of_week` (0 = Sunday).
fn first_weekday_on_or_after(from: &IsoDate, day_of_week: u32) -> Result<IsoDate, CoreError> {
    let diff = (i64::from(day_of_week) - i64::from(weekday_of_iso(from)?) + 7) % 7;
    if diff == 0 {
        Ok(from.clone())
    } else {
        add_days(from, diff)
    }
}

/// The most recent anchor day (the 10th) on or before `today`.
fn current_period_anchor_start(today: &str) -> Result<IsoDate, CoreError> {
    let p = parse_iso(today)?;
    let anchor = f64::from(ANCHOR_DAY_OF_MONTH);
    if p.d >= ANCHOR_DAY_OF_MONTH {
        return Ok(format_iso(f64::from(p.y), f64::from(p.m), anchor));
    }
    let prev = add_months(&format_iso(f64::from(p.y), f64::from(p.m), 1.0), -1)?;
    let prev = parse_iso(&prev)?;
    Ok(format_iso(f64::from(prev.y), f64::from(prev.m), anchor))
}

fn next_monthly_occurrence(current: &str, day: u32) -> Result<IsoDate, CoreError> {
    let next = parse_iso(&add_months(current, 1)?)?;
    let (y, m) = (f64::from(next.y), f64::from(next.m));
    Ok(format_iso(y, m, clamp_day_in_month(y, m, f64::from(day))?))
}

/// All virtual recurring occurrences within `[start_date, end_date]`.
///
/// Calendar-invalid dates are compared and emitted raw like the TS, so a probe
/// such as the skip route's `start == end == "2026-02-30"` returns `Ok`, with or
/// without a match, exactly where Node does.
pub fn generate_virtual_occurrences(
    templates: &[RecurringTemplate],
    start_date: &IsoDate,
    end_date: &IsoDate,
) -> Result<Vec<LedgerEntry>, CoreError> {
    let mut out = Vec::new();
    for t in templates {
        let tpl_end = t.end_date.as_ref().unwrap_or(end_date);
        let effective_end = if lt(tpl_end, end_date) {
            tpl_end
        } else {
            end_date
        };
        if gt(&t.start_date, effective_end) {
            continue;
        }

        let skips: HashSet<&str> = t.skips.iter().flatten().map(IsoDate::as_str).collect();

        // Installments split `fullPrice` across the scheduled payments; the final
        // occurrence absorbs the rounding remainder.
        let installment_count = match (t.full_price, &t.cadence, &t.end_date) {
            (Some(_), Cadence::Monthly { .. }, Some(_)) => scheduled_payment_count(t)?,
            _ => None,
        };
        let installment = match (installment_count, t.full_price) {
            (Some(count), Some(full_price)) if count >= 1 => Some((
                installment_per_payment(full_price, count)?,
                installment_final_payment(full_price, count)?,
            )),
            _ => None,
        };
        let (per_payment, final_payment) = installment.unwrap_or((t.amount, t.amount));

        let mut emit = |date: &IsoDate| {
            if skips.contains(date.as_str()) || lt(date, start_date) {
                return;
            }
            let is_final = installment.is_some() && t.end_date.as_deref() == Some(date.as_str());
            out.push(LedgerEntry {
                id: format!("virtual:{}:{date}", t.id),
                description: t.description.clone(),
                amount: if is_final { final_payment } else { per_payment },
                channel: t.channel.clone(),
                date: date.clone(),
                status: EntryStatus::Pending,
                recurring_id: Some(t.id.clone()),
                occurrence_key: Some(occurrence_key_of(&t.id, date)),
            });
        };

        match t.cadence {
            Cadence::Monthly { day, .. } => {
                assert_billing_day(day, &format!("recurring {}", t.id))?;
                let start = parse_iso(&t.start_date)?;
                let (y, m) = (f64::from(start.y), f64::from(start.m));
                let mut cur = format_iso(y, m, clamp_day_in_month(y, m, f64::from(day))?);
                if lt(&cur, &t.start_date) {
                    cur = next_monthly_occurrence(&cur, day)?;
                }
                while !gt(&cur, effective_end) {
                    emit(&cur);
                    cur = next_monthly_occurrence(&cur, day)?;
                }
            }
            Cadence::MonthlyPrediction => {
                let mut cur = monthly_prediction_date(&t.start_date)?;
                if lt(&cur, &t.start_date) {
                    cur = monthly_prediction_date(&add_months(&t.start_date, 1)?)?;
                }
                while !gt(&cur, effective_end) {
                    emit(&cur);
                    cur = monthly_prediction_date(&add_months(&cur, 1)?)?;
                }
            }
            Cadence::Weekly { day_of_week } => {
                if day_of_week > 6 {
                    return Err(CoreError(format!(
                        "recurring {}: invalid dayOfWeek {day_of_week}",
                        t.id
                    )));
                }
                let mut cur = first_weekday_on_or_after(&t.start_date, day_of_week)?;
                let mut guard = 0;
                while !gt(&cur, effective_end) {
                    emit(&cur);
                    cur = add_days(&cur, 7)?;
                    guard += 1;
                    if guard > WEEKLY_EXPANSION_LIMIT {
                        return Err(CoreError(format!(
                            "recurring {}: weekly expansion runaway",
                            t.id
                        )));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Drop overridden and skipped occurrences, then keep pending entries dated
/// strictly after their channel's snapshot (`asOf`).
pub fn merge_with_overrides(
    virtuals: &[LedgerEntry],
    persisted: &[LedgerEntry],
    account: &Account,
    cards: &[CreditCard],
    templates: &[RecurringTemplate],
    pots: &[SavingsPot],
) -> Result<Vec<LedgerEntry>, CoreError> {
    for e in persisted {
        if e.recurring_id.is_none() != e.occurrence_key.is_none() {
            return Err(CoreError(format!(
                "ledger entry {}: recurringId and occurrenceKey must be both set or both null",
                e.id
            )));
        }
    }

    let skipped_keys: HashSet<String> = templates
        .iter()
        .flat_map(|t| {
            t.skips
                .iter()
                .flatten()
                .map(move |date| occurrence_key_of(&t.id, date))
        })
        .collect();
    let override_keys: HashSet<&str> = persisted
        .iter()
        .filter_map(|e| e.occurrence_key.as_deref())
        .filter(|key| !skipped_keys.contains(*key))
        .collect();
    let card_by_id: HashMap<&str, &CreditCard> = cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let pot_by_id: HashMap<&str, &SavingsPot> = pots.iter().map(|p| (p.id.as_str(), p)).collect();

    let keep = |e: &LedgerEntry| -> Result<bool, CoreError> {
        if e.status != EntryStatus::Pending {
            return Ok(false);
        }
        match &e.channel {
            Channel::Bank => Ok(gt(&e.date, &account.as_of)),
            Channel::Savings(pot_id) => {
                let pot = pot_by_id.get(pot_id.as_str()).ok_or_else(|| {
                    CoreError(format!(
                        "ledger entry {}: unknown savings pot {pot_id}",
                        e.id
                    ))
                })?;
                // Keep the transfer while either leg is still ahead of its snapshot.
                let earliest = if lt(&pot.as_of, &account.as_of) {
                    &pot.as_of
                } else {
                    &account.as_of
                };
                Ok(gt(&e.date, earliest))
            }
            Channel::Card(card_id) => {
                let card = card_by_id.get(card_id.as_str()).ok_or_else(|| {
                    CoreError(format!("ledger entry {}: unknown card {card_id}", e.id))
                })?;
                let snapshot = if card.is_debit() {
                    &account.as_of
                } else {
                    &card.as_of
                };
                Ok(gt(&e.date, snapshot))
            }
        }
    };

    let mut merged = Vec::new();
    for v in virtuals {
        let overridden = v
            .occurrence_key
            .as_deref()
            .is_some_and(|key| !key.is_empty() && override_keys.contains(key));
        if !overridden && keep(v)? {
            merged.push(v.clone());
        }
    }
    for p in persisted {
        let skipped = p
            .occurrence_key
            .as_deref()
            .is_some_and(|key| !key.is_empty() && skipped_keys.contains(key));
        if !skipped && keep(p)? {
            merged.push(p.clone());
        }
    }
    Ok(merged)
}

#[derive(Default)]
struct CardBillBucket<'a> {
    entries: Vec<&'a LedgerEntry>,
    accounted_entries: Vec<&'a LedgerEntry>,
    opening_debit: f64,
}

fn push_bank(
    bank_by_date: &mut IndexMap<IsoDate, Vec<ProjectionCharge>>,
    date: IsoDate,
    charge: ProjectionCharge,
) {
    bank_by_date.entry(date).or_default().push(charge);
}

fn owned(entries: &[&LedgerEntry]) -> Vec<LedgerEntry> {
    entries.iter().map(|&e| e.clone()).collect()
}

fn ledger_source(e: &LedgerEntry, pot_id: Option<String>) -> ChargeSource {
    let truthy = |value: &Option<String>| value.clone().filter(|s| !s.is_empty());
    ChargeSource::Ledger {
        entry_id: e.id.clone(),
        recurring_id: truthy(&e.recurring_id),
        occurrence_key: truthy(&e.occurrence_key),
        pot_id,
    }
}

fn bank_charge(e: &LedgerEntry, pot_id: Option<String>) -> ProjectionCharge {
    ProjectionCharge {
        description: e.description.clone(),
        amount: e.amount,
        source: ledger_source(e, pot_id),
    }
}

fn daily_projection(
    date: &IsoDate,
    balance: f64,
    delta: f64,
    charges: Vec<ProjectionCharge>,
) -> Result<DailyProjection, CoreError> {
    let is_anchor = parse_iso(date)?.d == ANCHOR_DAY_OF_MONTH;
    Ok(DailyProjection {
        date: date.clone(),
        balance,
        delta,
        charges,
        is_anchor,
    })
}

/// Project daily bank, card and savings-pot balances from `account.as_of`
/// through `horizonMonths` after the visible start.
pub fn project(
    effective: &[LedgerEntry],
    account: &Account,
    cards: &[CreditCard],
    settings: &Settings,
    today: &IsoDate,
    installment_ids: &HashSet<&str>,
    pots: &[SavingsPot],
) -> Result<ForecastResult, CoreError> {
    validate_not_future(&account.as_of, today, "account")?;
    for c in cards {
        let ctx = format!("card {}", c.id);
        validate_not_future(&c.as_of, today, &ctx)?;
        assert_billing_day(c.billing_day_of_month, &ctx)?;
    }
    for p in pots {
        validate_not_future(&p.as_of, today, &format!("savings pot {}", p.id))?;
    }

    let visible_start = (if gt(&account.as_of, today) {
        &account.as_of
    } else {
        today
    })
    .clone();
    let walk_start = &account.as_of;
    let end_date = add_months(&visible_start, settings.horizon_months)?;

    let mut bank_by_date: IndexMap<IsoDate, Vec<ProjectionCharge>> = IndexMap::new();
    let mut cc_by_card_bill_date: IndexMap<&str, IndexMap<IsoDate, Vec<&LedgerEntry>>> =
        IndexMap::new();

    if let Some(budget) = &settings.spending_budget {
        validate_not_future(&budget.as_of, today, "spending budget")?;
        // Elapsed estimates age the allowance, not the recorded bank balance.
        for allocation in spending_budget_allocations(budget, &add_days(today, 1)?, &end_date)? {
            if allocation.amount == 0.0 {
                continue;
            }
            push_bank(
                &mut bank_by_date,
                allocation.date,
                ProjectionCharge {
                    description: "Extra spending allowance".into(),
                    amount: -allocation.amount,
                    source: ChargeSource::SpendingBudget,
                },
            );
        }
    }

    let card_by_id: HashMap<&str, &CreditCard> = cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let pot_by_id: HashMap<&str, &SavingsPot> = pots.iter().map(|p| (p.id.as_str(), p)).collect();

    for e in effective {
        if e.status != EntryStatus::Pending || gt(&e.date, &end_date) {
            continue;
        }
        match &e.channel {
            Channel::Bank => {
                if gt(&e.date, walk_start) {
                    push_bank(&mut bank_by_date, e.date.clone(), bank_charge(e, None));
                }
            }
            Channel::Savings(pot_id) => {
                if !pot_by_id.contains_key(pot_id.as_str()) {
                    return Err(CoreError(format!(
                        "unknown savings pot {pot_id} on entry {}",
                        e.id
                    )));
                }
                if gt(&e.date, walk_start) {
                    let charge = bank_charge(e, Some(pot_id.clone()));
                    push_bank(&mut bank_by_date, e.date.clone(), charge);
                }
            }
            Channel::Card(card_id) => {
                let card = card_by_id.get(card_id.as_str()).ok_or_else(|| {
                    CoreError(format!("unknown card {card_id} on entry {}", e.id))
                })?;
                if card.is_debit() {
                    if gt(&e.date, walk_start) {
                        push_bank(&mut bank_by_date, e.date.clone(), bank_charge(e, None));
                    }
                    continue;
                }
                let bill_date = first_billing_day_on_or_after(&e.date, card.billing_day_of_month)?;
                if lt(&bill_date, walk_start) || gt(&bill_date, &end_date) {
                    continue;
                }
                cc_by_card_bill_date
                    .entry(card_id.as_str())
                    .or_default()
                    .entry(bill_date)
                    .or_default()
                    .push(e);
            }
        }
    }

    // The opening bill settles `currentDebit`: the first bill strictly after `asOf`.
    let mut opening_bill_date_by_card: HashMap<&str, IsoDate> = HashMap::new();
    for card in cards.iter().filter(|c| !c.is_debit()) {
        let bill_date = first_billing_day_strictly_after(&card.as_of, card.billing_day_of_month)?;
        opening_bill_date_by_card.insert(card.id.as_str(), bill_date);
    }
    // Fixed-term installment occurrences on the opening bill are already part of
    // a non-zero `currentDebit`.
    let is_accounted = |card: &CreditCard, bill_date: &str, entry: &LedgerEntry| {
        card.current_debit != 0.0
            && opening_bill_date_by_card
                .get(card.id.as_str())
                .is_some_and(|opening| opening.as_str() == bill_date)
            && entry
                .recurring_id
                .as_deref()
                .is_some_and(|id| installment_ids.contains(id))
    };

    let mut card_bills: IndexMap<&str, IndexMap<IsoDate, CardBillBucket>> = IndexMap::new();
    for card in cards {
        if card.is_debit() || card.current_debit == 0.0 {
            continue;
        }
        let bill_date = first_billing_day_strictly_after(&card.as_of, card.billing_day_of_month)?;
        if lt(&bill_date, walk_start) || gt(&bill_date, &end_date) {
            continue;
        }
        let bucket = card_bills
            .entry(card.id.as_str())
            .or_default()
            .entry(bill_date)
            .or_default();
        bucket.opening_debit += card.current_debit;
    }
    for (card_id, per_date) in &cc_by_card_bill_date {
        let card = card_by_id.get(card_id).copied();
        for (bill_date, entries) in per_date {
            let bucket = card_bills
                .entry(*card_id)
                .or_default()
                .entry(bill_date.clone())
                .or_default();
            for &e in entries {
                if card.is_some_and(|c| is_accounted(c, bill_date.as_str(), e)) {
                    bucket.accounted_entries.push(e);
                } else {
                    bucket.entries.push(e);
                }
            }
        }
    }
    for (card_id, per_date) in &card_bills {
        let Some(card) = card_by_id.get(card_id) else {
            continue;
        };
        for (bill_date, bucket) in per_date {
            let entries_total = bucket.entries.iter().fold(0.0, |sum, e| sum + e.amount);
            let mut parts = Vec::new();
            if bucket.opening_debit > 0.0 {
                parts.push("opening balance".to_owned());
            }
            let count = bucket.entries.len();
            if count > 0 {
                parts.push(format!(
                    "{count} charge{}",
                    if count == 1 { "" } else { "s" }
                ));
            }
            let summary = if parts.is_empty() {
                "0 charges".to_owned()
            } else {
                parts.join(" + ")
            };
            push_bank(
                &mut bank_by_date,
                bill_date.clone(),
                ProjectionCharge {
                    description: format!("Credit card bill ({}, {summary})", card.name),
                    amount: entries_total - bucket.opening_debit,
                    source: ChargeSource::CcBill {
                        card_id: (*card_id).to_owned(),
                        billed_entries: owned(&bucket.entries),
                        accounted_entries: owned(&bucket.accounted_entries),
                    },
                },
            );
        }
    }

    // Walk from the snapshot so charges between asOf and today reach today's
    // balance; days before the visible start but inside the current anchor
    // period are reported separately.
    let period_start = current_period_anchor_start(today)?;
    let mut days = Vec::new();
    let mut prior_days = Vec::new();
    let mut balance = account.bank_balance;
    let mut cur = walk_start.clone();
    while !gt(&cur, &end_date) {
        let charges = bank_by_date.get(&cur).cloned().unwrap_or_default();
        let delta = charges.iter().fold(0.0, |sum, c| sum + c.amount);
        balance += delta;
        if settings.spending_budget.is_some() {
            balance = round_cents(balance);
        }
        if !lt(&cur, &visible_start) {
            days.push(daily_projection(&cur, balance, delta, charges)?);
        } else if !lt(&cur, &period_start) {
            prior_days.push(daily_projection(&cur, balance, delta, charges)?);
        }
        cur = add_days(&cur, 1)?;
    }

    let mut min_balance = f64::INFINITY;
    let mut min_balance_date = visible_start.clone();
    for day in &days {
        if day.balance < min_balance {
            min_balance = day.balance;
            min_balance_date = day.date.clone();
        }
    }
    let status = if min_balance < settings.threshold {
        ForecastStatus::Breach
    } else if min_balance < settings.threshold * 1.2 {
        ForecastStatus::Warning
    } else {
        ForecastStatus::Safe
    };

    // Outstanding rises on each charge date and resets on billing days.
    let mut cc_charges_by_card_date: HashMap<&str, HashMap<&str, f64>> = HashMap::new();
    for e in effective {
        if e.status != EntryStatus::Pending {
            continue;
        }
        let Channel::Card(card_id) = &e.channel else {
            continue;
        };
        let card = card_by_id.get(card_id.as_str()).copied();
        if card.is_some_and(CreditCard::is_debit) {
            continue;
        }
        if let Some(card) = card {
            let bill_date = first_billing_day_on_or_after(&e.date, card.billing_day_of_month)?;
            if is_accounted(card, bill_date.as_str(), e) {
                continue;
            }
        }
        let per_date = cc_charges_by_card_date.entry(card_id.as_str()).or_default();
        let total = per_date.entry(e.date.as_str()).or_insert(0.0);
        *total += e.amount.abs();
    }

    let mut card_forecasts = Vec::with_capacity(cards.len());
    for card in cards {
        let is_debit = card.is_debit();
        let snapshot_debit = if is_debit { 0.0 } else { card.current_debit };
        let per_date = cc_charges_by_card_date.get(card.id.as_str());
        let mut outstanding = snapshot_debit;
        let mut opening_debit = snapshot_debit;
        let mut day_list = Vec::new();
        let mut cur = walk_start.clone();
        while !gt(&cur, &end_date) {
            outstanding += per_date
                .and_then(|m| m.get(cur.as_str()))
                .copied()
                .unwrap_or(0.0);
            let day_of_month = parse_iso(&cur)?.d;
            let is_billing_day = !is_debit && day_of_month == card.billing_day_of_month;
            // The bill is paid at the end of its billing day.
            if is_billing_day && gt(&cur, &card.as_of) {
                outstanding = 0.0;
            }
            if !lt(&cur, &visible_start) {
                if day_list.is_empty() {
                    opening_debit = outstanding;
                }
                day_list.push(CardDailyBalance {
                    date: cur.clone(),
                    outstanding,
                    is_billing_day,
                });
            }
            cur = add_days(&cur, 1)?;
        }
        card_forecasts.push(CardForecast {
            card_id: card.id.clone(),
            name: card.name.clone(),
            billing_day_of_month: card.billing_day_of_month,
            as_of: card.as_of.clone(),
            snapshot_debit,
            opening_debit,
            days: day_list,
        });
    }

    // A pot moves opposite to the bank leg of each transfer.
    let mut pot_moves_by_date: HashMap<&str, HashMap<&str, f64>> = HashMap::new();
    for e in effective {
        if e.status != EntryStatus::Pending {
            continue;
        }
        let Channel::Savings(pot_id) = &e.channel else {
            continue;
        };
        if gt(&e.date, &end_date) {
            continue;
        }
        let per_date = pot_moves_by_date.entry(pot_id.as_str()).or_default();
        let total = per_date.entry(e.date.as_str()).or_insert(0.0);
        *total -= e.amount;
    }

    let mut pot_forecasts = Vec::with_capacity(pots.len());
    for pot in pots {
        let per_date = pot_moves_by_date.get(pot.id.as_str());
        let mut balance = pot.balance;
        let mut opening_balance = pot.balance;
        let mut day_list = Vec::new();
        // Start at the earlier snapshot so movements between the two are kept.
        let mut cur = (if lt(&pot.as_of, walk_start) {
            &pot.as_of
        } else {
            walk_start
        })
        .clone();
        while !gt(&cur, &end_date) {
            // Movements on or before the pot's `asOf` are already in its balance.
            let delta = if gt(&cur, &pot.as_of) {
                per_date
                    .and_then(|m| m.get(cur.as_str()))
                    .copied()
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            balance += delta;
            if !lt(&cur, &visible_start) {
                if day_list.is_empty() {
                    opening_balance = balance;
                }
                day_list.push(PotDailyBalance {
                    date: cur.clone(),
                    balance,
                    delta,
                });
            }
            cur = add_days(&cur, 1)?;
        }
        pot_forecasts.push(PotForecast {
            pot_id: pot.id.clone(),
            name: pot.name.clone(),
            as_of: pot.as_of.clone(),
            snapshot_balance: pot.balance,
            opening_balance,
            closing_balance: balance,
            contributed_in_window: round_cents(balance - opening_balance),
            days: day_list,
        });
    }

    let spending_budget = settings
        .spending_budget
        .as_ref()
        .map(|budget| project_spending_budget(budget, today))
        .transpose()?;
    Ok(ForecastResult {
        start_date: visible_start,
        end_date,
        days,
        prior_days,
        status,
        min_balance,
        min_balance_date,
        cards: card_forecasts,
        pots: pot_forecasts,
        spending_budget,
        account: account.clone(),
    })
}

/// End to end: virtual occurrences, then overrides, then projection.
pub fn forecast(input: &ForecastInput) -> Result<ForecastResult, CoreError> {
    let pots = &input.pots;
    let visible_start = if gt(&input.account.as_of, &input.today) {
        &input.account.as_of
    } else {
        &input.today
    };
    let end_date = add_months(visible_start, input.settings.horizon_months)?;
    let card_virtual_start = input
        .cards
        .iter()
        .fold(&input.account.as_of, |start, card| {
            if !card.is_debit() && lt(&card.as_of, start) {
                &card.as_of
            } else {
                start
            }
        });
    // Pots snapshot independently, so an older pot `asOf` widens the window too.
    let virtual_start = pots.iter().fold(card_virtual_start, |start, pot| {
        if lt(&pot.as_of, start) {
            &pot.as_of
        } else {
            start
        }
    });
    let virtuals = generate_virtual_occurrences(&input.templates, virtual_start, &end_date)?;
    let effective = merge_with_overrides(
        &virtuals,
        &input.persisted,
        &input.account,
        &input.cards,
        &input.templates,
        pots,
    )?;
    // Fixed-term installments may already be folded into a card's currentDebit.
    let installment_ids: HashSet<&str> = input
        .templates
        .iter()
        .filter(|t| t.end_date.is_some())
        .map(|t| t.id.as_str())
        .collect();
    project(
        &effective,
        &input.account,
        &input.cards,
        &input.settings,
        &input.today,
        &installment_ids,
        pots,
    )
}
