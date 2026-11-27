pub mod jsfmt;
pub mod jsparse;
pub mod jsval;
pub mod schemas;
pub mod zod;

pub mod migrations_embedded {
    include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
}
