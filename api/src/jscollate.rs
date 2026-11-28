//! Approximation of `String.prototype.localeCompare` for the default ICU root
//! collation (tertiary strength, non-ignorable punctuation).
//!
//! Only the Excel backup uses it, to order rows by source and label. Strings
//! are turned into UCA-style sort keys with three levels (base letters,
//! accents, case/variant) that are compared one after the other. The tables
//! (symbol order, accent order, script order) were generated from, and are
//! tested against, Node's ICU. Scripts without a table (Thai, Devanagari, ...)
//! and exotic tailorings fall back to code point order inside their script
//! block; that is a documented residual difference from ICU.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

const COMMON_SECONDARY: u16 = 0x20;
const MARKER_RANK: u16 = 0xf0;

const LOWER: u8 = 0x02;
const WIDE: u8 = 0x03;
const COMPAT: u8 = 0x04;
const UPPER: u8 = 0x08;
const WIDE_UPPER: u8 = 0x09;
const NO_BREAK: u8 = 0x1b;

const GROUP_SPACE: u64 = 0;
const GROUP_SYMBOL: u64 = 1;
const GROUP_DIGIT: u64 = 2;
const GROUP_LETTER: u64 = 3;
const SPACE_SLOT: u64 = 8;

const GRAVE: &[u32] = &[0x300];
const ACUTE: &[u32] = &[0x301];
const CIRCUMFLEX: &[u32] = &[0x302];
const TILDE: &[u32] = &[0x303];
const MACRON: &[u32] = &[0x304];
const BREVE: &[u32] = &[0x306];
const DOT_ABOVE: &[u32] = &[0x307];
const DIAERESIS: &[u32] = &[0x308];
const RING: &[u32] = &[0x30a];
const DOUBLE_ACUTE: &[u32] = &[0x30b];
const CARON: &[u32] = &[0x30c];
const CEDILLA: &[u32] = &[0x327];
const OGONEK: &[u32] = &[0x328];
const STROKE: &[u32] = &[0x338];
const DIAERESIS_ACUTE: &[u32] = &[0x308, 0x301];

/// Punctuation and symbols in ICU root order, followed (in `symbol_slots`) by
/// the currency symbols.
const SYMBOL_ORDER: &[u32] = &[
    0x203E, 0x5F, 0x2017, 0x2D, 0x2010, 0x2011, 0x2012, 0x2013, 0x2014, 0x2015, 0x2053, 0x2C,
    0xFF0C, 0x3001, 0x3B, 0x204F, 0x3A, 0x21, 0xFF01, 0x203C, 0x2049, 0xA1, 0x3F, 0x2048, 0x2047,
    0xBF, 0x203D, 0x2E, 0x2024, 0x2025, 0x2026, 0x3002, 0xB7, 0x2055, 0x2056, 0x2058, 0x2059,
    0x205A, 0x205B, 0x205C, 0x205D, 0x205E, 0x27, 0x2018, 0x2019, 0x201A, 0x201B, 0x2039, 0x203A,
    0x22, 0x201C, 0x201D, 0x201E, 0x201F, 0xAB, 0xBB, 0x28, 0x29, 0x5B, 0x5D, 0x7B, 0x7D, 0x2045,
    0x2046, 0x2016, 0xA7, 0xB6, 0x204B, 0x40, 0x2A, 0x204E, 0x2051, 0x2F, 0x5C, 0x26, 0x204A, 0x23,
    0x25, 0x2030, 0x2031, 0x2020, 0x2021, 0x2022, 0x2023, 0x2027, 0x2043, 0x204C, 0x204D, 0x2032,
    0x2033, 0x2034, 0x2057, 0x2035, 0x2036, 0x2037, 0x2038, 0x203B, 0x203F, 0x2054, 0x2040, 0x2050,
    0x2041, 0x2042, 0x60, 0xB4, 0x5E, 0xAF, 0xA8, 0xB8, 0xB0, 0xA9, 0xAE, 0x2190, 0x2192, 0x2191,
    0x2193, 0x2194, 0x2195, 0x2196, 0x2197, 0x2198, 0x2199, 0x2B, 0xB1, 0xF7, 0xD7, 0x3C, 0x3D,
    0x2260, 0x3E, 0xAC, 0x7C, 0xA6, 0x7E, 0x2212, 0x2052, 0x2044, 0x221E, 0x2248, 0x2264, 0x2265,
    0x25CF, 0x2605, 0x2713,
];

