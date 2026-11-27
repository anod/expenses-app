fn main() {
    println!(
        "{} embedded migrations",
        expenses_api::migrations_embedded::MIGRATIONS.len()
    );
}
