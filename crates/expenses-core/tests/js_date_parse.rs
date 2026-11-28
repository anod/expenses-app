//! Checks the V8 `Date.parse` port against values recorded from Node with TZ=UTC.
//! Regenerate or re-verify with `node scripts/js-date-parse-golden.mjs`.
use expenses_core::js_date::js_date_parse;
use serde_json::Value;

#[test]
fn matches_the_node_golden_fixture() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/js-date-parse.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() > 500, "fixture has only {} cases", cases.len());

    let mut accepted = 0;
    let mut mismatches = Vec::new();
    for case in cases {
        let input = case[0].as_str().unwrap();
        let expected = case[1].as_f64();
        accepted += usize::from(expected.is_some());
        let actual = js_date_parse(input);
        if actual != expected {
            mismatches.push(format!("{input:?}: node={expected:?} rust={actual:?}"));
        }
    }
    assert!(accepted > 200 && cases.len() - accepted > 200);
    assert!(
        mismatches.is_empty(),
        "{} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
