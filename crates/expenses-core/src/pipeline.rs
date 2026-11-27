use crate::{budget, dates::*, model::*, payments::*, round_cents, CoreError};
use chrono::Datelike;
use indexmap::IndexMap;
use std::collections::{HashMap, HashSet};

pub fn generate_virtual_occurrences(
    templates: &[RecurringTemplate],
    start: IsoDate,
    end: IsoDate,
) -> Result<Vec<LedgerEntry>, CoreError> {
    let mut entries = Vec::new();
    for t in templates {
        let last = end.min(t.end_date.unwrap_or(end));
        if t.start_date > last {
            continue;
        }
        match t.cadence {
            Cadence::Monthly { day, .. } if !(1..=31).contains(&day) => {
                return Err(CoreError(format!(
                    "recurring {}: invalid day-of-month {day}",
                    t.id
                )))
            }
            Cadence::Weekly { day_of_week } if day_of_week > 6 => {
                return Err(CoreError(format!(
                    "recurring {}: invalid dayOfWeek {day_of_week}",
                    t.id
                )))
            }
            _ => {}
        }
        let (mut per, mut final_amount) = (t.amount, t.amount);
        if let (Some(price), Cadence::Monthly { .. }, Some(_)) =
            (t.full_price, t.cadence, t.end_date)
        {
            if let Some(count) = scheduled_payment_count(t)?.filter(|n| *n > 0) {
                per = installment_per_payment(price, count)?;
                final_amount = installment_final_payment(price, count)?;
            }
        }
        let mut date = first_on_or_after(t.start_date, &t.cadence)?;
        let skips: HashSet<_> = t.skips.iter().flatten().copied().collect();
        let mut count = 0;
        while date <= last {
            if date >= start && !skips.contains(&date) {
                entries.push(LedgerEntry {
                    id: format!("virtual:{}:{date}", t.id),
                    description: t.description.clone(),
                    amount: if Some(date) == t.end_date {
                        final_amount
                    } else {
                        per
                    },
                    channel: t.channel.clone(),
                    date,
                    status: EntryStatus::Pending,
                    recurring_id: Some(t.id.clone()),
                    occurrence_key: Some(occurrence_key_of(&t.id, date)),
                });
            }
            count += 1;
            if matches!(t.cadence, Cadence::Weekly { .. }) && count > 20_000 {
                return Err(CoreError(format!(
                    "recurring {}: weekly expansion runaway",
                    t.id
                )));
            }
            date = next(date, &t.cadence)?;
        }
    }
    Ok(entries)
}

pub fn merge_with_overrides(
    virtuals: &[LedgerEntry],
    persisted: &[LedgerEntry],
    account: &Account,
    cards: &[CreditCard],
    templates: &[RecurringTemplate],
    pots: &[SavingsPot],
) -> Result<Vec<LedgerEntry>, CoreError> {
    let skipped: HashSet<_> = templates
        .iter()
        .flat_map(|t| {
            t.skips
                .iter()
                .flatten()
                .map(|&date| occurrence_key_of(&t.id, date))
        })
        .collect();
    let mut overrides = HashSet::new();
    for e in persisted {
        if e.recurring_id.is_some() != e.occurrence_key.is_some() {
            return Err(CoreError(format!(
                "ledger entry {}: recurringId and occurrenceKey must be both set or both null",
                e.id
            )));
        }
        if let Some(key) = &e.occurrence_key {
            if !skipped.contains(key) {
                overrides.insert(key);
            }
        }
    }
    let by_card: HashMap<_, _> = cards.iter().map(|c| (&c.id, c)).collect();
    let by_pot: HashMap<_, _> = pots.iter().map(|p| (&p.id, p)).collect();
    let mut merged = Vec::new();
    let generated = virtuals.iter().filter(|e| {
        !e.occurrence_key
            .as_ref()
            .is_some_and(|k| overrides.contains(k))
    });
    let saved = persisted.iter().filter(|e| {
        !e.occurrence_key
            .as_ref()
            .is_some_and(|k| skipped.contains(k))
    });
    for e in generated
        .chain(saved)
        .filter(|e| e.status == EntryStatus::Pending)
    {
        let cutoff = match &e.channel {
            Channel::Bank => account.as_of,
            Channel::Savings(id) => account.as_of.min(
                by_pot
                    .get(id)
                    .ok_or_else(|| {
                        CoreError(format!("ledger entry {}: unknown savings pot {id}", e.id))
                    })?
                    .as_of,
            ),
            Channel::Card(id) => {
                let card = by_card.get(id).ok_or_else(|| {
                    CoreError(format!("ledger entry {}: unknown card {id}", e.id))
                })?;
                if card.is_debit() {
                    account.as_of
                } else {
                    card.as_of
                }
            }
        };
        if e.date > cutoff {
            merged.push(e.clone());
        }
    }
    Ok(merged)
}