/// Currency symbols that sort after every other symbol.
const CURRENCY_ORDER: &[u32] = &[0xA4, 0xA2, 0x24, 0xA3, 0xA5];

#[derive(Default)]
struct Key {
    primary: Vec<u64>,
    secondary: Vec<u16>,
    tertiary: Vec<u8>,
}

impl Key {
    fn element(&mut self, primary: u64, tertiary: u8) {
        self.primary.push(primary);
        self.secondary.push(COMMON_SECONDARY);
        self.tertiary.push(tertiary);
    }

    /// A collation element that only has secondary/tertiary weights (accents,
    /// expansion markers).
    fn accent(&mut self, rank: u16, tertiary: u8) {
        self.secondary.push(COMMON_SECONDARY + rank);
        self.tertiary.push(tertiary);
    }
}

fn weight(group: u64, weight: u64) -> u64 {
    (group << 48) | weight
}

fn symbol_slots() -> &'static HashMap<u32, u64> {
    static SLOTS: OnceLock<HashMap<u32, u64>> = OnceLock::new();
    SLOTS.get_or_init(|| {
        SYMBOL_ORDER
            .iter()
            .copied()
            .chain(CURRENCY_ORDER.iter().copied())
            .chain(0x20A0..=0x20A6)
            .chain(0x20A9..=0x20C0)
            .enumerate()
            .map(|(index, code)| (code, (index as u64 + 1) << 24))
            .collect()
    })
}

/// Primary weight of a punctuation or symbol character. Symbols missing from
/// the table (emoji, arrows, ...) sort after the listed ones and before the
/// currency symbols, by code point.
fn symbol_weight(c: char) -> u64 {
    match symbol_slots().get(&(c as u32)) {
        Some(slot) => *slot,
        None => ((SYMBOL_ORDER.len() as u64) << 24) + c as u64 + 1,
    }
}

fn script_rank(c: char) -> u64 {
    match c as u32 {
        0x41..=0x24F | 0x1E00..=0x1EFF | 0x2C60..=0x2C7F | 0xA720..=0xA7FF | 0xFB00..=0xFB06 => 0,
        0x370..=0x3FF | 0x1F00..=0x1FFF => 1,
        0x400..=0x52F | 0x1C80..=0x1C8F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => 2,
        0x590..=0x5FF => 3,
        0x600..=0x6FF | 0x750..=0x77F | 0x8A0..=0x8FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => 4,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => 6,
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => 7,
        0x2E80..=0x2FDF
        | 0x3005
        | 0x3007
        | 0x3021..=0x3029
        | 0x3038..=0x303B
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x3134F => 8,
        _ => 5,
    }
}

/// Letters that ICU sorts as their own base letter right after another one.
fn inserted_after(c: char) -> Option<char> {
    match c {
        'þ' => Some('z'),
        'ı' => Some('i'),
        'ŋ' => Some('n'),
        'ґ' => Some('г'),
        'є' => Some('е'),
        'і' => Some('и'),
        _ => None,
    }
}

