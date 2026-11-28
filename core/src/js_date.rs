//! `Date.parse` as Node 22 evaluates it (V8 12.4.254.21).
//!
//! This is a line-by-line port of V8's `DateParser` (`src/date/dateparser.h`,
//! `dateparser-inl.h`, `dateparser.cc`) and of `ParseDateTimeString`,
//! `MakeDay`, `MakeTime`, `MakeDate` and `TimeClip` (`src/builtins/builtins-date.cc`,
//! `src/date/date.cc`). V8 is Copyright the V8 project authors and licensed under
//! BSD-3-Clause; see `LICENSE-V8` in the crate root.
//!
//! The parser takes the ES5 ISO 8601 form first. Anything left over is handed
//! to V8's legacy parser, which is not standardized. Its quirks are kept on purpose:
//! - `2026-02-30` rolls over to March 2.
//! - `March 7` resolves to the year 2001.
//! - `7.3.2026` means July 3.
//! - Unknown words before the first number are ignored, so `nonsense 2026` is valid.
//!
//! The fixture `tests/fixtures/js-date-parse.json` pins this behavior.
//! `scripts/js-date-parse-golden.mjs` regenerates it and checks it against Node.
//!
//! Runtime-specific differences that are *not* reproduced:
//! - **Local time zone.** Date-time forms without an offset (and every legacy
//!   string without a zone) are local time in V8. Here they are evaluated as UTC,
//!   which matches the deployed Node container (no `TZ` is set, so it runs in UTC).
//!   Another zone shifts the returned milliseconds. It only changes valid-versus-NaN
//!   within one day of the ±8.64e15 ms limit (years ±275760).
//! - **Other engines and versions.** SpiderMonkey and JavaScriptCore accept
//!   different legacy strings. A future V8 may also change its legacy grammar. The
//!   fixture records the Node and V8 versions it was generated with.

const NONE: i32 = i32::MAX;
const MAX_SIGNIFICANT_DIGITS: i32 = 9;
const SMI_MAX: u32 = i32::MAX as u32;

const MS_PER_DAY: f64 = 86_400_000.0;
const MAX_TIME_IN_MS: f64 = 8.64e15;
const MAX_TIME_BEFORE_UTC_IN_MS: f64 = MAX_TIME_IN_MS + 30.0 * MS_PER_DAY;

/// `Date.parse(s)` in epoch milliseconds, or `None` where JS returns `NaN`.
/// `s` is not trimmed, like `Date.parse`.
pub fn js_date_parse(s: &str) -> Option<f64> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let out = parse(&units)?;
    let day = make_day(out.year, out.month, out.day)?;
    let time = make_time(out.hour, out.minute, out.second, out.millisecond);
    let mut date = time + day * MS_PER_DAY;
    match out.utc_offset {
        None if (-MAX_TIME_BEFORE_UTC_IN_MS..=MAX_TIME_BEFORE_UTC_IN_MS).contains(&date) => {
            // DateCache::ToUTC(int64) with a zero local offset.
            date = (date as i64) as f64;
        }
        None => return None,
        Some(seconds) => date -= f64::from(seconds) * 1000.0,
    }
    (-MAX_TIME_IN_MS..=MAX_TIME_IN_MS)
        .contains(&date)
        .then(|| date.trunc())
}

fn between(x: i32, lo: i32, hi: i32) -> bool {
    (x.wrapping_sub(lo) as u32) <= (hi.wrapping_sub(lo) as u32)
}

fn is_minute(x: i32) -> bool {
    between(x, 0, 59)
}
fn is_hour(x: i32) -> bool {
    between(x, 0, 23)
}
fn is_second(x: i32) -> bool {
    between(x, 0, 59)
}
fn is_hour12(x: i32) -> bool {
    between(x, 0, 12)
}
fn is_millisecond(x: i32) -> bool {
    between(x, 0, 999)
}
fn is_month(x: i32) -> bool {
    between(x, 1, 12)
}
fn is_day(x: i32) -> bool {
    between(x, 1, 31)
}

/// ES `WhiteSpace`: Zs plus TAB, VT, FF and BOM.
fn is_white_space(c: u32) -> bool {
    matches!(
        c,
        0x09 | 0x0B | 0x0C | 0x20 | 0xA0 | 0x1680 | 0x2000
            ..=0x200A | 0x202F | 0x205F | 0x3000 | 0xFEFF
    )
}