fn check_snapshot(date: IsoDate, today: IsoDate, what: &str) -> Result<(), CoreError> {
    if date > today {
        return Err(CoreError(format!(
            "{what} asOf must not be in the future (got {date}, today={today})"
        )));
    }
    Ok(())
}

#[derive(Default)]
struct Bill {
    opening: f64,
    billed: Vec<LedgerEntry>,
    accounted: Vec<LedgerEntry>,
}

impl Bill {
    fn charge(self, card: &CreditCard) -> ProjectionCharge {
        let mut parts = Vec::new();
        if self.opening > 0.0 {
            parts.push("opening balance".into());
        }
        match self.billed.len() {
            0 if parts.is_empty() => parts.push("0 charges".into()),
            0 => {}
            1 => parts.push("1 charge".into()),
            n => parts.push(format!("{n} charges")),
        }
        ProjectionCharge {
            description: format!("Credit card bill ({}, {})", card.name, parts.join(" + ")),
            amount: self.billed.iter().fold(0.0, |sum, e| sum + e.amount) - self.opening,
            source: ChargeSource::CcBill {
                card_id: card.id.clone(),
                billed_entries: self.billed,
                accounted_entries: self.accounted,
            },
        }
    }
}

type MovementMap<'a> = HashMap<&'a str, HashMap<IsoDate, f64>>;

fn card_projection(
    card: &CreditCard,
    movements: &MovementMap<'_>,
    walk_start: IsoDate,
    visible_start: IsoDate,
    end: IsoDate,
) -> CardForecast {
    let snapshot_debit = if card.is_debit() {
        0.0
    } else {
        card.current_debit
    };
    let (mut outstanding, mut opening_debit) = (snapshot_debit, snapshot_debit);
    let moves = movements.get(card.id.as_str());
    let mut days = Vec::new();
    for date in walk_start.iter_days().take_while(|d| *d <= end) {
        outstanding += moves
            .and_then(|m| m.get(&date))
            .copied()
            .unwrap_or_default();
        // The TS daily outstanding flag compares the raw DOM; the actual bill
        // date (calculated separately) clamps in short months.
        let is_billing_day = !card.is_debit() && date.day() == card.billing_day_of_month;
        if is_billing_day && date > card.as_of {
            outstanding = 0.0;
        }
        if date >= visible_start {
            if days.is_empty() {
                opening_debit = outstanding;
            }
            days.push(CardDailyBalance {
                date,
                outstanding,
                is_billing_day,
            });
        }
    }
    CardForecast {
        card_id: card.id.clone(),
        name: card.name.clone(),
        billing_day_of_month: card.billing_day_of_month,
        as_of: card.as_of,
        snapshot_debit,
        opening_debit,
        days,
    }
}