/// Base letter and accents of the common precomposed letters (lowercase only).
fn decompose(c: char) -> Option<(char, &'static [u32])> {
    Some(match c {
        'à' => ('a', GRAVE),
        'á' => ('a', ACUTE),
        'â' => ('a', CIRCUMFLEX),
        'ã' => ('a', TILDE),
        'ä' => ('a', DIAERESIS),
        'å' => ('a', RING),
        'ā' => ('a', MACRON),
        'ă' => ('a', BREVE),
        'ą' => ('a', OGONEK),
        'ç' => ('c', CEDILLA),
        'ć' => ('c', ACUTE),
        'ĉ' => ('c', CIRCUMFLEX),
        'ċ' => ('c', DOT_ABOVE),
        'č' => ('c', CARON),
        'ď' => ('d', CARON),
        'đ' | 'ð' => ('d', STROKE),
        'è' => ('e', GRAVE),
        'é' => ('e', ACUTE),
        'ê' => ('e', CIRCUMFLEX),
        'ë' => ('e', DIAERESIS),
        'ē' => ('e', MACRON),
        'ĕ' => ('e', BREVE),
        'ė' => ('e', DOT_ABOVE),
        'ę' => ('e', OGONEK),
        'ě' => ('e', CARON),
        'ĝ' => ('g', CIRCUMFLEX),
        'ğ' => ('g', BREVE),
        'ġ' => ('g', DOT_ABOVE),
        'ģ' => ('g', CEDILLA),
        'ĥ' => ('h', CIRCUMFLEX),
        'ħ' => ('h', STROKE),
        'ì' => ('i', GRAVE),
        'í' => ('i', ACUTE),
        'î' => ('i', CIRCUMFLEX),
        'ï' => ('i', DIAERESIS),
        'ĩ' => ('i', TILDE),
        'ī' => ('i', MACRON),
        'ĭ' => ('i', BREVE),
        'į' => ('i', OGONEK),
        'ĵ' => ('j', CIRCUMFLEX),
        'ķ' => ('k', CEDILLA),
        'ĺ' => ('l', ACUTE),
        'ļ' => ('l', CEDILLA),
        'ľ' => ('l', CARON),
        'ł' => ('l', STROKE),
        'ñ' => ('n', TILDE),
        'ń' => ('n', ACUTE),
        'ņ' => ('n', CEDILLA),
        'ň' => ('n', CARON),
        'ò' => ('o', GRAVE),
        'ó' => ('o', ACUTE),
        'ô' => ('o', CIRCUMFLEX),
        'õ' => ('o', TILDE),
        'ö' => ('o', DIAERESIS),
        'ø' => ('o', STROKE),
        'ō' => ('o', MACRON),
        'ŏ' => ('o', BREVE),
        'ő' => ('o', DOUBLE_ACUTE),
        'ŕ' => ('r', ACUTE),
        'ŗ' => ('r', CEDILLA),
        'ř' => ('r', CARON),
        'ś' => ('s', ACUTE),
        'ŝ' => ('s', CIRCUMFLEX),
        'ş' => ('s', CEDILLA),
        'š' => ('s', CARON),
        'ţ' => ('t', CEDILLA),
        'ť' => ('t', CARON),
        'ŧ' => ('t', STROKE),
        'ù' => ('u', GRAVE),
        'ú' => ('u', ACUTE),
        'û' => ('u', CIRCUMFLEX),
        'ü' => ('u', DIAERESIS),
        'ũ' => ('u', TILDE),
        'ū' => ('u', MACRON),
        'ŭ' => ('u', BREVE),
        'ů' => ('u', RING),
        'ű' => ('u', DOUBLE_ACUTE),
        'ų' => ('u', OGONEK),
        'ŵ' => ('w', CIRCUMFLEX),
        'ý' => ('y', ACUTE),
        'ÿ' => ('y', DIAERESIS),
        'ŷ' => ('y', CIRCUMFLEX),
        'ź' => ('z', ACUTE),
        'ż' => ('z', DOT_ABOVE),
        'ž' => ('z', CARON),
        'ё' => ('е', DIAERESIS),
        'ѐ' => ('е', GRAVE),
        'ѝ' => ('и', GRAVE),
        'ї' => ('і', DIAERESIS),
        'ў' => ('у', BREVE),
        'ά' => ('α', ACUTE),
        'έ' => ('ε', ACUTE),
        'ή' => ('η', ACUTE),
        'ί' => ('ι', ACUTE),
        'ό' => ('ο', ACUTE),
        'ύ' => ('υ', ACUTE),
        'ώ' => ('ω', ACUTE),
        'ϊ' => ('ι', DIAERESIS),
        'ϋ' => ('υ', DIAERESIS),
        'ΐ' => ('ι', DIAERESIS_ACUTE),
        'ΰ' => ('υ', DIAERESIS_ACUTE),
        _ => return None,
    })
}

