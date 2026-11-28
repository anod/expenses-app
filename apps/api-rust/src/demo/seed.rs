//! Demo data builder (port of `demo/seed.ts`): a deterministic, realistic snapshot of the
//! domain state so the app can be demoed without exposing real finances.
//!
//! Everything is relative to a reference date, so the demo always looks fresh: recurring
//! templates start in the past, ledger entries are spread over recent and upcoming days and
//! the cards carry debt that falls due on the next billing day. All ids are prefixed `demo:`.
//!
//! Node derives the reference date from `new Date()` and reads it with the *local* getters, so
//! the date follows the process time zone. [`local_today`] reproduces that from the `TZ`
//! environment variable.

use crate::core_bridge;
use crate::model::{
    Account, Cadence, CreditCard, LedgerEntry, RecurringTemplate, SavingsPot, Settings,
    StateSnapshot,
};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};

pub const DEMO_PREFIX: &str = "demo:";

/// `YYYY-MM-DD` the way `isoDate` in `seed.ts` prints it.
pub fn iso_date(date: NaiveDate) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

/// `d.setDate(d.getDate() + days)`.
pub fn shift_days(base: NaiveDate, days: i64) -> NaiveDate {
    base + Duration::days(days)
}

/// `d.setMonth(d.getMonth() + months)`: the day of the month is kept and overflows into the
/// following month (2026-08-31 minus six months is 2026-03-03, not February 28th).
pub fn shift_months(base: NaiveDate, months: i32) -> NaiveDate {
    let total = base.year() * 12 + base.month0() as i32 + months;
    let year = total.div_euclid(12);
    let month = total.rem_euclid(12) as u32 + 1;
    let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(base);
    first + Duration::days(i64::from(base.day()) - 1)
}

/// The zone Node's `Date` getters would use: `TZ` when it names an IANA zone, otherwise UTC.
pub fn process_time_zone(tz_env: Option<&str>) -> String {
    let probe = Utc::now();
    match tz_env.map(|raw| raw.strip_prefix(':').unwrap_or(raw).trim()) {
        Some(name) if !name.is_empty() && core_bridge::today_in_zone(name, probe).is_ok() => {
            name.to_string()
        }
        _ => "UTC".to_string(),
    }
}

/// The calendar date `new Date()` would show in `zone` (an IANA name, `UTC` for anything else).
pub fn local_today(now: DateTime<Utc>, zone: &str) -> NaiveDate {
    core_bridge::today_in_zone(zone, now)
        .ok()
        .and_then(|text| NaiveDate::parse_from_str(&text, "%Y-%m-%d").ok())
        .unwrap_or_else(|| now.date_naive())
}

fn monthly(day: i64) -> Cadence {
    Cadence::Monthly {
        day,
        month_end_policy: "clamp".to_string(),
    }
}

struct Template<'a> {
    key: &'a str,
    description: &'a str,
    amount: f64,
    channel: String,
    cadence: Cadence,
}

fn recurring_template(spec: Template<'_>, start_date: &str) -> RecurringTemplate {
    RecurringTemplate {
        id: format!("{DEMO_PREFIX}r:{}", spec.key),
        description: spec.description.to_string(),
        amount: spec.amount,
        channel: spec.channel,
        cadence: spec.cadence,
        start_date: start_date.to_string(),
        end_date: None,
        full_price: None,
        skips: Vec::new(),
    }
}

fn ledger_entry(
    key: &str,
    description: &str,
    amount: f64,
    channel: &str,
    date: String,
    status: &str,
) -> LedgerEntry {
    LedgerEntry {
        id: format!("{DEMO_PREFIX}l:{key}"),
        description: description.to_string(),
        amount,
        channel: channel.to_string(),
        date,
        status: status.to_string(),
        recurring_id: None,
        occurrence_key: None,
    }
}

