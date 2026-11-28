//! The local state API: account, cards, pots, ledger, recurring templates, settings and the
//! forecast itself (`forecast/routes.ts` and `forecast/computeForecast.ts`).

pub mod compute;
pub mod routes;

pub use compute::compute_forecast;
pub use routes::{handle, Read, Route, ROUTES};

#[cfg(test)]
mod tests;
