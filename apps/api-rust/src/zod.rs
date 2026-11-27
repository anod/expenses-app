//! The subset of zod (v3) parsing semantics the Node API relies on, producing the same issue
//! lists (codes, messages, key order, paths) so validation failures are byte-identical.
//!
//! zod distinguishes *valid*, *dirty* (issues recorded but the value still flows on, so later
//! refinements run) and *aborted* (the value is unusable). Here an aborted parse is `Err(Abort)`
//! with its issue already recorded, and a dirty parse is `Ok(value)` with issues recorded.

use crate::jsfmt::number_to_string;
use crate::jsval::JsVal;
use serde_json::{Map, Value};

#[derive(Debug)]
pub struct Abort;
pub type Res<T> = Result<T, Abort>;

#[derive(Debug)]
pub enum ZFail {
    /// A `ZodError`: the route answers 400 with these issues.
    Issues(Vec<Value>),
    /// A JavaScript exception escaped the parse (not a `ZodError`): the route answers 500.
    Thrown(String),
}

pub enum StrCheck {
    Min(usize),
    Max(usize),
    Trim,
    Regex(fn(&str) -> bool, Option<&'static str>),
}

pub enum NumCheck {
    Int,
    /// `(minimum, inclusive)`
    Min(f64, bool),
    /// `(maximum, inclusive)`
    Max(f64, bool),
    Finite,
}

/// `schema.nullable().optional()`
#[derive(Debug, Clone, PartialEq)]
pub enum Maybe<T> {
    Undefined,
    Null,
    Value(T),
}

#[derive(Default)]
pub struct Zctx {
    pub issues: Vec<Value>,
    pub thrown: Option<String>,
    path: Vec<&'static str>,
}

/// Runs a schema against a value, the way `schema.parse(value)` does.
pub fn parse<T>(
    value: &JsVal,
    schema: impl FnOnce(&mut Zctx, Option<&JsVal>) -> Res<T>,
) -> Result<T, ZFail> {
    let mut cx = Zctx::default();
    let out = schema(&mut cx, Some(value));
    if let Some(message) = cx.thrown {
        return Err(ZFail::Thrown(message));
    }
    match out {
        Ok(parsed) if cx.issues.is_empty() => Ok(parsed),
        _ => Err(ZFail::Issues(cx.issues)),
    }
}

fn s(text: &str) -> Value {
    Value::String(text.to_string())
}

fn n(number: f64) -> Value {
    Value::from(number)
}

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{000b}'
            | '\u{000c}'
            | '\r'
            | ' '
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `util.joinValues` for string options: `'a' | 'b'`.
fn join_values(options: &[&str]) -> String {
    options
        .iter()
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(" | ")
}

impl Zctx {
    pub fn at<T>(&mut self, key: &'static str, f: impl FnOnce(&mut Self) -> T) -> T {
        self.path.push(key);
        let out = f(self);
        self.path.pop();
        out
    }

    /// Evaluates the object property `key` at path `[..., key]`.
    pub fn field<'a, T>(
        &mut self,
        obj: &'a JsVal,
        key: &'static str,
        f: impl FnOnce(&mut Self, Option<&'a JsVal>) -> Res<T>,
    ) -> Res<T> {
        self.path.push(key);
        let out = f(self, obj.get(key));
        self.path.pop();
        out
    }

    /// `schema.optional()`
    pub fn optional<T>(
        &mut self,
        v: Option<&JsVal>,
        f: impl FnOnce(&mut Self, Option<&JsVal>) -> Res<T>,
    ) -> Res<Option<T>> {
        match v {
            None => Ok(None),
            Some(_) => f(self, v).map(Some),
        }
    }

    /// `schema.nullable().optional()`
    pub fn nullable_optional<T>(
        &mut self,
        v: Option<&JsVal>,
        f: impl FnOnce(&mut Self, Option<&JsVal>) -> Res<T>,
    ) -> Res<Maybe<T>> {
        match v {
            None => Ok(Maybe::Undefined),
            Some(JsVal::Null) => Ok(Maybe::Null),
            Some(_) => f(self, v).map(Maybe::Value),
        }
    }

    /// `schema.default(default)`
    pub fn defaulted<T>(
        &mut self,
        v: Option<&JsVal>,
        default: T,
        f: impl FnOnce(&mut Self, Option<&JsVal>) -> Res<T>,
    ) -> Res<T> {
        match v {
            None => Ok(default),
            Some(_) => f(self, v),
        }
    }

