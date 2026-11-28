//! Injectable wall clock. Production uses `Utc::now`; tests freeze it.

use chrono::{DateTime, SecondsFormat, Utc};
use std::sync::Arc;

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(Utc::now)
}

pub fn fixed_clock(at: DateTime<Utc>) -> Clock {
    Arc::new(move || at)
}

/// `new Date().toISOString()`
pub fn iso_millis(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date().toISOString().slice(0, 10)`
pub fn today_utc(at: DateTime<Utc>) -> String {
    iso_millis(at)[..10].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn formats_like_to_iso_string() {
        let at = Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 7).unwrap()
            + chrono::Duration::milliseconds(45);
        assert_eq!(iso_millis(at), "2026-05-01T12:00:07.045Z");
        assert_eq!(today_utc(at), "2026-05-01");
        assert_eq!(fixed_clock(at)(), at);
    }
}