fn is_white_space_or_line_terminator(c: u32) -> bool {
    is_white_space(c) || matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// Reads UTF-16 code units; a NUL unit reads as the end of input, as in V8.
struct InputReader<'a> {
    index: usize,
    buffer: &'a [u16],
    ch: u32,
}

impl<'a> InputReader<'a> {
    fn new(buffer: &'a [u16]) -> Self {
        let mut reader = Self {
            index: 0,
            buffer,
            ch: 0,
        };
        reader.next();
        reader
    }

    fn position(&self) -> usize {
        self.index
    }

    fn next(&mut self) {
        self.ch = self.buffer.get(self.index).map_or(0, |&c| u32::from(c));
        self.index += 1;
    }

    fn read_unsigned_numeral(&mut self) -> i32 {
        let mut n = 0;
        let mut i = 0;
        while self.ch == u32::from(b'0') {
            self.next();
        }
        while self.is_ascii_digit() {
            if i < MAX_SIGNIFICANT_DIGITS {
                n = n * 10 + (self.ch - u32::from(b'0')) as i32;
            }
            i += 1;
            self.next();
        }
        n
    }

    fn read_word(&mut self, prefix: &mut [u32; 3]) -> i32 {
        let mut len = 0;
        while self.is_ascii_alpha_or_above() && !self.is_white_space_char() {
            if len < prefix.len() {
                prefix[len] = self.ch | 0x20;
            }
            self.next();
            len += 1;
        }
        for slot in prefix.iter_mut().skip(len) {
            *slot = 0;
        }
        len as i32
    }

    fn skip(&mut self, c: u8) -> bool {
        if self.ch == u32::from(c) {
            self.next();
            return true;
        }
        false
    }

    fn skip_white_space(&mut self) -> bool {
        if is_white_space_or_line_terminator(self.ch) {
            self.next();
            return true;
        }
        false
    }

    fn skip_parentheses(&mut self) -> bool {
        if self.ch != u32::from(b'(') {
            return false;
        }
        let mut balance = 0;
        loop {
            if self.ch == u32::from(b')') {
                balance -= 1;
            } else if self.ch == u32::from(b'(') {
                balance += 1;
            }
            self.next();
            if !(balance > 0 && self.ch != 0) {
                return true;
            }
        }
    }