    fn path_json(&self, extra: Option<&str>) -> Value {
        let mut path: Vec<Value> = self.path.iter().map(|key| s(key)).collect();
        if let Some(key) = extra {
            path.push(s(key));
        }
        Value::Array(path)
    }

    /// Records an issue the way zod's `makeIssue` lays it out. Checks that pass `message:
    /// check.message` explicitly (even as `undefined`) keep `message` before `path`.
    fn emit(&mut self, head: Vec<(&'static str, Value)>, message: String, message_first: bool) {
        let issue = self.build_issue(head, message, message_first, None);
        self.issues.push(issue);
    }

    fn build_issue(
        &self,
        head: Vec<(&'static str, Value)>,
        message: String,
        message_first: bool,
        extra_path: Option<&str>,
    ) -> Value {
        let mut map = Map::new();
        for (key, value) in head {
            map.insert(key.to_string(), value);
        }
        if message_first {
            map.insert("message".to_string(), Value::String(message));
            map.insert("path".to_string(), self.path_json(extra_path));
        } else {
            map.insert("path".to_string(), self.path_json(extra_path));
            map.insert("message".to_string(), Value::String(message));
        }
        Value::Object(map)
    }

    pub fn invalid_type(&mut self, expected: &str, v: Option<&JsVal>) -> Abort {
        let received = v.map_or("undefined", JsVal::type_name);
        let message = if received == "undefined" {
            "Required".to_string()
        } else {
            format!("Expected {expected}, received {received}")
        };
        self.emit(
            vec![
                ("code", s("invalid_type")),
                ("expected", s(expected)),
                ("received", s(received)),
            ],
            message,
            false,
        );
        Abort
    }

    pub fn custom(&mut self, message: &str) {
        self.emit(vec![("code", s("custom"))], message.to_string(), true);
    }

    pub fn string(&mut self, v: Option<&JsVal>, checks: &[StrCheck]) -> Res<String> {
        let Some(JsVal::Str(text)) = v else {
            return Err(self.invalid_type("string", v));
        };
        let mut data = text.clone();
        for check in checks {
            match check {
                StrCheck::Min(min) if utf16_len(&data) < *min => self.emit(
                    vec![
                        ("code", s("too_small")),
                        ("minimum", n(*min as f64)),
                        ("type", s("string")),
                        ("inclusive", Value::Bool(true)),
                        ("exact", Value::Bool(false)),
                    ],
                    format!("String must contain at least {min} character(s)"),
                    true,
                ),
                StrCheck::Max(max) if utf16_len(&data) > *max => self.emit(
                    vec![
                        ("code", s("too_big")),
                        ("maximum", n(*max as f64)),
                        ("type", s("string")),
                        ("inclusive", Value::Bool(true)),
                        ("exact", Value::Bool(false)),
                    ],
                    format!("String must contain at most {max} character(s)"),
                    true,
                ),
                StrCheck::Trim => data = js_trim(&data).to_string(),
                StrCheck::Regex(test, message) if !test(&data) => self.emit(
                    vec![("validation", s("regex")), ("code", s("invalid_string"))],
                    message.unwrap_or("Invalid").to_string(),
                    true,
                ),
                _ => {}
            }
        }
        Ok(data)
    }

    pub fn number(&mut self, v: Option<&JsVal>, checks: &[NumCheck]) -> Res<f64> {
        match v {
            Some(JsVal::Num(value)) if !value.is_nan() => {
                self.number_checks(*value, checks);
                Ok(*value)
            }
            _ => Err(self.invalid_type("number", v)),
        }
    }

    fn number_checks(&mut self, value: f64, checks: &[NumCheck]) {
        for check in checks {
            match *check {
                NumCheck::Int => {
                    if !(value.is_finite() && value.floor() == value) {
                        self.emit(
                            vec![
                                ("code", s("invalid_type")),
                                ("expected", s("integer")),
                                ("received", s("float")),
                            ],
                            "Expected integer, received float".to_string(),
                            true,
                        );
                    }
                }
                NumCheck::Min(min, inclusive) => {
                    let too_small = if inclusive { value < min } else { value <= min };
                    if too_small {
                        self.emit(
                            vec![
                                ("code", s("too_small")),
                                ("minimum", n(min)),
                                ("type", s("number")),
                                ("inclusive", Value::Bool(inclusive)),
                                ("exact", Value::Bool(false)),
                            ],
                            format!(
                                "Number must be greater than {}{}",
                                if inclusive { "or equal to " } else { "" },
                                number_to_string(min)
                            ),
                            true,
                        );
                    }
                }
                NumCheck::Max(max, inclusive) => {
                    let too_big = if inclusive { value > max } else { value >= max };
                    if too_big {
                        self.emit(
                            vec![
                                ("code", s("too_big")),
                                ("maximum", n(max)),
                                ("type", s("number")),
                                ("inclusive", Value::Bool(inclusive)),
                                ("exact", Value::Bool(false)),
                            ],
                            format!(
                                "Number must be less than {}{}",
                                if inclusive { "or equal to " } else { "" },
                                number_to_string(max)
                            ),
                            true,
                        );
                    }
                }
                NumCheck::Finite => {
                    if !value.is_finite() {
                        self.emit(
                            vec![("code", s("not_finite"))],
                            "Number must be finite".to_string(),
                            true,
                        );
                    }
                }
            }
        }
    }

    /// `z.coerce.number()`: `Number(value)` first, then the number checks. A value whose
    /// conversion throws in JavaScript aborts the whole parse via `thrown`.
    pub fn coerce_number(&mut self, v: Option<&JsVal>, checks: &[NumCheck]) -> Res<f64> {
        let value = match v {
            None => f64::NAN,
            Some(inner) => match to_number(inner) {
                Ok(number) => number,
                Err(message) => {
                    self.thrown.get_or_insert(message);
                    return Err(Abort);
                }
            },
        };
        if value.is_nan() {
            return Err(self.invalid_type("number", Some(&JsVal::Num(f64::NAN))));
        }
        self.number_checks(value, checks);
        Ok(value)
    }

    pub fn boolean(&mut self, v: Option<&JsVal>) -> Res<bool> {
        match v {
            Some(JsVal::Bool(value)) => Ok(*value),
            _ => Err(self.invalid_type("boolean", v)),
        }
    }

    pub fn enum_of(&mut self, v: Option<&JsVal>, options: &[&str]) -> Res<String> {
        let joined = join_values(options);
        let Some(JsVal::Str(text)) = v else {
            let received = v.map_or("undefined", JsVal::type_name);
            let message = if received == "undefined" {
                "Required".to_string()
            } else {
                format!("Expected {joined}, received {received}")
            };
            self.emit(
                vec![
                    ("expected", s(&joined)),
                    ("received", s(received)),
                    ("code", s("invalid_type")),
                ],
                message,
                false,
            );
            return Err(Abort);
        };
        if options.contains(&text.as_str()) {
            return Ok(text.clone());
        }
        self.emit(
            vec![
                ("received", s(text)),
                ("code", s("invalid_enum_value")),
                (
                    "options",
                    Value::Array(options.iter().map(|o| s(o)).collect()),
                ),
            ],
            format!("Invalid enum value. Expected {joined}, received '{text}'"),
            false,
        );
        Err(Abort)
    }

    pub fn literal_str(&mut self, v: Option<&JsVal>, expected: &'static str) -> Res<()> {
        if let Some(JsVal::Str(text)) = v {
            if text == expected {
                return Ok(());
            }
        }
        let mut head = Vec::new();
        if let Some(received) = v {
            head.push(("received", received.to_value()));
        }
        head.push(("code", s("invalid_literal")));
        head.push(("expected", s(expected)));
        let quoted = serde_json::to_string(expected).unwrap_or_default();
        self.emit(
            head,
            format!("Invalid literal value, expected {quoted}"),
            false,
        );
        Err(Abort)
    }

    pub fn object<'a>(&mut self, v: Option<&'a JsVal>) -> Res<&'a JsVal> {
        match v {
            Some(object @ JsVal::Obj(_)) => Ok(object),
            _ => Err(self.invalid_type("object", v)),
        }
    }

