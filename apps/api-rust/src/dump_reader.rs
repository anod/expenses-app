//! Port of `apps/api/src/dumpReader.ts`: the newest `dump-*.json` file of the dumps directory,
//! parsed into a workbook snapshot. Everything here is blocking (filesystem and parsing); the
//! server calls it through `run_blocking`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::clock::{iso_millis, Clock};
use crate::core_bridge;
use crate::error::{ApiError, ApiResult};
use crate::graph::client::normalize_integral_numbers;
use crate::graph::reader::log_parser_warnings;
use crate::jsparse;

const DESTRUCTURE_NULL: &str = "Cannot destructure property 'workbook' of 'dump' as it is null.";
const USED_RANGE_UNDEFINED: &str = "Cannot read properties of undefined (reading 'values')";
const USED_RANGE_NULL: &str = "Cannot read properties of null (reading 'values')";
const WORKBOOK_UNDEFINED: &str = "Cannot read properties of undefined (reading 'name')";
const WORKBOOK_NULL: &str = "Cannot read properties of null (reading 'name')";

pub struct DumpReader {
    /// Absolute, like `resolve(repoRoot, DUMPS_DIR)`; it is what the 503 message shows.
    dumps_dir: PathBuf,
    clock: Clock,
}

impl DumpReader {
    pub fn new(dumps_dir: PathBuf, clock: Clock) -> Self {
        Self { dumps_dir, clock }
    }

    pub fn dumps_dir(&self) -> &Path {
        &self.dumps_dir
    }

    /// `findLatest`: names starting with `dump-` and ending with `.json`, sorted by UTF-16 code
    /// units (JavaScript's default sort), the last one wins. A missing or unreadable directory
    /// simply has no dumps.
    pub fn find_latest(&self) -> Option<PathBuf> {
        let entries = std::fs::read_dir(&self.dumps_dir).ok()?;
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("dump-") && name.ends_with(".json"))
            .collect();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        names.pop().map(|name| self.dumps_dir.join(name))
    }

    /// `readLatestSnapshot`.
    pub fn read_latest_snapshot(&self) -> ApiResult<Value> {
        let Some(path) = self.find_latest() else {
            return Err(ApiError::NoDumpFound {
                dumps_dir: self.dumps_dir.to_string_lossy().into_owned(),
            });
        };
        tracing::debug!(path = %path.display(), "reading dump file");
        let bytes =
            std::fs::read(&path).map_err(|err| ApiError::internal(fs_error_text(&path, &err)))?;
        // `readFile(path, 'utf8')` keeps a byte order mark, so `JSON.parse` rejects such a file.
        let text = String::from_utf8_lossy(&bytes);
        let raw = parse_dump_json(&text).map_err(ApiError::internal)?;
        check_dump_shape(&raw).map_err(ApiError::internal)?;
        let fetched_at = iso_millis((self.clock)());
        let snapshot =
            core_bridge::parse_used_range(raw, Some(&fetched_at)).map_err(ApiError::internal)?;
        log_parser_warnings(&snapshot);
        Ok(snapshot)
    }
}

