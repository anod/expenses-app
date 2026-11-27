//! Emulation of V8 12.4 `JSON.parse` (values and error text) plus the body-parser 1.20
//! "strict" wrapper, so malformed request bodies produce the same
//! `{"error":"BAD_REQUEST","message":...}` text the Node service returns.
//!
//! Positions are UTF-16 code-unit offsets like in V8. The parser is iterative (explicit
//! continuation stack) so a 100 KB body of `[` cannot overflow the native stack.

use crate::jsval::JsVal;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tok {
    Str,
    Num,
    LBrace,
    RBrace,
    LBrack,
    RBrack,
    Colon,
    Comma,
    True,
    False,
    Null,
    Illegal,
    Eos,
}

fn is_ws(c: u16) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

fn classify(c: u16) -> Tok {
    match c {
        0x22 => Tok::Str,
        0x30..=0x39 | 0x2d => Tok::Num,
        0x7b => Tok::LBrace,
        0x7d => Tok::RBrace,
        0x5b => Tok::LBrack,
        0x5d => Tok::RBrack,
        0x3a => Tok::Colon,
        0x2c => Tok::Comma,
        0x74 => Tok::True,
        0x66 => Tok::False,
        0x6e => Tok::Null,
        _ => Tok::Illegal,
    }
}

fn is_digit(c: u16) -> bool {
    (0x30..=0x39).contains(&c)
}

fn is_number_part(c: u16) -> bool {
    is_digit(c) || matches!(c, 0x2e | 0x65 | 0x45 | 0x2b | 0x2d)
}

fn hex_value(c: u16) -> Option<u32> {
    match c {
        0x30..=0x39 => Some(u32::from(c - 0x30)),
        0x61..=0x66 => Some(u32::from(c - 0x61) + 10),
        0x41..=0x46 => Some(u32::from(c - 0x41) + 10),
        _ => None,
    }
}

const MSG_PROP_NAME_OR_RBRACE: &str = "Expected property name or '}'";
const MSG_COLON_AFTER_NAME: &str = "Expected ':' after property name";
const MSG_COMMA_OR_RBRACE: &str = "Expected ',' or '}' after property value";
const MSG_COMMA_OR_RBRACK: &str = "Expected ',' or ']' after array element";
const MSG_DOUBLE_QUOTED_NAME: &str = "Expected double-quoted property name";
const MSG_NON_WHITESPACE: &str = "Unexpected non-whitespace character after JSON";
const MSG_NO_NUMBER_AFTER_MINUS: &str = "No number after minus sign";
const MSG_UNTERMINATED_FRACTION: &str = "Unterminated fractional number";
const MSG_EXPONENT_MISSING: &str = "Exponent part is missing a number";
const MSG_UNTERMINATED_STRING: &str = "Unterminated string";
const MSG_BAD_CONTROL: &str = "Bad control character in string literal";
const MSG_BAD_ESCAPE: &str = "Bad escaped character";
const MSG_BAD_UNICODE: &str = "Bad Unicode escape";

enum Frame {
    Arr(Vec<JsVal>),
    Obj {
        entries: Vec<(String, JsVal)>,
        index: Option<HashMap<String, usize>>,
        key: String,
    },
}

struct Parser<'a> {
    src: &'a [u16],
    pos: usize,
}

type PResult<T> = Result<T, String>;