    /// `.strict()`: the unknown-key issue comes after the property issues and leaves the
    /// object dirty rather than aborted.
    pub fn strict_keys(&mut self, obj: &JsVal, shape: &[&str]) {
        let extra: Vec<&str> = obj
            .js_own_keys()
            .into_iter()
            .filter(|key| !shape.contains(key))
            .collect();
        if extra.is_empty() {
            return;
        }
        let message = format!(
            "Unrecognized key(s) in object: {}",
            extra
                .iter()
                .map(|key| format!("'{key}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.emit(
            vec![
                ("code", s("unrecognized_keys")),
                ("keys", Value::Array(extra.iter().map(|k| s(k)).collect())),
            ],
            message,
            false,
        );
    }

    /// The failure of `z.discriminatedUnion(discriminator, options)` on an object whose
    /// discriminator matches no option.
    pub fn invalid_discriminator(&mut self, discriminator: &str, options: &[&str]) -> Abort {
        let issue = self.build_issue(
            vec![
                ("code", s("invalid_union_discriminator")),
                (
                    "options",
                    Value::Array(options.iter().map(|o| s(o)).collect()),
                ),
            ],
            format!(
                "Invalid discriminator value. Expected {}",
                join_values(options)
            ),
            false,
            Some(discriminator),
        );
        self.issues.push(issue);
        Abort
    }

    /// `first.or(second)`: the first option that parses cleanly wins; otherwise the first option
    /// that was merely dirty reports its own issues; otherwise one `invalid_union` issue wraps
    /// every option's issues.
    pub fn union<T>(
        &mut self,
        v: Option<&JsVal>,
        first: impl FnOnce(&mut Self, Option<&JsVal>) -> Res<T>,
        second: impl FnOnce(&mut Self, Option<&JsVal>) -> Res<T>,
    ) -> Res<T> {
        let mut dirty: Option<(T, Vec<Value>)> = None;
        let mut failures: Vec<Vec<Value>> = Vec::new();
        for option in [Box::new(first) as Box<dyn FnOnce(&mut Self, Option<&JsVal>) -> Res<T>>, Box::new(second)] {
            let saved = std::mem::take(&mut self.issues);
            let result = option(self, v);
            let issues = std::mem::replace(&mut self.issues, saved);
            match result {
                Ok(value) if issues.is_empty() => return Ok(value),
                Ok(value) => {
                    if dirty.is_none() {
                        dirty = Some((value, issues.clone()));
                    }
                    failures.push(issues);
                }
                Err(Abort) => {
                    if !issues.is_empty() {
                        failures.push(issues);
                    }
                }
            }
        }
        if let Some((value, issues)) = dirty {
            self.issues.extend(issues);
            return Ok(value);
        }
        let union_errors = failures
            .into_iter()
            .map(|issues| {
                let mut error = Map::new();
                error.insert("issues".to_string(), Value::Array(issues));
                error.insert("name".to_string(), s("ZodError"));
                Value::Object(error)
            })
            .collect();
        self.emit(
            vec![
                ("code", s("invalid_union")),
                ("unionErrors", Value::Array(union_errors)),
            ],
            "Invalid input".to_string(),
            false,
        );
        Err(Abort)
    }
}

/// JavaScript `Number(value)` for a JSON-derived value. `Err` carries the message of the
/// `TypeError` JavaScript would throw.
fn to_number(v: &JsVal) -> Result<f64, String> {
    Ok(match v {
        JsVal::Null => 0.0,
        JsVal::Bool(flag) => f64::from(u8::from(*flag)),
        JsVal::Num(number) => *number,
        JsVal::Str(text) => string_to_number(text),
        JsVal::Arr(items) => string_to_number(&join_array(items, 0)?),
        JsVal::Obj(_) => {
            if v.has_own("toString") {
                return Err("Cannot convert object to primitive value".to_string());
            }
            f64::NAN
        }
    })
}

/// `Array.prototype.join(",")` (what `String(array)` does).
fn join_array(items: &[JsVal], depth: usize) -> Result<String, String> {
    if depth > 1000 {
        return Err("Maximum call stack size exceeded".to_string());
    }
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        parts.push(match item {
            JsVal::Null => String::new(),
            JsVal::Bool(flag) => flag.to_string(),
            JsVal::Num(number) => number_to_string(*number),
            JsVal::Str(text) => text.clone(),
            JsVal::Arr(inner) => join_array(inner, depth + 1)?,
            JsVal::Obj(_) => {
                if item.has_own("toString") {
                    return Err("Cannot convert object to primitive value".to_string());
                }
                "[object Object]".to_string()
            }
        });
    }
    Ok(parts.join(","))
}

/// ECMAScript `StringToNumber`.
pub fn string_to_number(text: &str) -> f64 {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' {
        let radix = match bytes[1] {
            b'x' | b'X' => 16,
            b'o' | b'O' => 8,
            b'b' | b'B' => 2,
            _ => 0,
        };
        if radix != 0 {
            return parse_radix(&trimmed[2..], radix);
        }
    }
    match trimmed {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ if is_decimal_literal(trimmed) => trimmed.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

fn parse_radix(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return f64::NAN;
    }
    if digits.len() <= 30 {
        if let Ok(value) = u128::from_str_radix(digits, radix) {
            return value as f64;
        }
    }
    digits
        .chars()
        .fold(0.0, |acc, c| acc * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0)))
}