/// `JSON.parse`. serde_json handles every ordinary file; whatever it rejects is re-parsed by the
/// V8-faithful parser, which either supplies V8's error text or (for the few documents V8
/// accepts and serde_json does not, such as lone surrogates) the value.
fn parse_dump_json(text: &str) -> Result<Value, String> {
    if let Ok(mut value) = serde_json::from_str::<Value>(text) {
        normalize_integral_numbers(&mut value);
        return Ok(value);
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let parsed = jsparse::parse(&units)?;
    let mut value = parsed.to_value();
    normalize_integral_numbers(&mut value);
    Ok(value)
}

/// The TypeErrors `parseWorkbookDump` raises for the malformed shapes a damaged dump file can
/// plausibly have, worded like V8.
fn check_dump_shape(dump: &Value) -> Result<(), String> {
    let (workbook, used_range) = match dump {
        Value::Null => return Err(DESTRUCTURE_NULL.to_string()),
        Value::Object(map) => (map.get("workbook"), map.get("usedRange")),
        _ => (None, None),
    };
    match used_range {
        None => return Err(USED_RANGE_UNDEFINED.to_string()),
        Some(Value::Null) => return Err(USED_RANGE_NULL.to_string()),
        Some(_) => {}
    }
    match workbook {
        None => Err(WORKBOOK_UNDEFINED.to_string()),
        Some(Value::Null) => Err(WORKBOOK_NULL.to_string()),
        Some(_) => Ok(()),
    }
}

/// The text Node gives the errors `readFile` can raise.
fn fs_error_text(path: &Path, err: &std::io::Error) -> String {
    let shown = path.display();
    let not_found = || format!("ENOENT: no such file or directory, open '{shown}'");
    let denied = || format!("EACCES: permission denied, open '{shown}'");
    match err.raw_os_error() {
        Some(21) => return "EISDIR: illegal operation on a directory, read".to_string(),
        Some(13) => return denied(),
        Some(2) => return not_found(),
        _ => {}
    }
    match err.kind() {
        ErrorKind::NotFound => not_found(),
        ErrorKind::PermissionDenied => denied(),
        _ => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    fn reader(dir: &Path) -> DumpReader {
        let clock = fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap());
        DumpReader::new(dir.to_path_buf(), clock)
    }

    fn used_range() -> Value {
        let values = json!([
            [
                "source",
                "day",
                "description",
                "10-Jan-26",
                "10-Feb-26",
                "10-Mar-26"
            ],
            ["", "", "счет", 10000, 9987.75, 9975.5],
            ["", 12, "Synthetic bill", -12.25, -12.25, ""],
            ["sample-card", 31, "Synthetic income", "", 25.5, 0]
        ]);
        let formats: Vec<Value> = (0..4)
            .map(|_| json!(["0.00", "0.00", "0.00", "0.00", "0.00", "0.00"]))
            .collect();
        json!({
            "address": "Sheet1!A1:F4",
            "rowCount": 4,
            "columnCount": 6,
            "values": values,
            "formulas": values,
            "numberFormat": formats
        })
    }

    fn dump(name: &str) -> Value {
        json!({
            "workbook": {
                "name": name,
                "worksheet": "Sheet1",
                "lastModifiedDateTime": "2026-01-02T03:04:05.000Z"
            },
            "usedRange": used_range()
        })
    }

    fn write(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
    }

    fn message(err: ApiError) -> String {
        match err {
            ApiError::Internal(message) => message,
            other => panic!("expected an internal error, got {other:?}"),
        }
    }

    #[test]
    fn without_a_dump_the_error_names_the_absolute_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        for target in [dir.path().to_path_buf(), missing.clone()] {
            let err = reader(&target).read_latest_snapshot().unwrap_err();
            let (status, body) = err.status_and_body();
            assert_eq!(status, 503);
            assert_eq!(body["error"], "NO_DUMP_FOUND");
            assert_eq!(
                body["message"],
                format!(
                    "No dump file found in {}. Run `npm run dump` first.",
                    target.display()
                )
            );
        }
    }

    #[test]
    fn only_dump_json_names_count_and_the_last_in_utf16_order_wins() {
        let dir = tempfile::tempdir().unwrap();
        for (file, name) in [
            ("dump-2026-01-01.json", "old"),
            ("dump-2026-02-01.json", "newest"),
            ("dump-2025-12-31.json", "older"),
            // Names that are not dumps never win, however late they sort.
            ("dump-2027-01-01.txt", "wrong-extension"),
            ("other-2027-01-01.json", "wrong-prefix"),
            ("Dump-2027-01-01.json", "wrong-case"),
            ("zzz.json", "no-prefix"),
        ] {
            write(dir.path(), file, &dump(name).to_string());
        }
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        assert_eq!(snapshot["workbook"]["name"], "newest");
        assert_eq!(
            reader(dir.path()).find_latest().unwrap(),
            dir.path().join("dump-2026-02-01.json")
        );
    }

    #[test]
    fn names_sort_by_utf16_code_units_not_code_points() {
        let dir = tempfile::tempdir().unwrap();
        // U+10000 is the surrogate pair D800 DC00 and sorts before U+FF5E in JavaScript, while it
        // is the larger code point.
        write(
            dir.path(),
            "dump-\u{FF5E}.json",
            &dump("basic-multilingual").to_string(),
        );
        write(
            dir.path(),
            "dump-\u{10000}.json",
            &dump("supplementary").to_string(),
        );
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        assert_eq!(snapshot["workbook"]["name"], "basic-multilingual");
    }

    #[test]
    fn a_valid_dump_is_parsed_and_stamped_with_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "dump-a.json",
            &dump("synthetic.xlsx").to_string(),
        );
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        let workbook = &snapshot["workbook"];
        assert_eq!(workbook["name"], "synthetic.xlsx");
        assert_eq!(workbook["worksheet"], "Sheet1");
        assert_eq!(workbook["range"], "Sheet1!A1:F4");
        assert_eq!(workbook["rowCount"], 4);
        assert_eq!(workbook["columnCount"], 6);
        assert_eq!(workbook["lastModifiedDateTime"], "2026-01-02T03:04:05.000Z");
        assert_eq!(workbook["fetchedAt"], "2026-05-01T12:00:00.000Z");
        assert_eq!(snapshot["months"].as_array().map(Vec::len), Some(3));
        assert!(snapshot["balanceRow"].is_object());
        assert!(snapshot["warnings"].is_array());
    }

    #[test]
    fn a_missing_modification_time_is_null_and_whole_floats_are_integers() {
        let dir = tempfile::tempdir().unwrap();
        let text = dump("synthetic.xlsx")
            .to_string()
            .replace("\"rowCount\":4", "\"rowCount\":4.0")
            .replace(",\"lastModifiedDateTime\":\"2026-01-02T03:04:05.000Z\"", "");
        assert!(text.contains("4.0"));
        write(dir.path(), "dump-a.json", &text);
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        assert_eq!(snapshot["workbook"]["lastModifiedDateTime"], Value::Null);
        assert_eq!(snapshot["workbook"]["rowCount"], 4);
    }

    #[test]
    fn an_empty_range_yields_the_empty_snapshot_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let mut empty = dump("synthetic.xlsx");
        empty["usedRange"]["values"] = json!([]);
        write(dir.path(), "dump-a.json", &empty.to_string());
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        assert_eq!(snapshot["months"], json!([]));
        assert_eq!(snapshot["rows"], json!([]));
        assert_eq!(snapshot["balanceRow"], Value::Null);
        assert_eq!(snapshot["warnings"], json!(["usedRange.values is empty"]));
        assert_eq!(
            snapshot["workbook"]["fetchedAt"],
            "2026-05-01T12:00:00.000Z"
        );
        assert_eq!(snapshot["workbook"]["currency"]["code"], Value::Null);
    }

    #[test]
    fn invalid_json_is_an_internal_error_with_the_v8_message() {
        let dir = tempfile::tempdir().unwrap();
        for (text, expected) in [
            (
                "{invalid",
                "Expected property name or '}' in JSON at position 1 (line 1 column 2)",
            ),
            ("{\"workbook\":", "Unexpected end of JSON input"),
            ("", "Unexpected end of JSON input"),
        ] {
            write(dir.path(), "dump-a.json", text);
            let err = reader(dir.path()).read_latest_snapshot().unwrap_err();
            assert_eq!(err.status_and_body().0, 500);
            assert_eq!(err.status_and_body().1["error"], "INTERNAL_ERROR");
            assert_eq!(message(err), expected, "{text:?}");
        }
    }

    #[test]
    fn a_byte_order_mark_makes_the_file_unparseable_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("\u{feff}{}", dump("synthetic.xlsx"));
        write(dir.path(), "dump-a.json", &text);
        let err = reader(dir.path()).read_latest_snapshot().unwrap_err();
        assert!(
            message(err).starts_with("Unexpected token '\u{feff}', "),
            "a BOM must be rejected by JSON.parse"
        );
    }

    #[test]
    fn json_that_only_javascript_accepts_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        // A lone surrogate escape is valid for JSON.parse but not for serde_json.
        let text = dump("synthetic.xlsx")
            .to_string()
            .replace("Synthetic bill", "Bill \\ud800");
        assert!(text.contains("\\ud800"));
        write(dir.path(), "dump-a.json", &text);
        let snapshot = reader(dir.path()).read_latest_snapshot().unwrap();
        assert_eq!(snapshot["workbook"]["name"], "synthetic.xlsx");
        assert_eq!(snapshot["rows"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn malformed_shapes_raise_the_type_errors_of_the_parser() {
        let dir = tempfile::tempdir().unwrap();
        for (text, expected) in [
            ("null", DESTRUCTURE_NULL),
            ("42", USED_RANGE_UNDEFINED),
            ("\"text\"", USED_RANGE_UNDEFINED),
            ("[]", USED_RANGE_UNDEFINED),
            ("{}", USED_RANGE_UNDEFINED),
            ("{\"workbook\":{}}", USED_RANGE_UNDEFINED),
            ("{\"workbook\":{},\"usedRange\":null}", USED_RANGE_NULL),
            ("{\"usedRange\":{\"values\":[]}}", WORKBOOK_UNDEFINED),
            (
                "{\"workbook\":null,\"usedRange\":{\"values\":[]}}",
                WORKBOOK_NULL,
            ),
        ] {
            write(dir.path(), "dump-a.json", text);
            let err = reader(dir.path()).read_latest_snapshot().unwrap_err();
            assert_eq!(message(err), expected, "{text}");
        }
    }

    #[test]
    fn a_directory_with_a_dump_name_reports_eisdir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("dump-folder.json")).unwrap();
        let err = reader(dir.path()).read_latest_snapshot().unwrap_err();
        assert_eq!(
            message(err),
            "EISDIR: illegal operation on a directory, read"
        );
    }

    #[test]
    fn file_system_errors_use_the_node_wording() {
        let path = Path::new("/dumps/dump-a.json");
        assert_eq!(
            fs_error_text(path, &std::io::Error::from_raw_os_error(2)),
            "ENOENT: no such file or directory, open '/dumps/dump-a.json'"
        );
        assert_eq!(
            fs_error_text(path, &std::io::Error::from_raw_os_error(13)),
            "EACCES: permission denied, open '/dumps/dump-a.json'"
        );
        assert_eq!(
            fs_error_text(path, &std::io::Error::new(ErrorKind::NotFound, "gone")),
            "ENOENT: no such file or directory, open '/dumps/dump-a.json'"
        );
    }
}
