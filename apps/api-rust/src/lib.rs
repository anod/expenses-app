pub mod migrations_embedded {
    include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
}