fn is_combining_mark(c: char) -> bool {
    matches!(
        c as u32,
        0x300..=0x36F
            | 0x483..=0x489
            | 0x591..=0x5BD
            | 0x5BF
            | 0x5C1
            | 0x5C2
            | 0x5C4
            | 0x5C5
            | 0x5C7
            | 0x610..=0x61A
            | 0x64B..=0x65F
            | 0x670
            | 0x6D6..=0x6DC
            | 0x6DF..=0x6E4
            | 0x6E7
            | 0x6E8
            | 0x6EA..=0x6ED
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

/// Secondary-level order of the combining marks, as ICU sorts them.
fn mark_rank(mark: u32) -> u16 {
    match mark {
        0x301 => 1,
        0x300 => 2,
        0x306 => 3,
        0x302 => 4,
        0x30C => 5,
        0x30A => 6,
        0x308 => 7,
        0x30B => 8,
        0x303 => 9,
        0x307 => 10,
        0x338 => 11,
        0x327 => 12,
        0x328 => 13,
        0x304 => 14,
        0x309 => 15,
        0x30F => 16,
        0x311 => 17,
        0x31B => 18,
        0x323 => 19,
        other => 40 + (other % 0x400) as u16,
    }
}

/// Invisible format characters are completely ignorable.
fn is_ignorable(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0xAD | 0x61C
                | 0x180E
                | 0x200B..=0x200F
                | 0x202A..=0x202E
                | 0x2060..=0x2064
                | 0x2066..=0x206F
                | 0xFE00..=0xFE0F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
        )
}

/// Digit value and tertiary weight of decimal digits in any script, plus the
/// superscript, subscript, circled and full-width variants.
fn decimal_digit(c: char) -> Option<(u64, u8)> {
    const ZEROS: [u32; 19] = [
        0x30, 0x660, 0x6F0, 0x7C0, 0x966, 0x9E6, 0xA66, 0xAE6, 0xB66, 0xBE6, 0xC66, 0xCE6, 0xD66,
        0xE50, 0xED0, 0xF20, 0x1040, 0x17E0, 0x1810,
    ];
    let code = c as u32;
    for zero in ZEROS {
        if (zero..zero + 10).contains(&code) {
            return Some(((code - zero) as u64, LOWER));
        }
    }
    match code {
        0xFF10..=0xFF19 => Some(((code - 0xFF10) as u64, WIDE)),
        0xB9 => Some((1, COMPAT)),
        0xB2 => Some((2, COMPAT)),
        0xB3 => Some((3, COMPAT)),
        0x2070 | 0x24EA => Some((0, COMPAT)),
        0x2074..=0x2079 => Some(((code - 0x2070) as u64, COMPAT)),
        0x2080..=0x2089 => Some(((code - 0x2080) as u64, COMPAT)),
        0x2460..=0x2468 => Some(((code - 0x2460) as u64 + 1, COMPAT)),
        _ => None,
    }
}

fn base_weight(letter: char) -> u64 {
    match inserted_after(letter) {
        Some(after) => after as u64 * 16 + 1,
        None => letter as u64 * 16,
    }
}

fn push_letter(key: &mut Key, c: char) {
    let upper = c.is_uppercase();
    let lower = c.to_lowercase().next().unwrap_or(c);
    let tertiary = if upper { UPPER } else { LOWER };

    // Ligatures and the sharp s expand to two letters with a marker between
    // them, so they sort just after the spelled-out form.
    let expansion = match lower {
        'ß' => Some(('s', 's')),
        'æ' => Some(('a', 'e')),
        'œ' => Some(('o', 'e')),
        'ĳ' => Some(('i', 'j')),
        _ => None,
    };
    if let Some((first, second)) = expansion {
        key.element(weight(GROUP_LETTER, base_weight(first)), tertiary);
        key.accent(MARKER_RANK, COMPAT);
        key.element(weight(GROUP_LETTER, base_weight(second)), tertiary);
        return;
    }

    let code = lower as u32;
    let (base, marks, tertiary) = if (0xFF41..=0xFF5A).contains(&code) {
        let narrow = char::from(b'a' + (code - 0xFF41) as u8);
        (narrow, &[][..], if upper { WIDE_UPPER } else { WIDE })
    } else if lower == 'ς' {
        ('σ', &[][..], COMPAT)
    } else {
        match decompose(lower) {
            Some((base, marks)) => (base, marks, tertiary),
            None => (lower, &[][..], tertiary),
        }
    };
    key.element(
        weight(GROUP_LETTER + script_rank(base), base_weight(base)),
        tertiary,
    );
    for mark in marks {
        key.accent(mark_rank(*mark), LOWER);
    }
}

fn push_char(key: &mut Key, c: char) {
    match c {
        '\t' => key.element(weight(GROUP_SPACE, 0), LOWER),
        '\n' => key.element(weight(GROUP_SPACE, 1), LOWER),
        '\u{b}' => key.element(weight(GROUP_SPACE, 2), LOWER),
        '\u{c}' => key.element(weight(GROUP_SPACE, 3), LOWER),
        '\r' => key.element(weight(GROUP_SPACE, 4), LOWER),
        '\u{85}' => key.element(weight(GROUP_SPACE, 5), LOWER),
        '\u{2028}' => key.element(weight(GROUP_SPACE, 6), LOWER),
        '\u{2029}' => key.element(weight(GROUP_SPACE, 7), LOWER),
        ' ' => key.element(weight(GROUP_SPACE, SPACE_SLOT), LOWER),
        '\u{3000}' => key.element(weight(GROUP_SPACE, SPACE_SLOT), WIDE),
        '\u{a0}' | '\u{2007}' | '\u{202f}' => {
            key.element(weight(GROUP_SPACE, SPACE_SLOT), NO_BREAK)
        }
        '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200a}' | '\u{205f}' => {
            key.element(weight(GROUP_SPACE, SPACE_SLOT), COMPAT)
        }
        c if is_ignorable(c) => {}
        c if is_combining_mark(c) => key.accent(mark_rank(c as u32), LOWER),
        c => {
            if let Some((value, tertiary)) = decimal_digit(c) {
                key.element(weight(GROUP_DIGIT, value), tertiary);
            } else if c.is_alphabetic() {
                push_letter(key, c);
            } else if c.is_numeric() {
                key.element(weight(GROUP_DIGIT, 100 + c as u64), LOWER);
            } else if c.is_whitespace() {
                key.element(weight(GROUP_SPACE, SPACE_SLOT), COMPAT);
            } else {
                key.element(weight(GROUP_SYMBOL, symbol_weight(c)), LOWER);
            }
        }
    }
}

fn sort_key(text: &str) -> Key {
    let mut key = Key::default();
    for c in text.chars() {
        push_char(&mut key, c);
    }
    key
}

/// `a.localeCompare(b)` as an [`Ordering`]; equal-looking strings compare equal
/// so a stable sort keeps their original order, as in JavaScript.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let left = sort_key(a);
    let right = sort_key(b);
    left.primary
        .cmp(&right.primary)
        .then_with(|| left.secondary.cmp(&right.secondary))
        .then_with(|| left.tertiary.cmp(&right.tertiary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut items: Vec<&str>) -> Vec<&str> {
        items.sort_by(|a, b| locale_compare(a, b));
        items
    }

    fn assert_order(pairs: &[(&str, &str, Ordering)]) {
        for (a, b, expected) in pairs {
            assert_eq!(locale_compare(a, b), *expected, "compare({a:?}, {b:?})");
            assert_eq!(
                locale_compare(b, a),
                expected.reverse(),
                "compare({b:?}, {a:?})"
            );
        }
    }

    use std::cmp::Ordering::{Equal, Greater, Less};

    #[test]
    fn the_symbol_table_has_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for code in symbol_slots().keys() {
            assert!(seen.insert(*code));
        }
        assert_eq!(
            seen.len(),
            SYMBOL_ORDER.len() + CURRENCY_ORDER.len() + 7 + 24
        );
    }

    #[test]
    fn case_is_a_tertiary_difference() {
        assert_order(&[
            ("a", "A", Less),
            ("a", "B", Less),
            ("ab", "Ab", Less),
            ("Ab", "ac", Less),
            ("same", "same", Equal),
            ("cal", "Cal", Less),
        ]);
    }

    #[test]
    fn punctuation_sorts_before_digits_before_letters() {
        assert_eq!(
            sorted(vec!["b", "2", "_", "a", "1", "-", " "]),
            vec![" ", "_", "-", "1", "2", "a", "b"]
        );
        assert_order(&[("a b", "ab", Less), ("10", "2", Less), ("", "a", Less)]);
        assert_eq!(
            sorted(vec![
                "$", "~", "|", ">", "=", "<", "+", "^", "`", "%", "#", "&", "\\", "/", "*", "@"
            ]),
            vec!["@", "*", "/", "\\", "&", "#", "%", "`", "^", "+", "<", "=", ">", "|", "~", "$"]
        );
    }

    #[test]
    fn unicode_punctuation_and_currency_follow_icu() {
        let expected = vec![
            "_", "-", "–", "—", ",", ";", ":", "!", "?", ".", "…", "'", "‘", "’", "\"", "“", "”",
            "«", "»", "(", ")", "[", "]", "{", "}", "§", "¶", "@", "*", "/", "\\", "&", "#", "%",
            "‰", "†", "‡", "•", "`", "´", "^", "¨", "°", "©", "®", "+", "±", "÷", "×", "<", "=",
            ">", "¬", "|", "¦", "~", "¤", "¢", "$", "£", "¥", "€",
        ];
        let mut shuffled = expected.clone();
        shuffled.reverse();
        assert_eq!(sorted(shuffled), expected);
        assert_order(&[
            ("😀", "a", Less),
            ("😀", "1", Less),
            ("😀", "$", Less),
            ("😀", "€", Less),
            ("😀", "😁", Less),
        ]);
    }

    #[test]
    fn scripts_are_grouped() {
        assert_eq!(
            sorted(vec!["я", "z", "א", "α", "Z"]),
            vec!["z", "Z", "α", "я", "א"]
        );
        assert_order(&[
            ("Synthetic ledger", "Synthetic recurring", Less),
            ("арнона", "кредит", Less),
            ("songsterr", "карта", Less),
            ("日", "z", Greater),
            ("日", "א", Greater),
            ("日", "я", Greater),
            ("한", "日", Less),
            ("あ", "ア", Less),
            ("あ", "日", Less),
        ]);
    }

    #[test]
    fn accents_are_secondary_differences() {
        assert_order(&[
            ("e", "é", Less),
            ("éa", "eb", Less),
            ("é", "E", Greater),
            ("É", "e", Greater),
            ("A", "á", Less),
            ("a", "Á", Less),
            ("ñ", "n", Greater),
            ("ñ", "o", Less),
            ("ü", "u", Greater),
            ("ü", "v", Less),
            ("ø", "o", Greater),
            ("ø", "p", Less),
            ("ø", "oe", Less),
            ("ł", "l", Greater),
            ("ła", "lb", Less),
            ("đ", "d", Greater),
            ("ð", "d", Greater),
            ("ðz", "e", Less),
            ("ħ", "h", Greater),
            ("š", "s", Greater),
            ("šz", "sa", Greater),
            ("ă", "ā", Less),
            ("ά", "α", Greater),
            ("ά", "β", Less),
            ("שׁ", "ש", Greater),
            ("e\u{301}", "é", Equal),
        ]);
    }

    #[test]
    fn expansions_and_inserted_letters_sort_like_icu() {
        assert_order(&[
            ("straße", "strasse", Greater),
            ("ß", "ss", Greater),
            ("ß", "ST", Less),
            ("ẞ", "SS", Greater),
            ("ẞ", "ß", Greater),
            ("æ", "ae", Greater),
            ("Æ", "AE", Greater),
            ("æ", "AE", Greater),
            ("œ", "oe", Greater),
            ("ĳ", "ij", Greater),
            ("þ", "z", Greater),
            ("þa", "za", Greater),
            ("ı", "i", Greater),
            ("ıa", "ib", Greater),
            ("ŋ", "n", Greater),
            ("ŋa", "nb", Greater),
        ]);
    }

    #[test]
    fn cyrillic_follows_the_russian_alphabet() {
        assert_order(&[
            ("её", "ев", Greater),
            ("ёа", "еб", Less),
            ("ёж", "еж", Greater),
            ("ё", "е", Greater),
            ("й", "и", Greater),
            ("йа", "иб", Greater),
            ("й", "к", Less),
            ("ъ", "ы", Less),
            ("ь", "э", Less),
            ("э", "ю", Less),
            ("ґ", "г", Greater),
            ("ґ", "д", Less),
            ("є", "е", Greater),
            ("є", "ж", Less),
            ("і", "и", Greater),
            ("і", "й", Less),
            ("ї", "и", Greater),
            ("ї", "й", Less),
            ("ў", "у", Greater),
            ("ў", "ф", Less),
            ("ς", "σ", Greater),
            ("ς", "τ", Less),
            ("ω", "α", Greater),
            ("ב", "א", Greater),
        ]);
    }

    #[test]
    fn digits_in_every_script_share_a_primary_weight() {
        assert_order(&[
            ("٣", "3", Equal),
            ("۳", "3", Equal),
            ("३", "3", Equal),
            ("٣", "4", Less),
            ("٤", "3", Greater),
            ("３", "3", Greater),
            ("３", "4", Less),
            ("①", "1", Greater),
            ("①", "2", Less),
            ("²", "2", Greater),
            ("²", "3", Less),
            ("³", "3", Greater),
            ("a", "ａ", Less),
            ("ａ", "b", Less),
            ("Ａ", "a", Greater),
            ("Ａ", "b", Less),
        ]);
    }

    #[test]
    fn realistic_labels_sort_like_icu() {
        let expected = vec![
            "  lead",
            "#1",
            "$5",
            "£5",
            "€5",
            "0",
            "00",
            "01",
            "1",
            "²",
            "٣",
            "A1",
            "a10",
            "a2",
            "aeon",
            "æon",
            "Æon",
            "bank",
            "Bank",
            "cal debt",
            "Cal Debt",
            "cal_debt",
            "cal-debt",
            "cal.debt",
            "cay",
            "çay",
            "cb",
            "cc:card-1",
            "cc:card-10",
            "cc:card-2",
            "electricite",
            "electricité",
            "Électricité",
            "excel:l:cardbill:abc",
            "mortgage",
            "Mortgage",
            "Mortgage (BTL)",
            "naive",
            "naïve",
            "nandu",
            "Ñandú",
            "Netflix",
            "netflix 12.99",
            "ñu",
            "nz",
            "o",
            "ö",
            "ø",
            "oz",
            "rent",
            "rent (old)",
            "rent 2026",
            "rent_2",
            "rent-2",
            "rent/2",
            "rent#",
            "rent+",
            "savings:pot-1",
            "savings:pot-a",
            "strasse",
            "STRASSE",
            "straße",
            "tab\tsep",
            "trail  ",
            "u",
            "ü",
            "uz",
            "x",
            "X",
            "zebra",
            "Zebra",
            "еж",
            "ёж",
            "ёж2",
            "елка",
            "ёлка",
            "зп",
            "ЗП",
            "иод",
            "ипотека",
            "Ипотека",
            "йод",
            "карта остаток",
            "карта потрачено",
            "кот",
        ];
        let mut shuffled = expected.clone();
        shuffled.reverse();
        shuffled.rotate_left(17);
        assert_eq!(sorted(shuffled), expected);
    }

    #[test]
    fn controls_and_format_characters_are_ignorable() {
        assert_order(&[
            ("a\u{0}b", "ab", Equal),
            ("a\u{ad}b", "ab", Equal),
            ("a\u{200b}b", "ab", Equal),
        ]);
    }
}
