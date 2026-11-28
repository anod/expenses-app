pub mod auth;
pub mod backup;
pub mod backup_db;
pub mod cli;
pub mod clock;
pub mod config;
pub mod core_bridge;
pub mod db;
pub mod demo;
pub mod dump_reader;
pub mod error;
pub mod esop;
pub mod forecast;
pub mod graph;
pub mod http;
pub mod ids;
pub mod jscollate;
pub mod jsfmt;
pub mod jsparse;
pub mod jsuri;
pub mod jsval;
pub mod logging;
pub mod model;
pub mod paths;
pub mod promise;
pub mod schemas;
pub mod server;
pub mod zod;

#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod testkit;

pub mod migrations_embedded {
    include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
}
