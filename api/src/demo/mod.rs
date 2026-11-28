//! In-memory demo mode: a seeded throwaway database that shadows the real one while the flag is on.

pub mod controller;
pub mod routes;
pub mod seed;

#[cfg(test)]
mod tests;