/// `[+-]? (digits [. digits?]? | . digits) ([eE] [+-]? digits)?`
fn is_decimal_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - frac_start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsfmt;

    fn val(json: &str) -> JsVal {
        let units: Vec<u16> = json.encode_utf16().collect();
        crate::jsparse::parse(&units).expect("valid json")
    }

    fn issues_json(result: Result<impl std::fmt::Debug, ZFail>) -> String {
        match result {
            Err(ZFail::Issues(issues)) => jsfmt::to_string(&Value::Array(issues)),
            other => format!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn invalid_type_and_required_messages() {
        let schema = |cx: &mut Zctx, v: Option<&JsVal>| {
            let obj = cx.object(v)?;
            let a = cx.field(obj, "a", |cx, v| cx.string(v, &[]));
            let b = cx.field(obj, "b", |cx, v| cx.number(v, &[]));
            let (Ok(a), Ok(b)) = (a, b) else {
                return Err(Abort);
            };
            Ok((a, b))
        };
        assert_eq!(
            issues_json(parse(&val(r#"{"b":"x"}"#), schema)),
            r#"[{"code":"invalid_type","expected":"string","received":"undefined","path":["a"],"message":"Required"},{"code":"invalid_type","expected":"number","received":"string","path":["b"],"message":"Expected number, received string"}]"#
        );
        assert_eq!(
            issues_json(parse(&val("[1]"), schema)),
            r#"[{"code":"invalid_type","expected":"object","received":"array","path":[],"message":"Expected object, received array"}]"#
        );
    }

    #[test]
    fn string_and_number_checks_use_zod_key_order() {
        let schema = |cx: &mut Zctx, v: Option<&JsVal>| {
            let obj = cx.object(v)?;
            let name = cx.field(obj, "name", |cx, v| {
                cx.string(v, &[StrCheck::Min(1), StrCheck::Max(3)])
            });
            let day = cx.field(obj, "day", |cx, v| {
                cx.number(v, &[NumCheck::Int, NumCheck::Min(1.0, true), NumCheck::Max(31.0, true)])
            });
            let amount = cx.field(obj, "amount", |cx, v| {
                cx.number(v, &[NumCheck::Min(0.0, false), NumCheck::Finite])
            });
            let (Ok(_), Ok(_), Ok(_)) = (name, day, amount) else {
                return Err(Abort);
            };
            Ok(())
        };
        assert_eq!(
            issues_json(parse(&val(r#"{"name":"abcd","day":0.5,"amount":0}"#), schema)),
            concat!(
                r#"[{"code":"too_big","maximum":3,"type":"string","inclusive":true,"exact":false,"message":"String must contain at most 3 character(s)","path":["name"]},"#,
                r#"{"code":"invalid_type","expected":"integer","received":"float","message":"Expected integer, received float","path":["day"]},"#,
                r#"{"code":"too_small","minimum":1,"type":"number","inclusive":true,"exact":false,"message":"Number must be greater than or equal to 1","path":["day"]},"#,
                r#"{"code":"too_small","minimum":0,"type":"number","inclusive":false,"exact":false,"message":"Number must be greater than 0","path":["amount"]}]"#
            )
        );
        assert_eq!(
            issues_json(parse(&val(r#"{"name":"","day":1,"amount":1e999}"#), schema)),
            concat!(
                r#"[{"code":"too_small","minimum":1,"type":"string","inclusive":true,"exact":false,"message":"String must contain at least 1 character(s)","path":["name"]},"#,
                r#"{"code":"not_finite","message":"Number must be finite","path":["amount"]}]"#
            )
        );
    }

    #[test]
    fn enum_literal_and_strict_issues() {
        let schema = |cx: &mut Zctx, v: Option<&JsVal>| {
            let obj = cx.object(v)?;
            let mode = cx.field(obj, "mode", |cx, v| {
                cx.optional(v, |cx, v| cx.enum_of(v, &["credit", "debit"]))
            });
            let policy = cx.field(obj, "policy", |cx, v| {
                cx.defaulted(v, (), |cx, v| cx.literal_str(v, "clamp"))
            });
            cx.strict_keys(obj, &["mode", "policy"]);
            let (Ok(_), Ok(_)) = (mode, policy) else {
                return Err(Abort);
            };
            Ok(())
        };
        assert_eq!(
            issues_json(parse(&val(r#"{"mode":"x","policy":null,"b":1,"a":2}"#), schema)),
            concat!(
                r#"[{"received":"x","code":"invalid_enum_value","options":["credit","debit"],"path":["mode"],"message":"Invalid enum value. Expected 'credit' | 'debit', received 'x'"},"#,
                r#"{"received":null,"code":"invalid_literal","expected":"clamp","path":["policy"],"message":"Invalid literal value, expected \"clamp\""},"#,
                r#"{"code":"unrecognized_keys","keys":["b","a"],"path":[],"message":"Unrecognized key(s) in object: 'b', 'a'"}]"#
            )
        );
        assert_eq!(
            issues_json(parse(&val(r#"{"mode":5}"#), schema)),
            r#"[{"expected":"'credit' | 'debit'","received":"number","code":"invalid_type","path":["mode"],"message":"Expected 'credit' | 'debit', received number"}]"#
        );
    }

    #[test]
    fn union_reports_option_issues_like_zod() {
        let schema = |cx: &mut Zctx, v: Option<&JsVal>| {
            let obj = cx.object(v)?;
            cx.field(obj, "url", |cx, v| {
                cx.union(
                    v,
                    |cx, v| cx.optional(v, |cx, v| cx.string(v, &[StrCheck::Trim, StrCheck::Max(3)])),
                    |cx, v| cx.literal_str(v, "").map(|()| Some(String::new())),
                )
            })
        };
        assert_eq!(
            issues_json(parse(&val(r#"{"url":5}"#), schema)),
            concat!(
                r#"[{"code":"invalid_union","unionErrors":["#,
                r#"{"issues":[{"code":"invalid_type","expected":"string","received":"number","path":["url"],"message":"Expected string, received number"}],"name":"ZodError"},"#,
                r#"{"issues":[{"received":5,"code":"invalid_literal","expected":"","path":["url"],"message":"Invalid literal value, expected \"\""}],"name":"ZodError"}],"#,
                r#""path":["url"],"message":"Invalid input"}]"#
            )
        );
        assert_eq!(
            issues_json(parse(&val(r#"{"url":"abcdef"}"#), schema)),
            r#"[{"code":"too_big","maximum":3,"type":"string","inclusive":true,"exact":false,"message":"String must contain at most 3 character(s)","path":["url"]}]"#
        );
        assert_eq!(parse(&val(r#"{"url":"  ab  "}"#), schema).unwrap(), Some("ab".to_string()));
        assert_eq!(parse(&val(r#"{}"#), schema).unwrap(), None);
    }

    #[test]
    fn coerce_number_follows_javascript_number() {
        let run = |json: &str| {
            let value = val(json);
            let obj = value.get("v");
            let mut cx = Zctx::default();
            let result = cx.coerce_number(obj, &[]);
            (result.ok(), cx.thrown, cx.issues.len())
        };
        assert_eq!(run(r#"{"v":"0x10"}"#).0, Some(16.0));
        assert_eq!(run(r#"{"v":"1e2"}"#).0, Some(100.0));
        assert_eq!(run(r#"{"v":" \n .5 "}"#).0, Some(0.5));
        assert_eq!(run(r#"{"v":""}"#).0, Some(0.0));
        assert_eq!(run(r#"{"v":null}"#).0, Some(0.0));
        assert_eq!(run(r#"{"v":[5]}"#).0, Some(5.0));
        assert_eq!(run(r#"{"v":[]}"#).0, Some(0.0));
        assert_eq!(run(r#"{"v":"Infinity"}"#).0, Some(f64::INFINITY));
        assert_eq!(run(r#"{"v":[1,2]}"#), (None, None, 1));
        assert_eq!(run(r#"{"v":"1_0"}"#), (None, None, 1));
        assert_eq!(run(r#"{"v":"-0x10"}"#), (None, None, 1));
        assert_eq!(run(r#"{"v":"nan"}"#), (None, None, 1));
        assert_eq!(run(r#"{}"#), (None, None, 1));
        let thrown = run(r#"{"v":{"toString":1}}"#);
        assert_eq!(thrown.1.as_deref(), Some("Cannot convert object to primitive value"));
    }

    #[test]
    fn js_trim_matches_string_prototype_trim() {
        assert_eq!(js_trim("\u{feff} a b\u{3000}\u{2028}"), "a b");
        assert_eq!(js_trim("\u{85}a\u{85}"), "\u{85}a\u{85}");
    }
}