/// Build the demo state. Pure: no I/O and no randomness, so a fixed `today` always yields the
/// same snapshot.
pub fn build_demo_state(today: NaiveDate) -> StateSnapshot {
    let today_iso = iso_date(today);

    let travel_card_id = format!("{DEMO_PREFIX}card:travel");
    let household_card_id = format!("{DEMO_PREFIX}card:household");
    let rainy_day_pot_id = format!("{DEMO_PREFIX}pot:rainy-day");

    let account = Account {
        bank_balance: 18_432.5,
        as_of: today_iso.clone(),
    };

    let card = |id: &str, name: &str, current_debit: f64, billing_day: i64| CreditCard {
        id: id.to_string(),
        name: name.to_string(),
        current_debit,
        as_of: today_iso.clone(),
        billing_day_of_month: billing_day,
        excel_owned: false,
        mode: None,
    };
    let cards = vec![
        card(&travel_card_id, "Travel Rewards Visa", 3_217.4, 2),
        card(&household_card_id, "Household Mastercard", 1_842.1, 15),
    ];

    let pots = vec![SavingsPot {
        id: rainy_day_pot_id.clone(),
        name: "Rainy day fund".to_string(),
        balance: 24_600.0,
        as_of: today_iso.clone(),
    }];

    let settings = Settings::defaults();

    let start = iso_date(shift_months(today, -6));
    let bank = || "bank".to_string();
    let template = |key, description, amount, channel, cadence| {
        recurring_template(
            Template {
                key,
                description,
                amount,
                channel,
                cadence,
            },
            &start,
        )
    };
    let recurring = vec![
        template("salary", "Monthly salary", 14_500.0, bank(), monthly(1)),
        template("rent", "Apartment rent", -4_800.0, bank(), monthly(5)),
        template("internet", "Home internet", -89.0, bank(), monthly(10)),
        template("gym", "Gym membership", -149.0, bank(), monthly(12)),
        template(
            "streaming",
            "Streaming subscriptions",
            -54.9,
            bank(),
            monthly(18),
        ),
        template("music", "Music subscription", -19.9, bank(), monthly(20)),
        template(
            "utilities",
            "Electricity and water",
            -120.0,
            bank(),
            monthly(22),
        ),
        template("health", "Health insurance", -320.0, bank(), monthly(25)),
        template(
            "mobile",
            "Mobile phone plan",
            -69.0,
            format!("cc:{household_card_id}"),
            monthly(8),
        ),
        template(
            "supermarket",
            "Monthly groceries estimate",
            -1_600.0,
            bank(),
            Cadence::MonthlyPrediction,
        ),
        // Anchor day: pay yourself first, right after the salary lands.
        template(
            "savings",
            "Monthly savings",
            -1_500.0,
            format!("savings:{rainy_day_pot_id}"),
            monthly(10),
        ),
    ];

    let on = |days: i64| iso_date(shift_days(today, days));
    let travel = format!("cc:{travel_card_id}");
    let household = format!("cc:{household_card_id}");
    let ledger = vec![
        ledger_entry(
            "restaurant",
            "Restaurant dinner",
            -52.0,
            "bank",
            on(-3),
            "cleared",
        ),
        ledger_entry(
            "supplies",
            "Home supplies",
            -89.0,
            "bank",
            on(-5),
            "cleared",
        ),
        ledger_entry(
            "refund",
            "Returned item refund",
            240.0,
            "bank",
            on(-1),
            "cleared",
        ),
        ledger_entry("atm", "ATM withdrawal", -500.0, "bank", on(-7), "cleared"),
        ledger_entry(
            "birthday",
            "Birthday gift",
            -180.0,
            "bank",
            on(4),
            "pending",
        ),
        ledger_entry("concert", "Event tickets", -480.0, "bank", on(9), "pending"),
        ledger_entry(
            "dentist",
            "Dental appointment",
            -650.0,
            "bank",
            on(14),
            "pending",
        ),
        ledger_entry("cc1", "Online shopping", -342.8, &travel, on(-2), "cleared"),
        ledger_entry(
            "cc2",
            "Books and learning",
            -218.0,
            &travel,
            on(-4),
            "cleared",
        ),
        ledger_entry(
            "cc3",
            "Electronics accessory",
            -429.0,
            &household,
            on(-6),
            "cleared",
        ),
        ledger_entry("cc4", "Grocery top-up", -78.5, &household, on(2), "pending"),
    ];

    StateSnapshot {
        account,
        cards,
        pots,
        recurring,
        ledger,
        settings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn produces_a_complete_internally_consistent_snapshot() {
        let s = build_demo_state(date(2026, 6, 15));
        assert!(s.account.bank_balance > 0.0);
        assert_eq!(s.account.as_of, "2026-06-15");
        assert_eq!(s.cards.len(), 2);
        assert_eq!(s.pots.len(), 1);
        assert_eq!(s.recurring.len(), 11);
        assert_eq!(s.ledger.len(), 11);
        assert_eq!(s.settings.currency, "ILS");
        assert_eq!(s.settings.threshold, 2000.0);
    }

    #[test]
    fn prefixes_every_id_with_demo() {
        let s = build_demo_state(date(2026, 6, 15));
        let ids = s
            .cards
            .iter()
            .map(|c| &c.id)
            .chain(s.pots.iter().map(|p| &p.id))
            .chain(s.recurring.iter().map(|r| &r.id))
            .chain(s.ledger.iter().map(|e| &e.id));
        for id in ids {
            assert!(id.starts_with(DEMO_PREFIX), "{id}");
        }
    }

    #[test]
    fn card_and_pot_channels_reference_existing_demo_rows() {
        let s = build_demo_state(date(2026, 6, 15));
        let cards: HashSet<&str> = s.cards.iter().map(|c| c.id.as_str()).collect();
        let pots: HashSet<&str> = s.pots.iter().map(|p| p.id.as_str()).collect();
        let channels = s
            .ledger
            .iter()
            .map(|e| &e.channel)
            .chain(s.recurring.iter().map(|r| &r.channel));
        let (mut cc, mut savings) = (0, 0);
        for channel in channels {
            if let Some(id) = channel.strip_prefix("cc:") {
                assert!(cards.contains(id), "{channel}");
                cc += 1;
            } else if let Some(id) = channel.strip_prefix("savings:") {
                assert!(pots.contains(id), "{channel}");
                savings += 1;
            } else {
                assert_eq!(channel, "bank");
            }
        }
        assert!(cc > 0 && savings > 0);
    }

    #[test]
    fn is_deterministic_for_a_fixed_today() {
        let a = format!("{:?}", build_demo_state(date(2026, 6, 15)));
        let b = format!("{:?}", build_demo_state(date(2026, 6, 15)));
        assert_eq!(a, b);
    }

    #[test]
    fn anchors_every_date_on_the_given_today() {
        let s = build_demo_state(date(2026, 6, 15));
        assert!(s.cards.iter().all(|c| c.as_of == "2026-06-15"));
        assert!(s.pots.iter().all(|p| p.as_of == "2026-06-15"));
        assert!(s.recurring.iter().all(|r| r.start_date == "2025-12-15"));
        let by_id = |key: &str| {
            s.ledger
                .iter()
                .find(|e| e.id == format!("demo:l:{key}"))
                .unwrap()
        };
        let expected = [
            ("restaurant", "2026-06-12", "cleared"),
            ("supplies", "2026-06-10", "cleared"),
            ("refund", "2026-06-14", "cleared"),
            ("atm", "2026-06-08", "cleared"),
            ("birthday", "2026-06-19", "pending"),
            ("concert", "2026-06-24", "pending"),
            ("dentist", "2026-06-29", "pending"),
            ("cc1", "2026-06-13", "cleared"),
            ("cc2", "2026-06-11", "cleared"),
            ("cc3", "2026-06-09", "cleared"),
            ("cc4", "2026-06-17", "pending"),
        ];
        for (key, day, status) in expected {
            let entry = by_id(key);
            assert_eq!(
                (entry.date.as_str(), entry.status.as_str()),
                (day, status),
                "{key}"
            );
        }
    }

    #[test]
    fn six_months_back_overflows_like_set_month() {
        // JS: new Date(2026, 7, 31).setMonth(1) -> 2026-03-03 (February has 28 days).
        assert_eq!(shift_months(date(2026, 8, 31), -6), date(2026, 3, 3));
        // ... and 2028 is a leap year, so the overflow is one day shorter.
        assert_eq!(shift_months(date(2028, 8, 31), -6), date(2028, 3, 2));
        // September has 30 days: 2025-09-31 is 2025-10-01.
        assert_eq!(shift_months(date(2026, 3, 31), -6), date(2025, 10, 1));
        assert_eq!(shift_months(date(2026, 1, 15), -6), date(2025, 7, 15));
        assert_eq!(shift_months(date(2026, 6, 15), 0), date(2026, 6, 15));
        assert_eq!(shift_months(date(2026, 11, 30), 3), date(2027, 3, 2));
    }

    #[test]
    fn days_shift_across_month_and_year_ends() {
        assert_eq!(iso_date(shift_days(date(2026, 1, 2), -3)), "2025-12-30");
        assert_eq!(iso_date(shift_days(date(2026, 12, 20), 14)), "2027-01-03");
    }

    #[test]
    fn local_today_follows_the_zone() {
        let late_utc = DateTime::parse_from_rfc3339("2026-11-27T23:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(local_today(late_utc, "UTC"), date(2026, 11, 27));
        assert_eq!(local_today(late_utc, "Asia/Jerusalem"), date(2026, 11, 28));
        assert_eq!(
            local_today(late_utc, "America/Los_Angeles"),
            date(2026, 11, 27)
        );
        assert_eq!(local_today(late_utc, "Not/AZone"), date(2026, 11, 27));
    }

    #[test]
    fn the_process_zone_comes_from_tz_or_falls_back_to_utc() {
        assert_eq!(process_time_zone(None), "UTC");
        assert_eq!(process_time_zone(Some("")), "UTC");
        assert_eq!(process_time_zone(Some("Asia/Jerusalem")), "Asia/Jerusalem");
        assert_eq!(process_time_zone(Some(":Asia/Jerusalem")), "Asia/Jerusalem");
        assert_eq!(process_time_zone(Some("EST5EDT4,M3.2.0,M11.1.0")), "UTC");
        assert_eq!(process_time_zone(Some("garbage")), "UTC");
    }
}
