//! Embeds `apps/api/migrations/*.sql` (shared with the Node API, never edited
//! here) so the binary needs no files at runtime.
use std::{env, fs, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dir = manifest.join("..").join("api").join("migrations");
    println!("cargo:rerun-if-changed={}", dir.display());

    let mut files: Vec<(i64, String, PathBuf)> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?.to_string();
            if !name.ends_with(".sql") {
                return None;
            }
            // Same filter as the Node runner: /^\d+-.*\.sql$/
            let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() || !name[digits.len()..].starts_with('-') {
                return None;
            }
            let version = digits.parse::<i64>().ok()?;
            Some((version, name, path))
        })
        .collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));

    let mut out = String::from("pub const MIGRATIONS: &[(i64, &str, &str)] = &[\n");
    for (version, name, path) in &files {
        let abs = path.canonicalize().expect("canonicalize migration path");
        println!("cargo:rerun-if-changed={}", abs.display());
        out.push_str(&format!(
            "    ({version}, {name:?}, include_str!({:?})),\n",
            abs.to_string_lossy().replace('\\', "/")
        ));
    }
    out.push_str("];\n");
    let target = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR")).join("migrations.rs");
    fs::write(target, out).expect("write migrations.rs");
}