fn pot_projection(
    pot: &SavingsPot,
    movements: &MovementMap<'_>,
    walk_start: IsoDate,
    visible_start: IsoDate,
    end: IsoDate,
) -> PotForecast {
    let (mut balance, mut opening_balance) = (pot.balance, pot.balance);
    let moves = movements.get(pot.id.as_str());
    let mut days = Vec::new();
    for date in walk_start
        .min(pot.as_of)
        .iter_days()
        .take_while(|d| *d <= end)
    {
        let delta = if date <= pot.as_of {
            0.0
        } else {
            moves
                .and_then(|m| m.get(&date))
                .copied()
                .unwrap_or_default()
        };
        balance += delta;
        if date >= visible_start {
            if days.is_empty() {
                opening_balance = balance;
            }
            days.push(PotDailyBalance {
                date,
                balance,
                delta,
            });
        }
    }
    PotForecast {
        pot_id: pot.id.clone(),
        name: pot.name.clone(),
        as_of: pot.as_of,
        snapshot_balance: pot.balance,
        opening_balance,
        closing_balance: balance,
        contributed_in_window: round_cents(balance - opening_balance),
        days,
    }
}

pub fn project(
    effective: &[LedgerEntry],
    account: &Account,
    cards: &[CreditCard],
    settings: &Settings,
    today: IsoDate,
    installment_ids: &HashSet<&str>,
    pots: &[SavingsPot],
) -> Result<ForecastResult, CoreError> {
    check_snapshot(account.as_of, today, "account")?;
    for c in cards {
        check_snapshot(c.as_of, today, &format!("card {}", c.id))?;
        if !(1..=31).contains(&c.billing_day_of_month) {
            return Err(CoreError(format!(
                "card {}: invalid day-of-month {}",
                c.id, c.billing_day_of_month
            )));
        }
    }
    for p in pots {
        check_snapshot(p.as_of, today, &format!("savings pot {}", p.id))?;
    }
    let start = account.as_of;
    let end = add_months(today, settings.horizon_months)?;
    if end < today {
        return Err(CoreError("negative forecast horizon".into()));
    }
    let mut bank: HashMap<IsoDate, Vec<ProjectionCharge>> = HashMap::new();
    if let Some(b) = &settings.spending_budget {
        check_snapshot(b.as_of, today, "spending budget")?;
        for a in budget::spending_budget_allocations(b, add_days(today, 1)?, end)? {
            if a.amount != 0.0 {
                bank.entry(a.date).or_default().push(ProjectionCharge {
                    description: "Extra spending allowance".into(),
                    amount: -a.amount,
                    source: ChargeSource::SpendingBudget,
                });
            }
        }
    }

    let by_card: HashMap<_, _> = cards.iter().map(|c| (c.id.as_str(), c)).collect();
    let pot_ids: HashSet<_> = pots.iter().map(|p| p.id.as_str()).collect();
    let mut opening_dates = HashMap::new();
    // JS Map order is visible: cards seeded with opening debit first, then
    // remaining cards in first-effective-entry order (not sorted by id).
    let mut bills: IndexMap<&str, IndexMap<IsoDate, Bill>> = IndexMap::new();
    for c in cards.iter().filter(|c| !c.is_debit()) {
        let date = first_billing_day_strictly_after(c.as_of, c.billing_day_of_month)?;
        opening_dates.insert(c.id.as_str(), date);
        if c.current_debit != 0.0 && date >= start && date <= end {
            bills
                .entry(&c.id)
                .or_default()
                .entry(date)
                .or_default()
                .opening += c.current_debit;
        }
    }
    let mut card_moves = MovementMap::new();
    let mut pot_moves = MovementMap::new();
    for e in effective
        .iter()
        .filter(|e| e.status == EntryStatus::Pending && e.date <= end)
    {
        let pot_id = match &e.channel {
            Channel::Bank => None,
            Channel::Savings(id) => {
                if !pot_ids.contains(id.as_str()) {
                    return Err(CoreError(format!(
                        "unknown savings pot {id} on entry {}",
                        e.id
                    )));
                }
                *pot_moves.entry(id).or_default().entry(e.date).or_default() -= e.amount;
                Some(id.clone())
            }
            Channel::Card(id) => {
                let card = by_card
                    .get(id.as_str())
                    .ok_or_else(|| CoreError(format!("unknown card {id} on entry {}", e.id)))?;
                if !card.is_debit() {
                    let date = first_billing_day_on_or_after(e.date, card.billing_day_of_month)?;
                    let accounted = card.current_debit != 0.0
                        && opening_dates.get(id.as_str()) == Some(&date)
                        && e.recurring_id
                            .as_deref()
                            .is_some_and(|r| installment_ids.contains(r));
                    if !accounted {
                        *card_moves.entry(id).or_default().entry(e.date).or_default() +=
                            e.amount.abs();
                    }
                    if date >= start && date <= end {
                        let bill = bills.entry(id).or_default().entry(date).or_default();
                        if accounted {
                            bill.accounted.push(e.clone());
                        } else {
                            bill.billed.push(e.clone());
                        }
                    }
                    continue;
                }
                None
            }
        };
        if e.date > start {
            bank.entry(e.date).or_default().push(ProjectionCharge {
                description: e.description.clone(),
                amount: e.amount,
                source: ChargeSource::Ledger {
                    entry_id: e.id.clone(),
                    recurring_id: e.recurring_id.clone().filter(|s| !s.is_empty()),
                    occurrence_key: e.occurrence_key.clone().filter(|s| !s.is_empty()),
                    pot_id,
                },
            });
        }
    }
    for (id, per_date) in bills {
        for (date, bill) in per_date {
            bank.entry(date).or_default().push(bill.charge(by_card[id]));
        }
    }

    let mut period_start = monthly_prediction_date(today);
    if period_start > today {
        period_start = add_months(period_start, -1)?;
    }
    let (mut days, mut prior_days) = (Vec::new(), Vec::new());
    let (mut balance, mut min_balance, mut min_balance_date) =
        (account.bank_balance, f64::INFINITY, today);
    for date in start.iter_days().take_while(|d| *d <= end) {
        let charges = bank.remove(&date).unwrap_or_default();
        let delta = charges.iter().fold(0.0, |sum, c| sum + c.amount);
        balance += delta;
        if settings.spending_budget.is_some() {
            balance = round_cents(balance);
        }
        let day = DailyProjection {
            date,
            balance,
            delta,
            charges,
            is_anchor: date.day() == PREDICTION_POSTING_DAY,
        };
        if date >= today {
            if balance < min_balance {
                min_balance = balance;
                min_balance_date = date;
            }
            days.push(day);
        } else if date >= period_start {
            prior_days.push(day);
        }
    }
    let status = if min_balance < settings.threshold {
        ForecastStatus::Breach
    } else if min_balance < settings.threshold * 1.2 {
        ForecastStatus::Warning
    } else {
        ForecastStatus::Safe
    };
    Ok(ForecastResult {
        start_date: today,
        end_date: end,
        days,
        prior_days,
        status,
        min_balance,
        min_balance_date,
        cards: cards
            .iter()
            .map(|c| card_projection(c, &card_moves, start, today, end))
            .collect(),
        pots: pots
            .iter()
            .map(|p| pot_projection(p, &pot_moves, start, today, end))
            .collect(),
        spending_budget: settings
            .spending_budget
            .as_ref()
            .map(|b| budget::project_spending_budget(b, today))
            .transpose()?,
        account: account.clone(),
    })
}

pub fn forecast(input: &ForecastInput) -> Result<ForecastResult, CoreError> {
    let end = add_months(
        input.today.max(input.account.as_of),
        input.settings.horizon_months,
    )?;
    let earliest = input
        .cards
        .iter()
        .filter(|c| !c.is_debit())
        .map(|c| c.as_of)
        .chain(input.pots.iter().map(|p| p.as_of))
        .fold(input.account.as_of, IsoDate::min);
    let virtuals = generate_virtual_occurrences(&input.templates, earliest, end)?;
    let merged = merge_with_overrides(
        &virtuals,
        &input.persisted,
        &input.account,
        &input.cards,
        &input.templates,
        &input.pots,
    )?;
    let installment_ids = input
        .templates
        .iter()
        .filter(|t| t.end_date.is_some())
        .map(|t| t.id.as_str())
        .collect();
    project(
        &merged,
        &input.account,
        &input.cards,
        &input.settings,
        input.today,
        &installment_ids,
        &input.pots,
    )
}