impl<'a> Parser<'a> {
    fn cur(&self) -> Option<u16> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.cur() {
            if is_ws(c) {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Tok {
        self.skip_ws();
        match self.cur() {
            None => Tok::Eos,
            Some(c) => classify(c),
        }
    }

    fn check(&mut self, tok: Tok) -> bool {
        if self.peek() == tok {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: Tok, msg: &'static str) -> PResult<()> {
        let seen = self.peek();
        if seen == tok {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.report(seen, Some(msg)))
        }
    }

    fn file_location(&self) -> (usize, usize) {
        let end = self.pos;
        let mut line = 1usize;
        let mut last_break = 0usize;
        let mut cursor = 0usize;
        while cursor < end {
            if self.src[cursor] == 0x0d && cursor + 1 < end && self.src[cursor + 1] == 0x0a {
                cursor += 1;
            }
            if self.src[cursor] == 0x0d || self.src[cursor] == 0x0a {
                line += 1;
                last_break = cursor + 1;
            }
            cursor += 1;
        }
        (line, 1 + (cursor - last_break))
    }

    fn sub(&self, from: usize, to: usize) -> String {
        String::from_utf16_lossy(&self.src[from..to.min(self.src.len())])
    }

    fn is_special_source(&self) -> bool {
        let s = String::from_utf16_lossy(self.src);
        matches!(s.as_str(), "[object Object]" | "NaN" | "Infinity" | "undefined")
    }

    /// `ReportUnexpectedToken(token, errorMessage)`.
    fn report(&self, tok: Tok, msg: Option<&'static str>) -> String {
        let pos = self.pos;
        if let Some(m) = msg {
            let (line, col) = self.file_location();
            if m == MSG_NON_WHITESPACE {
                return format!("{m} at position {pos} (line {line} column {col})");
            }
            return format!("{m} in JSON at position {pos} (line {line} column {col})");
        }
        match tok {
            Tok::Eos => "Unexpected end of JSON input".to_string(),
            Tok::Num => {
                let (line, col) = self.file_location();
                format!("Unexpected number in JSON at position {pos} (line {line} column {col})")
            }
            Tok::Str => {
                let (line, col) = self.file_location();
                format!("Unexpected string in JSON at position {pos} (line {line} column {col})")
            }
            _ => {
                if self.is_special_source() {
                    return format!("\"{}\" is not valid JSON", String::from_utf16_lossy(self.src));
                }
                let len = self.src.len();
                let ch = self.sub(pos, pos + 1);
                if len < 21 {
                    format!("Unexpected token '{ch}', \"{}\" is not valid JSON", self.sub(0, len))
                } else if pos < 10 {
                    format!(
                        "Unexpected token '{ch}', \"{}\"... is not valid JSON",
                        self.sub(0, pos + 10)
                    )
                } else if pos < len - 10 {
                    format!(
                        "Unexpected token '{ch}', ...\"{}\"... is not valid JSON",
                        self.sub(pos - 10, pos + 10)
                    )
                } else {
                    format!(
                        "Unexpected token '{ch}', ...\"{}\" is not valid JSON",
                        self.sub(pos - 10, len)
                    )
                }
            }
        }
    }

    /// `ReportUnexpectedCharacter`: classify by the character under the cursor.
    fn report_char(&self) -> String {
        let tok = match self.cur() {
            None => Tok::Eos,
            Some(c) if c <= 0xff => classify(c),
            Some(_) => Tok::Illegal,
        };
        self.report(tok, None)
    }

    fn scan_literal(&mut self, word: &str) -> PResult<()> {
        let bytes = word.as_bytes();
        // The first character matched when the token was classified.
        self.pos += 1;
        for &expected in &bytes[1..] {
            match self.cur() {
                None => return Err(self.report(Tok::Eos, None)),
                Some(c) if c == u16::from(expected) => self.pos += 1,
                Some(_) => return Err(self.report_char()),
            }
        }
        Ok(())
    }

    fn scan_string(&mut self) -> PResult<String> {
        let mut units: Vec<u16> = Vec::new();
        loop {
            let start = self.pos;
            while let Some(c) = self.cur() {
                if c == 0x22 || c == 0x5c || c < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            units.extend_from_slice(&self.src[start..self.pos]);
            let Some(c) = self.cur() else {
                return Err(self.report(Tok::Illegal, Some(MSG_UNTERMINATED_STRING)));
            };
            if c == 0x22 {
                self.pos += 1;
                return Ok(String::from_utf16_lossy(&units));
            }
            if c == 0x5c {
                self.pos += 1;
                let Some(e) = self.cur() else {
                    return Err(self.report_char());
                };
                if e > 0xff {
                    return Err(self.report_char());
                }
                match e as u8 {
                    b'"' | b'\\' | b'/' => units.push(e),
                    b'b' => units.push(0x08),
                    b't' => units.push(0x09),
                    b'n' => units.push(0x0a),
                    b'f' => units.push(0x0c),
                    b'r' => units.push(0x0d),
                    b'u' => {
                        let mut value: u32 = 0;
                        for _ in 0..4 {
                            self.pos += 1;
                            match self.cur().and_then(hex_value) {
                                Some(d) => value = value * 16 + d,
                                None => {
                                    return Err(self.report(Tok::Illegal, Some(MSG_BAD_UNICODE)))
                                }
                            }
                        }
                        units.push(value as u16);
                    }
                    _ => return Err(self.report(Tok::Illegal, Some(MSG_BAD_ESCAPE))),
                }
                self.pos += 1;
                continue;
            }
            return Err(self.report(Tok::Illegal, Some(MSG_BAD_CONTROL)));
        }
    }

    fn parse_number(&mut self) -> PResult<JsVal> {
        let start = self.pos;
        let mut sign_negative = false;
        if self.cur() == Some(0x2d) {
            sign_negative = true;
            self.pos += 1;
        }
        let mut c = self.cur();
        if c == Some(0x30) {
            self.pos += 1;
            c = self.cur();
            match c {
                Some(ch) if ch <= 0xff && is_number_part(ch) => {
                    if is_digit(ch) {
                        return Err(self.report(Tok::Num, None));
                    }
                }
                _ => {
                    if !sign_negative {
                        return Ok(JsVal::Num(0.0));
                    }
                }
            }
        } else {
            let digits_start = self.pos;
            while let Some(ch) = self.cur() {
                if is_digit(ch) {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if digits_start == self.pos {
                return Err(self.report(Tok::Illegal, Some(MSG_NO_NUMBER_AFTER_MINUS)));
            }
            c = self.cur();
            let continues = matches!(c, Some(ch) if ch <= 0xff && is_number_part(ch));
            if !continues {
                return Ok(JsVal::Num(self.number_text(start)));
            }
        }
        if self.cur() == Some(0x2e) {
            self.pos += 1;
            if !matches!(self.cur(), Some(ch) if is_digit(ch)) {
                return Err(self.report(Tok::Illegal, Some(MSG_UNTERMINATED_FRACTION)));
            }
            while matches!(self.cur(), Some(ch) if is_digit(ch)) {
                self.pos += 1;
            }
        }
        if matches!(self.cur(), Some(0x65) | Some(0x45)) {
            self.pos += 1;
            if matches!(self.cur(), Some(0x2b) | Some(0x2d)) {
                self.pos += 1;
            }
            if !matches!(self.cur(), Some(ch) if is_digit(ch)) {
                return Err(self.report(Tok::Illegal, Some(MSG_EXPONENT_MISSING)));
            }
            while matches!(self.cur(), Some(ch) if is_digit(ch)) {
                self.pos += 1;
            }
        }
        Ok(JsVal::Num(self.number_text(start)))
    }

    fn number_text(&self, start: usize) -> f64 {
        let text: String = self.src[start..self.pos].iter().map(|&c| c as u8 as char).collect();
        text.parse::<f64>().unwrap_or(f64::NAN)
    }

    fn parse_value(&mut self) -> PResult<JsVal> {
        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let mut value = loop {
                match self.peek() {
                    Tok::Str => {
                        self.pos += 1;
                        break JsVal::Str(self.scan_string()?);
                    }
                    Tok::Num => break self.parse_number()?,
                    Tok::LBrace => {
                        self.pos += 1;
                        if self.check(Tok::RBrace) {
                            break JsVal::Obj(Vec::new());
                        }
                        let key = self.parse_key(MSG_PROP_NAME_OR_RBRACE)?;
                        stack.push(Frame::Obj {
                            entries: Vec::new(),
                            index: None,
                            key,
                        });
                        continue;
                    }
                    Tok::LBrack => {
                        self.pos += 1;
                        if self.check(Tok::RBrack) {
                            break JsVal::Arr(Vec::new());
                        }
                        stack.push(Frame::Arr(Vec::new()));
                        continue;
                    }
                    Tok::True => {
                        self.scan_literal("true")?;
                        break JsVal::Bool(true);
                    }
                    Tok::False => {
                        self.scan_literal("false")?;
                        break JsVal::Bool(false);
                    }
                    Tok::Null => {
                        self.scan_literal("null")?;
                        break JsVal::Null;
                    }
                    tok => return Err(self.report(tok, None)),
                }
            };
            // Feed the finished value into enclosing containers until one needs another value.
            loop {
                match stack.pop() {
                    None => return Ok(value),
                    Some(Frame::Arr(mut items)) => {
                        items.push(value);
                        if self.check(Tok::Comma) {
                            stack.push(Frame::Arr(items));
                            break;
                        }
                        self.expect(Tok::RBrack, MSG_COMMA_OR_RBRACK)?;
                        value = JsVal::Arr(items);
                    }
                    Some(Frame::Obj {
                        mut entries,
                        mut index,
                        key,
                    }) => {
                        insert_property(&mut entries, &mut index, key, value);
                        if self.check(Tok::Comma) {
                            let key = self.parse_key(MSG_DOUBLE_QUOTED_NAME)?;
                            stack.push(Frame::Obj {
                                entries,
                                index,
                                key,
                            });
                            break;
                        }
                        self.expect(Tok::RBrace, MSG_COMMA_OR_RBRACE)?;
                        value = JsVal::Obj(entries);
                    }
                }
            }
        }
    }

    /// `ExpectNext(STRING, msg)`, scan the key, then `ExpectNext(COLON)`.
    fn parse_key(&mut self, msg: &'static str) -> PResult<String> {
        self.expect(Tok::Str, msg)?;
        let key = self.scan_string()?;
        self.expect(Tok::Colon, MSG_COLON_AFTER_NAME)?;
        Ok(key)
    }
}

fn insert_property(
    entries: &mut Vec<(String, JsVal)>,
    index: &mut Option<HashMap<String, usize>>,
    key: String,
    value: JsVal,
) {
    if let Some(map) = index.as_mut() {
        if let Some(&i) = map.get(&key) {
            entries[i].1 = value;
            return;
        }
        map.insert(key.clone(), entries.len());
        entries.push((key, value));
        return;
    }
    if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = value;
        return;
    }
    entries.push((key, value));
    if entries.len() > 32 {
        *index = Some(
            entries
                .iter()
                .enumerate()
                .map(|(i, (k, _))| (k.clone(), i))
                .collect(),
        );
    }
}

/// `JSON.parse(text)` over UTF-16 code units.
pub fn parse(src: &[u16]) -> Result<JsVal, String> {
    let mut p = Parser { src, pos: 0 };
    let value = p.parse_value()?;
    let next = p.peek();
    if next != Tok::Eos {
        return Err(p.report(next, Some(MSG_NON_WHITESPACE)));
    }
    Ok(value)
}

/// body-parser's JSON strict mode: an empty body is `{}`; anything whose first
/// non-whitespace character is not `{` or `[` is rejected with the message V8 produces for
/// a `#`-masked copy of the text (the mask is then replaced by the original characters).
pub fn parse_body_text(text: &[u16]) -> Result<JsVal, String> {
    if text.is_empty() {
        return Ok(JsVal::empty_object());
    }
    let first = text.iter().position(|&c| !is_ws(c));
    match first {
        Some(i) if text[i] == 0x7b || text[i] == 0x5b => parse(text),
        Some(i) => Err(strict_error(text, Some(i))),
        None => Err(strict_error(text, None)),
    }
}

fn strict_error(text: &[u16], index: Option<usize>) -> String {
    let partial: Vec<u16> = match index {
        Some(i) => {
            let mut p = text[..i].to_vec();
            p.extend(std::iter::repeat(0x23u16).take(text.len() - i));
            p
        }
        None => Vec::new(),
    };
    let message = match parse(&partial) {
        Err(m) => m,
        Ok(_) => "strict violation".to_string(),
    };
    let Some(index) = index else {
        return message;
    };
    // Replace every run of '#' with the same number of original characters.
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '#' {
            let mut run = 1usize;
            while chars.peek() == Some(&'#') {
                chars.next();
                run += 1;
            }
            let end = (index + run).min(text.len());
            out.push_str(&String::from_utf16_lossy(&text[index.min(end)..end]));
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(s: &str) -> String {
        let units: Vec<u16> = s.encode_utf16().collect();
        match parse_body_text(&units) {
            Ok(v) => panic!("expected error for {s:?}, got {v:?}"),
            Err(e) => e,
        }
    }

    fn ok(s: &str) -> JsVal {
        let units: Vec<u16> = s.encode_utf16().collect();
        parse_body_text(&units).unwrap_or_else(|e| panic!("{s:?}: {e}"))
    }

    #[test]
    fn matches_v8_object_and_array_errors() {
        assert_eq!(
            err("{bad"),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
        );
        assert_eq!(
            err("{\"a\""),
            "Expected ':' after property name in JSON at position 4 (line 1 column 5)"
        );
        assert_eq!(err("{\"a\":"), "Unexpected end of JSON input");
        assert_eq!(
            err("{\"a\":1"),
            "Expected ',' or '}' after property value in JSON at position 6 (line 1 column 7)"
        );
        assert_eq!(
            err("{\"a\":1,}"),
            "Expected double-quoted property name in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            err("[1,2"),
            "Expected ',' or ']' after array element in JSON at position 4 (line 1 column 5)"
        );
        assert_eq!(err("[1,]"), "Unexpected token ']', \"[1,]\" is not valid JSON");
        assert_eq!(err("[}"), "Unexpected token '}', \"[}\" is not valid JSON");
        assert_eq!(
            err("{]"),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
        );
        assert_eq!(
            err("{\"a\":1} x"),
            "Unexpected non-whitespace character after JSON at position 8 (line 1 column 9)"
        );
    }

    #[test]
    fn matches_v8_literal_number_and_string_errors() {
        assert_eq!(
            err("{\"a\":tru}"),
            "Unexpected token '}', \"{\"a\":tru}\" is not valid JSON"
        );
        assert_eq!(
            err("{\"a\":01}"),
            "Unexpected number in JSON at position 6 (line 1 column 7)"
        );
        assert_eq!(
            err("{\"a\":-}"),
            "No number after minus sign in JSON at position 6 (line 1 column 7)"
        );
        assert_eq!(
            err("{\"a\":1.}"),
            "Unterminated fractional number in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            err("{\"a\":1e}"),
            "Exponent part is missing a number in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            err("{\"a\":\"abc"),
            "Unterminated string in JSON at position 9 (line 1 column 10)"
        );
        assert_eq!(
            err("{\"a\":\"\\x\"}"),
            "Bad escaped character in JSON at position 7 (line 1 column 8)"
        );
        assert_eq!(
            err("{\"a\":\"\\u12G4\"}"),
            "Bad Unicode escape in JSON at position 10 (line 1 column 11)"
        );
        assert_eq!(err("{\"a\":\"\\"), "Unexpected end of JSON input");
        assert_eq!(
            err("{\"a\":\"ab\nc\"}"),
            "Bad control character in string literal in JSON at position 8 (line 1 column 9)"
        );
        assert_eq!(
            err("{\"a\":\"\u{1}\"}"),
            "Bad control character in string literal in JSON at position 6 (line 1 column 7)"
        );
        assert_eq!(
            err("{\"a\":nulll}"),
            "Expected ',' or '}' after property value in JSON at position 9 (line 1 column 10)"
        );
    }

    #[test]
    fn strict_mode_masks_non_container_bodies() {
        assert_eq!(err("abc"), "Unexpected token 'a', \"abc\" is not valid JSON");
        assert_eq!(err("\t\t\tz"), "Unexpected token 'z', \"\t\t\tz\" is not valid JSON");
        assert_eq!(
            err(&"x".repeat(34)),
            format!("Unexpected token 'x', \"{}\"... is not valid JSON", "x".repeat(10))
        );
        assert_eq!(err("null"), "Unexpected token 'n', \"null\" is not valid JSON");
        assert_eq!(err("  \n"), "Unexpected end of JSON input");
        assert_eq!(err("[object Object]"), "\"[object Object]\" is not valid JSON");
    }

    #[test]
    fn context_windows_for_long_sources() {
        let long = format!("{{\"{}\": x}}", "a".repeat(31));
        assert_eq!(
            err(&long),
            format!(
                "Unexpected token 'x', ...\"{}\": x}}\" is not valid JSON",
                "a".repeat(7)
            )
        );
        assert_eq!(
            err("[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,?]"),
            "Unexpected token '?', ...\",20,21,22,?]\" is not valid JSON"
        );
    }

    #[test]
    fn parses_values_with_last_duplicate_winning_at_first_position() {
        let v = ok("{\"a\":1,\"b\":[true,null,\"x\\u0041\"],\"a\":2.5e1}");
        assert_eq!(
            v,
            JsVal::Obj(vec![
                ("a".into(), JsVal::Num(25.0)),
                (
                    "b".into(),
                    JsVal::Arr(vec![JsVal::Bool(true), JsVal::Null, JsVal::Str("xA".into())])
                ),
            ])
        );
        assert_eq!(ok(""), JsVal::empty_object());
        assert_eq!(ok("{\"n\":-0}").get("n").and_then(JsVal::as_f64).map(f64::is_sign_negative), Some(true));
        assert!(ok("{\"n\":1e999}").get("n").and_then(JsVal::as_f64).unwrap().is_infinite());
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let depth = 100_000;
        let text = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let units: Vec<u16> = text.encode_utf16().collect();
        assert!(parse_body_text(&units).is_ok());
        let unterminated: Vec<u16> = "[".repeat(depth).encode_utf16().collect();
        assert!(parse_body_text(&unterminated).is_err());
    }
}