    fn is_end(&self) -> bool {
        self.ch == 0
    }
    fn is_ascii_digit(&self) -> bool {
        (u32::from(b'0')..=u32::from(b'9')).contains(&self.ch)
    }
    fn is_ascii_alpha_or_above(&self) -> bool {
        self.ch >= u32::from(b'A')
    }
    fn is_white_space_char(&self) -> bool {
        is_white_space(self.ch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeywordType {
    Invalid,
    MonthName,
    TimeZoneName,
    TimeSeparator,
    AmPm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tag {
    Invalid,
    Unknown,
    WhiteSpace,
    Number,
    Symbol,
    EndOfInput,
    Keyword(KeywordType),
}

#[derive(Clone, Copy, Debug)]
struct DateToken {
    tag: Tag,
    length: i32,
    value: i32,
}

impl DateToken {
    fn new(tag: Tag, length: i32, value: i32) -> Self {
        Self { tag, length, value }
    }
    fn keyword(kind: KeywordType, value: i32, length: i32) -> Self {
        Self::new(Tag::Keyword(kind), length, value)
    }
    fn number(value: i32, length: i32) -> Self {
        Self::new(Tag::Number, length, value)
    }
    fn symbol(symbol: u8) -> Self {
        Self::new(Tag::Symbol, 1, i32::from(symbol))
    }
    fn end_of_input() -> Self {
        Self::new(Tag::EndOfInput, 0, -1)
    }
    fn white_space(length: i32) -> Self {
        Self::new(Tag::WhiteSpace, length, -1)
    }
    fn unknown() -> Self {
        Self::new(Tag::Unknown, 1, -1)
    }
    fn invalid() -> Self {
        Self::new(Tag::Invalid, 0, -1)
    }

    fn is_invalid(&self) -> bool {
        self.tag == Tag::Invalid
    }
    fn is_number(&self) -> bool {
        self.tag == Tag::Number
    }
    fn is_white_space(&self) -> bool {
        self.tag == Tag::WhiteSpace
    }
    fn is_end_of_input(&self) -> bool {
        self.tag == Tag::EndOfInput
    }
    fn is_symbol(&self, symbol: u8) -> bool {
        self.tag == Tag::Symbol && self.value == i32::from(symbol)
    }
    fn is_keyword_type(&self, kind: KeywordType) -> bool {
        self.tag == Tag::Keyword(kind)
    }
    fn is_fixed_length_number(&self, length: i32) -> bool {
        self.is_number() && self.length == length
    }
    fn is_ascii_sign(&self) -> bool {
        self.tag == Tag::Symbol && (self.value == i32::from(b'-') || self.value == i32::from(b'+'))
    }
    fn ascii_sign(&self) -> i32 {
        44 - self.value
    }
    fn is_keyword_z(&self) -> bool {
        self.is_keyword_type(KeywordType::TimeZoneName) && self.length == 1 && self.value == 0
    }
}

const KEYWORDS: [(&[u8; 3], KeywordType, i32); 27] = [
    (b"jan", KeywordType::MonthName, 1),
    (b"feb", KeywordType::MonthName, 2),
    (b"mar", KeywordType::MonthName, 3),
    (b"apr", KeywordType::MonthName, 4),
    (b"may", KeywordType::MonthName, 5),
    (b"jun", KeywordType::MonthName, 6),
    (b"jul", KeywordType::MonthName, 7),
    (b"aug", KeywordType::MonthName, 8),
    (b"sep", KeywordType::MonthName, 9),
    (b"oct", KeywordType::MonthName, 10),
    (b"nov", KeywordType::MonthName, 11),
    (b"dec", KeywordType::MonthName, 12),
    (b"am\0", KeywordType::AmPm, 0),
    (b"pm\0", KeywordType::AmPm, 12),
    (b"ut\0", KeywordType::TimeZoneName, 0),
    (b"utc", KeywordType::TimeZoneName, 0),
    (b"z\0\0", KeywordType::TimeZoneName, 0),
    (b"gmt", KeywordType::TimeZoneName, 0),
    (b"cdt", KeywordType::TimeZoneName, -5),
    (b"cst", KeywordType::TimeZoneName, -6),
    (b"edt", KeywordType::TimeZoneName, -4),
    (b"est", KeywordType::TimeZoneName, -5),
    (b"mdt", KeywordType::TimeZoneName, -6),
    (b"mst", KeywordType::TimeZoneName, -7),
    (b"pdt", KeywordType::TimeZoneName, -7),
    (b"pst", KeywordType::TimeZoneName, -8),
    (b"t\0\0", KeywordType::TimeSeparator, 0),
];

/// Only month names may be longer than their three-letter key.
fn lookup_keyword(prefix: &[u32; 3], len: i32) -> (KeywordType, i32) {
    KEYWORDS
        .iter()
        .find(|(word, kind, _)| {
            word.iter().zip(prefix).all(|(&w, &p)| u32::from(w) == p)
                && (len <= 3 || *kind == KeywordType::MonthName)
        })
        .map_or((KeywordType::Invalid, 0), |&(_, kind, value)| (kind, value))
}

struct DateStringTokenizer<'a> {
    input: InputReader<'a>,
    next: DateToken,
}

impl<'a> DateStringTokenizer<'a> {
    fn new(mut input: InputReader<'a>) -> Self {
        let next = Self::scan(&mut input);
        Self { input, next }
    }

    fn next(&mut self) -> DateToken {
        let result = self.next;
        self.next = Self::scan(&mut self.input);
        result
    }

    fn peek(&self) -> DateToken {
        self.next
    }

    fn skip_symbol(&mut self, symbol: u8) -> bool {
        if self.next.is_symbol(symbol) {
            self.next = Self::scan(&mut self.input);
            return true;
        }
        false
    }

    fn scan(input: &mut InputReader<'_>) -> DateToken {
        let pre_pos = input.position();
        if input.is_end() {
            return DateToken::end_of_input();
        }
        if input.is_ascii_digit() {
            let n = input.read_unsigned_numeral();
            let length = (input.position() - pre_pos) as i32;
            return DateToken::number(n, length);
        }
        for symbol in [b':', b'-', b'+', b'.', b')'] {
            if input.skip(symbol) {
                return DateToken::symbol(symbol);
            }
        }
        if input.is_ascii_alpha_or_above() && !input.is_white_space_char() {
            let mut prefix = [0; 3];
            let length = input.read_word(&mut prefix);
            let (kind, value) = lookup_keyword(&prefix, length);
            return DateToken::keyword(kind, value, length);
        }
        if input.skip_white_space() {
            return DateToken::white_space((input.position() - pre_pos) as i32);
        }
        if input.skip_parentheses() {
            return DateToken::unknown();
        }
        input.next();
        DateToken::unknown()
    }
}

/// The milliseconds held by a fraction's first three significant digits.
fn read_milliseconds(token: DateToken) -> i32 {
    let mut number = token.value;
    let mut length = token.length;
    if length < 3 {
        if length == 1 {
            number *= 100;
        } else if length == 2 {
            number *= 10;
        }
    } else if length > 3 {
        length = length.min(MAX_SIGNIFICANT_DIGITS);
        let mut factor = 1;
        loop {
            factor *= 10;
            length -= 1;
            if length <= 3 {
                break;
            }
        }
        number /= factor;
    }
    number
}

struct TimeZoneComposer {
    sign: i32,
    hour: i32,
    minute: i32,
}

impl TimeZoneComposer {
    fn new() -> Self {
        Self {
            sign: NONE,
            hour: NONE,
            minute: NONE,
        }
    }
    fn set(&mut self, offset_in_hours: i32) {
        self.sign = if offset_in_hours < 0 { -1 } else { 1 };
        self.hour = offset_in_hours * self.sign;
        self.minute = 0;
    }
    fn set_sign(&mut self, sign: i32) {
        self.sign = if sign < 0 { -1 } else { 1 };
    }
    fn set_absolute_hour(&mut self, hour: i32) {
        self.hour = hour;
    }
    fn set_absolute_minute(&mut self, minute: i32) {
        self.minute = minute;
    }
    fn is_expecting(&self, n: i32) -> bool {
        self.hour != NONE && self.minute == NONE && is_minute(n)
    }
    fn is_utc(&self) -> bool {
        self.hour == 0 && self.minute == 0
    }
    fn is_empty(&self) -> bool {
        self.hour == NONE
    }

    /// `Some(None)` means no offset was given (local time).
    fn write(&self) -> Option<Option<i32>> {
        if self.sign == NONE {
            return Some(None);
        }
        let hour = if self.hour == NONE { 0 } else { self.hour };
        let minute = if self.minute == NONE { 0 } else { self.minute };
        // V8 does this in unsigned arithmetic, so large hours wrap around.
        let total = (hour as u32)
            .wrapping_mul(3600)
            .wrapping_add((minute as u32).wrapping_mul(60));
        if total > SMI_MAX {
            return None;
        }
        let total = total as i32;
        Some(Some(if self.sign < 0 { -total } else { total }))
    }
}

struct TimeComposer {
    comp: [i32; 4],
    index: usize,
    hour_offset: i32,
}

impl TimeComposer {
    fn new() -> Self {
        Self {
            comp: [0; 4],
            index: 0,
            hour_offset: NONE,
        }
    }
    fn is_empty(&self) -> bool {
        self.index == 0
    }
    fn is_expecting(&self, n: i32) -> bool {
        (self.index == 1 && is_minute(n))
            || (self.index == 2 && is_second(n))
            || (self.index == 3 && is_millisecond(n))
    }
    fn add(&mut self, n: i32) -> bool {
        if self.index < self.comp.len() {
            self.comp[self.index] = n;
            self.index += 1;
            return true;
        }
        false
    }
    fn add_final(&mut self, n: i32) -> bool {
        if !self.add(n) {
            return false;
        }
        while self.index < self.comp.len() {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        true
    }
    fn set_hour_offset(&mut self, n: i32) {
        self.hour_offset = n;
    }

    fn write(&mut self) -> Option<[i32; 4]> {
        while self.index < self.comp.len() {
            self.comp[self.index] = 0;
            self.index += 1;
        }
        let [mut hour, minute, second, millisecond] = self.comp;
        if self.hour_offset != NONE {
            if !is_hour12(hour) {
                return None;
            }
            hour %= 12;
            hour += self.hour_offset;
        }
        if !is_hour(hour)
            || !is_minute(minute)
            || !is_second(second)
            || !is_millisecond(millisecond)
        {
            // A 24th hour is allowed if minutes, seconds, and milliseconds are 0.
            if hour != 24 || minute != 0 || second != 0 || millisecond != 0 {
                return None;
            }
        }
        Some([hour, minute, second, millisecond])
    }
}

struct DayComposer {
    comp: [i32; 3],
    index: usize,
    named_month: i32,
    is_iso_date: bool,
}

impl DayComposer {
    fn new() -> Self {
        Self {
            comp: [0; 3],
            index: 0,
            named_month: NONE,
            is_iso_date: false,
        }
    }
    fn is_empty(&self) -> bool {
        self.index == 0
    }
    fn add(&mut self, n: i32) -> bool {
        if self.index < self.comp.len() {
            self.comp[self.index] = n;
            self.index += 1;
            return true;
        }
        false
    }
    fn set_named_month(&mut self, n: i32) {
        self.named_month = n;
    }
    fn set_iso_date(&mut self) {
        self.is_iso_date = true;
    }

    /// `(year, zero-based month, day)`.
    fn write(&mut self) -> Option<(i32, i32, i32)> {
        if self.index < 1 {
            return None;
        }
        // Day and month default to 1. V8 then always sees three components, so
        // its one-component branch below is unreachable (`March 7` is 2001).
        while self.index < self.comp.len() {
            self.comp[self.index] = 1;
            self.index += 1;
        }
        let mut year = 0;
        let month;
        let day;
        if self.named_month == NONE {
            if self.is_iso_date || (self.index == 3 && !is_day(self.comp[0])) {
                year = self.comp[0];
                month = self.comp[1];
                day = self.comp[2];
            } else {
                month = self.comp[0];
                day = self.comp[1];
                if self.index == 3 {
                    year = self.comp[2];
                }
            }
        } else {
            month = self.named_month;
            if self.index == 1 {
                day = self.comp[0];
            } else if !is_day(self.comp[0]) {
                year = self.comp[0];
                day = self.comp[1];
            } else {
                day = self.comp[0];
                year = self.comp[1];
            }
        }
        if !self.is_iso_date {
            if between(year, 0, 49) {
                year += 2000;
            } else if between(year, 50, 99) {
                year += 1900;
            }
        }
        // Years never leave the Smi range: numerals keep at most nine digits.
        if !is_month(month) || !is_day(day) {
            return None;
        }
        Some((year, month - 1, day))
    }
}

struct Parsed {
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    millisecond: i32,
    /// Seconds east of UTC; `None` for local time.
    utc_offset: Option<i32>,
}

fn parse(units: &[u16]) -> Option<Parsed> {
    let mut scanner = DateStringTokenizer::new(InputReader::new(units));
    let mut tz = TimeZoneComposer::new();
    let mut time = TimeComposer::new();
    let mut day = DayComposer::new();

    let next_unhandled_token = parse_es5_date_time(&mut scanner, &mut day, &mut time, &mut tz);
    if next_unhandled_token.is_invalid() {
        return None;
    }
    let mut has_read_number = !day.is_empty();
    let mut token = next_unhandled_token;
    while !token.is_end_of_input() {
        if token.is_number() {
            has_read_number = true;
            let n = token.value;
            if scanner.skip_symbol(b':') {
                if scanner.skip_symbol(b':') {
                    // n + "::"
                    if !time.is_empty() {
                        return None;
                    }
                    time.add(n);
                    time.add(0);
                } else {
                    // n + ":"
                    if !time.add(n) {
                        return None;
                    }
                    if scanner.peek().is_symbol(b'.') {
                        scanner.next();
                    }
                }
            } else if scanner.skip_symbol(b'.') && time.is_expecting(n) {
                time.add(n);
                if !scanner.peek().is_number() {
                    return None;
                }
                let ms = read_milliseconds(scanner.next());
                if ms < 0 {
                    return None;
                }
                time.add_final(ms);
            } else if tz.is_expecting(n) {
                tz.set_absolute_minute(n);
            } else if time.is_expecting(n) {
                time.add_final(n);
                // Require end, white space, "Z", "+" or "-" right after the time.
                let peek = scanner.peek();
                if !peek.is_end_of_input()
                    && !peek.is_white_space()
                    && !peek.is_keyword_z()
                    && !peek.is_ascii_sign()
                {
                    return None;
                }
            } else {
                if !day.add(n) {
                    return None;
                }
                scanner.skip_symbol(b'-');
            }
        } else if let Tag::Keyword(kind) = token.tag {
            let value = token.value;
            if kind == KeywordType::AmPm && !time.is_empty() {
                time.set_hour_offset(value);
            } else if kind == KeywordType::MonthName {
                day.set_named_month(value);
                scanner.skip_symbol(b'-');
            } else if kind == KeywordType::TimeZoneName && has_read_number {
                tz.set(value);
            } else {
                // Garbage words are illegal once a number has been read, and the
                // first number must be separated from garbage words.
                if has_read_number || scanner.peek().is_number() {
                    return None;
                }
            }
        } else if token.is_ascii_sign() && (tz.is_utc() || !time.is_empty()) {
            // A UTC offset, only after UTC or a time.
            tz.set_sign(token.ascii_sign());
            let mut n = 0;
            let mut length = 0;
            if scanner.peek().is_number() {
                let next_token = scanner.next();
                length = next_token.length;
                n = next_token.value;
            }
            has_read_number = true;
            if scanner.peek().is_symbol(b':') {
                tz.set_absolute_hour(n);
                tz.set_absolute_minute(NONE);
            } else if length == 2 || length == 1 {
                tz.set_absolute_hour(n);
                tz.set_absolute_minute(0);
            } else if length == 4 || length == 3 {
                tz.set_absolute_hour(n / 100);
                tz.set_absolute_minute(n % 100);
            } else {
                return None;
            }
        } else if (token.is_ascii_sign() || token.is_symbol(b')')) && has_read_number {
            return None;
        }
        // Other characters and white space are ignored.
        token = scanner.next();
    }

    let (year, month, day) = day.write()?;
    let [hour, minute, second, millisecond] = time.write()?;
    let utc_offset = tz.write()?;
    Some(Parsed {
        year,
        month,
        day,
        hour,
        minute,
        second,
        millisecond,
        utc_offset,
    })
}

/// `[('-'|'+')yy]yyyy[-MM[-DD]][THH:mm[:ss[.sss]][Z|(+|-)hh:mm]]`. Returns the
/// token the legacy parser continues with, `EndOfInput` when done, or `Invalid`.
fn parse_es5_date_time(
    scanner: &mut DateStringTokenizer<'_>,
    day: &mut DayComposer,
    time: &mut TimeComposer,
    tz: &mut TimeZoneComposer,
) -> DateToken {
    if scanner.peek().is_ascii_sign() {
        // Keep the sign token for the legacy parser in case it is not used.
        let sign_token = scanner.next();
        if !scanner.peek().is_fixed_length_number(6) {
            return sign_token;
        }
        let sign = sign_token.ascii_sign();
        let year = scanner.next().value;
        if sign < 0 && year == 0 {
            return sign_token;
        }
        day.add(sign * year);
    } else if scanner.peek().is_fixed_length_number(4) {
        day.add(scanner.next().value);
    } else {
        return scanner.next();
    }
    if scanner.skip_symbol(b'-') {
        if !scanner.peek().is_fixed_length_number(2) || !is_month(scanner.peek().value) {
            return scanner.next();
        }
        day.add(scanner.next().value);
        if scanner.skip_symbol(b'-') {
            if !scanner.peek().is_fixed_length_number(2) || !is_day(scanner.peek().value) {
                return scanner.next();
            }
            day.add(scanner.next().value);
        }
    }
    if !scanner.peek().is_keyword_type(KeywordType::TimeSeparator) {
        if !scanner.peek().is_end_of_input() {
            return scanner.next();
        }
    } else {
        scanner.next();
        if !scanner.peek().is_fixed_length_number(2) || !between(scanner.peek().value, 0, 24) {
            return DateToken::invalid();
        }
        // Allow 24:00[:00[.000]], but no other time starting with 24.
        let hour_is_24 = scanner.peek().value == 24;
        time.add(scanner.next().value);
        if !scanner.skip_symbol(b':') {
            return DateToken::invalid();
        }
        if !scanner.peek().is_fixed_length_number(2)
            || !is_minute(scanner.peek().value)
            || (hour_is_24 && scanner.peek().value > 0)
        {
            return DateToken::invalid();
        }
        time.add(scanner.next().value);
        if scanner.skip_symbol(b':') {
            if !scanner.peek().is_fixed_length_number(2)
                || !is_second(scanner.peek().value)
                || (hour_is_24 && scanner.peek().value > 0)
            {
                return DateToken::invalid();
            }
            time.add(scanner.next().value);
            if scanner.skip_symbol(b'.') {
                if !scanner.peek().is_number() || (hour_is_24 && scanner.peek().value > 0) {
                    return DateToken::invalid();
                }
                // Allow more or less than the mandated three digits.
                time.add(read_milliseconds(scanner.next()));
            }
        }
        if scanner.peek().is_keyword_z() {
            scanner.next();
            tz.set(0);
        } else if scanner.peek().is_symbol(b'+') || scanner.peek().is_symbol(b'-') {
            tz.set_sign(if scanner.next().value == i32::from(b'+') {
                1
            } else {
                -1
            });
            if scanner.peek().is_fixed_length_number(4) {
                // hhmm extension syntax.
                let hourmin = scanner.next().value;
                let (hour, min) = (hourmin / 100, hourmin % 100);
                if !is_hour(hour) || !is_minute(min) {
                    return DateToken::invalid();
                }
                tz.set_absolute_hour(hour);
                tz.set_absolute_minute(min);
            } else {
                if !scanner.peek().is_fixed_length_number(2) || !is_hour(scanner.peek().value) {
                    return DateToken::invalid();
                }
                tz.set_absolute_hour(scanner.next().value);
                if !scanner.skip_symbol(b':') {
                    return DateToken::invalid();
                }
                if !scanner.peek().is_fixed_length_number(2) || !is_minute(scanner.peek().value) {
                    return DateToken::invalid();
                }
                tz.set_absolute_minute(scanner.next().value);
            }
        }
        if !scanner.peek().is_end_of_input() {
            return DateToken::invalid();
        }
    }
    // Date-only forms without an offset are UTC; date-time forms are local.
    if tz.is_empty() && time.is_empty() {
        tz.set(0);
    }
    day.set_iso_date();
    DateToken::end_of_input()
}

/// `MakeDay` with V8's integer arithmetic (C-style truncating division).
fn make_day(year: i32, month: i32, date: i32) -> Option<f64> {
    if !(-1_000_000..=1_000_000).contains(&year) || !(-10_000_000..=10_000_000).contains(&month) {
        return None;
    }
    let mut y = year;
    let mut m = month;
    y += m / 12;
    m %= 12;
    if m < 0 {
        m += 12;
        y -= 1;
    }
    const YEAR_DELTA: i32 = 399_999;
    const BASE_DAY: i32 = 365 * (1970 + YEAR_DELTA) + (1970 + YEAR_DELTA) / 4
        - (1970 + YEAR_DELTA) / 100
        + (1970 + YEAR_DELTA) / 400;
    let mut day_from_year = 365 * (y + YEAR_DELTA) + (y + YEAR_DELTA) / 4 - (y + YEAR_DELTA) / 100
        + (y + YEAR_DELTA) / 400
        - BASE_DAY;
    const COMMON: [i32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    const LEAP: [i32; 12] = [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335];
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    day_from_year += if leap { LEAP } else { COMMON }[m as usize];
    Some(f64::from(day_from_year - 1) + f64::from(date))
}

fn make_time(hour: i32, minute: i32, second: i32, millisecond: i32) -> f64 {
    f64::from(hour) * 3_600_000.0
        + f64::from(minute) * 60_000.0
        + f64::from(second) * 1000.0
        + f64::from(millisecond)
}

#[cfg(test)]
mod tests {
    use super::js_date_parse;

    #[test]
    fn matches_node_on_documented_quirks() {
        for (input, expected) in [
            ("March 7, 2026", Some(1_772_841_600_000.0)),
            ("2026-02-30", Some(1_772_409_600_000.0)),
            ("Mar 7 2026 10:00 GMT+0200", Some(1_772_870_400_000.0)),
            ("nonsense 2026", Some(1_767_225_600_000.0)),
            ("March 7", Some(983_923_200_000.0)),
            ("7.3.2026", Some(1_783_036_800_000.0)),
            ("2026\0xyz", Some(1_767_225_600_000.0)),
            ("Mar 7 2026 10:00 GMT+1193047:00", Some(1_772_875_696_000.0)),
            ("Mar 7 2026 10:00\u{2028}", None),
            ("x\u{a0}Mar 7 2026", Some(1_772_841_600_000.0)),
            ("", None),
            ("2026-13-45", None),
        ] {
            assert_eq!(js_date_parse(input), expected, "{input:?}");
        }
    }
}
