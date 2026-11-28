//! Express 4's default (`extended`) query parser: `qs.parse(str, { allowPrototypes: true })`.
//!
//! Ported from qs 6.15.2 (`lib/parse.js`, `lib/utils.js`) with every other option at its
//! default (depth 5, array limit 20, parameter limit 1000, strict merge, no dot or comma
//! parsing). The intermediate values keep JavaScript's array holes and the "overflow" mark qs
//! puts on the objects that replace oversized arrays, so the merge rules behave the same way.

use crate::http::express::decode_uri_component;
use crate::jsfmt::number_to_string;
use crate::jsval::{array_index, JsVal};
use crate::zod::is_js_whitespace;

const ARRAY_LIMIT: usize = 20;
const DEPTH: usize = 5;
const PARAMETER_LIMIT: usize = 1000;

/// A value while qs is still assembling it. Arrays keep their holes until the final
/// compaction; an object carries the highest numeric index once it replaced an oversized array.
#[derive(Debug)]
enum Q {
    Str(String),
    Arr(Vec<Option<Q>>),
    Obj(QObj),
}

#[derive(Debug, Default)]
struct QObj {
    /// Own properties in insertion order, keys unique.
    entries: Vec<(String, Q)>,
    overflow: Option<f64>,
}

impl QObj {
    fn single(key: String, value: Q) -> QObj {
        QObj {
            entries: vec![(key, value)],
            overflow: None,
        }
    }

    fn position(&self, key: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|(existing, _)| existing == key)
    }

    /// `obj[key] = value`: an existing key keeps its position.
    fn set(&mut self, key: String, value: Q) {
        match self.position(&key) {
            Some(index) => self.entries[index].1 = value,
            None => self.entries.push((key, value)),
        }
    }
}

impl Q {
    /// JavaScript truthiness: only the empty string is falsy among the shapes qs produces.
    fn is_truthy(&self) -> bool {
        !matches!(self, Q::Str(text) if text.is_empty())
    }

    fn is_overflow(&self) -> bool {
        matches!(self, Q::Obj(obj) if obj.overflow.is_some())
    }
}

/// `req.query` of an Express 4 app with the default query parser. Always an object.
pub fn parse(query: &str) -> JsVal {
    if query.is_empty() {
        return JsVal::empty_object();
    }
    let temp = parse_values(query);
    let mut root = Q::Obj(QObj::default());
    for (key, value) in js_ordered(temp.entries) {
        if let Some(parsed) = parse_keys(&key, value) {
            root = merge(root, parsed);
        }
    }
    to_js(root)
}

/// `Object.keys` order: canonical array indices ascending, then the other keys as inserted.
fn js_ordered(entries: Vec<(String, Q)>) -> Vec<(String, Q)> {
    let mut indexed: Vec<(u32, (String, Q))> = Vec::new();
    let mut others: Vec<(String, Q)> = Vec::new();
    for entry in entries {
        match array_index(&entry.0) {
            Some(index) => indexed.push((index, entry)),
            None => others.push(entry),
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    indexed
        .into_iter()
        .map(|(_, entry)| entry)
        .chain(others)
        .collect()
}

/// `%5B` / `%5D` (any case) are brackets before the string is split.
fn unbracket(query: &str) -> String {
    let bytes = query.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && bytes.get(i + 1) == Some(&b'5') {
            match bytes.get(i + 2) {
                Some(b'B' | b'b') => {
                    out.push(b'[');
                    i += 3;
                    continue;
                }
                Some(b'D' | b'd') => {
                    out.push(b']');
                    i += 3;
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

/// qs `decode` for utf-8: `+` is a space, then `decodeURIComponent`, keeping the text as it
/// was when the escapes are malformed.
fn decode(text: &str) -> String {
    let spaced = text.replace('+', " ");
    decode_uri_component(&spaced).unwrap_or(spaced)
}

/// `parseValues`: the flat `key -> value` pairs, with repeated keys combined.
fn parse_values(query: &str) -> QObj {
    let mut temp = QObj::default();
    for part in unbracket(query).split('&').take(PARAMETER_LIMIT) {
        let position = match part.find("]=") {
            Some(index) => Some(index + 1),
            None => part.find('='),
        };
        let (key, value) = match position {
            None => (decode(part), String::new()),
            Some(position) => (decode(&part[..position]), decode(&part[position + 1..])),
        };
        let value = Q::Str(value);
        match temp.position(&key) {
            Some(index) => {
                let existing = std::mem::replace(&mut temp.entries[index].1, Q::Str(String::new()));
                temp.entries[index].1 = combine(existing, value);
            }
            None => temp.entries.push((key, value)),
        }
    }
    temp
}

fn parse_keys(key: &str, value: Q) -> Option<Q> {
    if key.is_empty() {
        return None;
    }
    Some(parse_object(&split_key_into_segments(key), value))
}

/// `a[b][c[]]` becomes `a`, `[b]`, `[c[]]`; past the depth limit the rest is one literal segment.
fn split_key_into_segments(key: &str) -> Vec<String> {
    let bytes = key.as_bytes();
    let mut segments: Vec<String> = Vec::new();
    let first = key.find('[');
    let parent = first.map_or(key, |index| &key[..index]);
    if !parent.is_empty() {
        segments.push(parent.to_string());
    }
    let mut open = first;
    let mut collected = 0;
    while let Some(start) = open {
        if collected >= DEPTH {
            break;
        }
        let mut level = 1;
        let mut close: Option<usize> = None;
        let mut i = start + 1;
        while i < bytes.len() && close.is_none() {
            match bytes[i] {
                b'[' => level += 1,
                b']' => {
                    level -= 1;
                    if level == 0 {
                        close = Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let Some(close) = close else {
            segments.push(format!("[{}]", &key[start..]));
            return segments;
        };
        segments.push(key[start..=close].to_string());
        collected += 1;
        open = key[close + 1..].find('[').map(|offset| close + 1 + offset);
    }
    if let Some(start) = open {
        segments.push(format!("[{}]", &key[start..]));
    }
    segments
}

/// `parseObject`: wraps `leaf` in the chain of segments, innermost first.
fn parse_object(chain: &[String], leaf: Q) -> Q {
    let mut leaf = leaf;
    for root in chain.iter().rev() {
        leaf = if root == "[]" {
            if leaf.is_overflow() {
                leaf
            } else {
                combine(Q::Arr(Vec::new()), leaf)
            }
        } else {
            let clean = if root.len() >= 2 && root.starts_with('[') && root.ends_with(']') {
                &root[1..root.len() - 1]
            } else {
                root.as_str()
            };
            let index = parse_int(clean);
            let valid_index = !index.is_nan()
                && root != clean
                && number_to_string(index) == clean
                && index >= 0.0;
            if valid_index && index < ARRAY_LIMIT as f64 {
                let mut items: Vec<Option<Q>> = Vec::with_capacity(index as usize + 1);
                items.resize_with(index as usize, || None);
                items.push(Some(leaf));
                Q::Arr(items)
            } else if valid_index {
                let mut obj = QObj::single(clean.to_string(), leaf);
                obj.overflow = Some(index);
                Q::Obj(obj)
            } else if clean != "__proto__" {
                Q::Obj(QObj::single(clean.to_string(), leaf))
            } else {
                Q::Obj(QObj::default())
            }
        };
    }
    leaf
}

/// `parseInt(text, 10)`.
fn parse_int(text: &str) -> f64 {
    let trimmed = text.trim_start_matches(is_js_whitespace);
    let (negative, rest) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return f64::NAN;
    }
    let value: f64 = rest[..digits].parse().unwrap_or(f64::NAN);
    if negative {
        -value
    } else {
        value
    }
}

/// `arrayToObject`: holes are skipped.
fn array_to_object(items: Vec<Option<Q>>) -> QObj {
    let mut obj = QObj::default();
    for (index, item) in items.into_iter().enumerate() {
        if let Some(item) = item {
            obj.entries.push((index.to_string(), item));
        }
    }
    obj
}

/// `markOverflow(arrayToObject(items), max_index)`.
fn overflow_from(items: Vec<Option<Q>>, max_index: usize) -> QObj {
    let mut obj = array_to_object(items);
    obj.overflow = Some(max_index as f64);
    obj
}

/// `[].concat(...)` element semantics: arrays spread one level (holes kept), the rest is one element.
fn concat_into(target: &mut Vec<Option<Q>>, value: Q) {
    match value {
        Q::Arr(items) => target.extend(items),
        other => target.push(Some(other)),
    }
}

/// `utils.combine`.
fn combine(a: Q, b: Q) -> Q {
    if let Q::Obj(mut obj) = a {
        if let Some(max) = obj.overflow {
            let new_index = max + 1.0;
            obj.set(number_to_string(new_index), b);
            obj.overflow = Some(new_index);
            return Q::Obj(obj);
        }
        return combine_elements(Q::Obj(obj), b);
    }
    combine_elements(a, b)
}

fn combine_elements(a: Q, b: Q) -> Q {
    let mut result: Vec<Option<Q>> = Vec::new();
    concat_into(&mut result, a);
    concat_into(&mut result, b);
    if result.len() > ARRAY_LIMIT {
        let last = result.len() - 1;
        Q::Obj(overflow_from(result, last))
    } else {
        Q::Arr(result)
    }
}

/// `utils.merge` with `strictMerge` on and the default array limit.
fn merge(target: Q, source: Q) -> Q {
    if !source.is_truthy() {
        return target;
    }
    match source {
        Q::Str(text) => merge_text(target, text),
        source => merge_structure(target, source),
    }
}

fn merge_text(target: Q, text: String) -> Q {
    match target {
        Q::Arr(mut items) => {
            let next_index = items.len();
            items.push(Some(Q::Str(text)));
            if next_index > ARRAY_LIMIT {
                Q::Obj(overflow_from(items, next_index))
            } else {
                Q::Arr(items)
            }
        }
        Q::Obj(mut obj) => match obj.overflow {
            Some(max) => {
                let new_index = max + 1.0;
                obj.set(number_to_string(new_index), Q::Str(text));
                obj.overflow = Some(new_index);
                Q::Obj(obj)
            }
            None => Q::Arr(vec![Some(Q::Obj(obj)), Some(Q::Str(text))]),
        },
        Q::Str(existing) => Q::Arr(vec![Some(Q::Str(existing)), Some(Q::Str(text))]),
    }
}

/// `merge` when the source is an array or an object.
fn merge_structure(target: Q, source: Q) -> Q {
    match target {
        target @ Q::Str(_) => {
            if let Q::Obj(overflow) = source {
                if overflow.overflow.is_some() {
                    return shift_overflow(target, overflow);
                }
                return combine_target_with(target, Q::Obj(overflow));
            }
            combine_target_with(target, source)
        }
        Q::Arr(mut items) => match source {
            Q::Arr(source_items) => {
                for (index, item) in source_items.into_iter().enumerate() {
                    let Some(item) = item else { continue };
                    let present = items.get(index).is_some_and(Option::is_some);
                    if !present {
                        if index >= items.len() {
                            items.resize_with(index + 1, || None);
                        }
                        items[index] = Some(item);
                    } else if matches!(items[index], Some(Q::Arr(_) | Q::Obj(_)))
                        && matches!(item, Q::Arr(_) | Q::Obj(_))
                    {
                        let existing = items[index].take().unwrap_or(Q::Str(String::new()));
                        items[index] = Some(merge(existing, item));
                    } else {
                        items.push(Some(item));
                    }
                }
                Q::Arr(items)
            }
            source => reduce(array_to_object(items), source),
        },
        Q::Obj(obj) => reduce(obj, source),
    }
}

/// `[target].concat(source)`, overflowing into an object past the array limit.
fn combine_target_with(target: Q, source: Q) -> Q {
    let mut combined: Vec<Option<Q>> = vec![Some(target)];
    concat_into(&mut combined, source);
    if combined.len() > ARRAY_LIMIT {
        let last = combined.len() - 1;
        Q::Obj(overflow_from(combined, last))
    } else {
        Q::Arr(combined)
    }
}

/// A primitive target meeting an overflow object: the target takes index 0 and the existing
/// entries shift up by one.
fn shift_overflow(target: Q, source: QObj) -> Q {
    let max = source.overflow.unwrap_or(0.0);
    let mut result = QObj::single("0".to_string(), target);
    for (key, value) in js_ordered(source.entries) {
        result.set(number_to_string(parse_int(&key) + 1.0), value);
    }
    result.overflow = Some(max + 1.0);
    Q::Obj(result)
}

/// The `Object.keys(source).reduce(...)` tail of `merge`, folding `source` into `acc`.
fn reduce(mut acc: QObj, source: Q) -> Q {
    let (source_overflow, pairs): (Option<f64>, Vec<(String, Q)>) = match source {
        Q::Arr(items) => (
            None,
            items
                .into_iter()
                .enumerate()
                .filter_map(|(index, item)| item.map(|item| (index.to_string(), item)))
                .collect(),
        ),
        Q::Obj(obj) => (obj.overflow, js_ordered(obj.entries)),
        Q::Str(_) => (None, Vec::new()),
    };
    for (key, value) in pairs {
        match acc.position(&key) {
            Some(index) => {
                let existing = std::mem::replace(&mut acc.entries[index].1, Q::Str(String::new()));
                acc.entries[index].1 = merge(existing, value);
            }
            None => acc.entries.push((key.clone(), value)),
        }
        if let (Some(max), None) = (source_overflow, acc.overflow) {
            acc.overflow = Some(max);
        }
        if let Some(max) = acc.overflow {
            let number = parse_int(&key);
            if number_to_string(number) == key && number >= 0.0 && number > max {
                acc.overflow = Some(number);
            }
        }
    }
    Q::Obj(acc)
}

/// `utils.compact` plus the conversion: arrays lose their holes, objects use `Object.keys` order.
fn to_js(value: Q) -> JsVal {
    match value {
        Q::Str(text) => JsVal::Str(text),
        Q::Arr(items) => JsVal::Arr(items.into_iter().flatten().map(to_js).collect()),
        Q::Obj(obj) => JsVal::Obj(
            js_ordered(obj.entries)
                .into_iter()
                .map(|(key, value)| (key, to_js(value)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// `JSON.stringify(qs.parse(query, { allowPrototypes: true }))`.
    fn q(query: &str) -> String {
        serde_json::to_string(&parse(query).to_value()).unwrap()
    }

    #[test]
    fn plain_pairs_and_degenerate_separators() {
        assert_eq!(q(""), "{}");
        assert_eq!(q("a=1"), r#"{"a":"1"}"#);
        assert_eq!(q("a"), r#"{"a":""}"#);
        assert_eq!(q("a&b"), r#"{"a":"","b":""}"#);
        assert_eq!(q("=x"), "{}");
        assert_eq!(q("&&"), "{}");
        assert_eq!(q("a=1&&b=2"), r#"{"a":"1","b":"2"}"#);
        assert_eq!(q("a==b"), r#"{"a":"=b"}"#);
        assert_eq!(q("a=b=c"), r#"{"a":"b=c"}"#);
        assert_eq!(q("a[b]=c=d"), r#"{"a":{"b":"c=d"}}"#);
        assert_eq!(q("a=b]=c"), r#"{"a=b]":"c"}"#);
    }

    #[test]
    fn repeated_keys_become_arrays() {
        assert_eq!(q("a=1&a=2"), r#"{"a":["1","2"]}"#);
        assert_eq!(q("a=&a="), r#"{"a":["",""]}"#);
        assert_eq!(q("a[]=1&a[]=2"), r#"{"a":["1","2"]}"#);
        assert_eq!(q("a[b]=1&a[b]=2"), r#"{"a":{"b":["1","2"]}}"#);
        assert_eq!(q("a[0]=1&a[0]=2"), r#"{"a":[["1","2"]]}"#);
        assert_eq!(
            q("asOf=2026-01-01&asOf=2026-01-02"),
            r#"{"asOf":["2026-01-01","2026-01-02"]}"#
        );
    }

    #[test]
    fn bracket_notation_nests_to_depth_five() {
        assert_eq!(q("a[b][c]=1"), r#"{"a":{"b":{"c":"1"}}}"#);
        assert_eq!(
            q("a[b][c][d][e][f]=1"),
            r#"{"a":{"b":{"c":{"d":{"e":{"f":"1"}}}}}}"#
        );
        assert_eq!(
            q("a[b][c][d][e][f][g][h]=1"),
            r#"{"a":{"b":{"c":{"d":{"e":{"f":{"[g][h]":"1"}}}}}}}"#
        );
        assert_eq!(q("a[][b]=1"), r#"{"a":[{"b":"1"}]}"#);
        assert_eq!(q("a[][]=1"), r#"{"a":["1"]}"#);
        assert_eq!(q("a[0][0]=1"), r#"{"a":[["1"]]}"#);
    }

    #[test]
    fn unbalanced_brackets_stay_literal() {
        assert_eq!(q("[="), r#"{"[":""}"#);
        assert_eq!(q("a["), r#"{"a":{"[":""}}"#);
        assert_eq!(q("a[b"), r#"{"a":{"[b":""}}"#);
        assert_eq!(q("a[b]c"), r#"{"a":{"b":""}}"#);
        assert_eq!(q("a]b"), r#"{"a]b":""}"#);
        assert_eq!(q("a[[b]]"), r#"{"a":{"[b]":""}}"#);
        assert_eq!(q("[a]=5"), r#"{"a":"5"}"#);
        assert_eq!(q("[]=5&[]=6"), r#"{"0":"5","1":"6"}"#);
    }

    #[test]
    fn array_indices_compact_and_large_ones_become_objects() {
        assert_eq!(q("a[1]=1&a[0]=2"), r#"{"a":["2","1"]}"#);
        assert_eq!(q("a[5]=x"), r#"{"a":["x"]}"#);
        assert_eq!(q("a[19]=x"), r#"{"a":["x"]}"#);
        assert_eq!(q("a[20]=x"), r#"{"a":{"20":"x"}}"#);
        assert_eq!(q("a[0]=x&a[20]=y"), r#"{"a":{"0":"x","20":"y"}}"#);
        assert_eq!(q("a[20]=x&a[0]=y"), r#"{"a":{"0":"y","20":"x"}}"#);
        assert_eq!(q("a[20]=x&a[20]=y"), r#"{"a":{"20":["x","y"]}}"#);
        assert_eq!(q("a[]=1&a[20]=x"), r#"{"a":{"0":"1","20":"x"}}"#);
    }

    #[test]
    fn non_canonical_indices_are_plain_keys() {
        assert_eq!(q("[05]=x"), r#"{"05":"x"}"#);
        assert_eq!(q("a[-0]=x"), r#"{"a":{"-0":"x"}}"#);
        assert_eq!(q("a[+5]=x"), r#"{"a":{" 5":"x"}}"#);
        assert_eq!(q("a[1e3]=x"), r#"{"a":{"1e3":"x"}}"#);
        assert_eq!(q("a[5.0]=x"), r#"{"a":{"5.0":"x"}}"#);
        assert_eq!(q("a[4294967295]=x"), r#"{"a":{"4294967295":"x"}}"#);
        assert_eq!(
            q("a[12345678901234567890]=x"),
            r#"{"a":{"12345678901234567890":"x"}}"#
        );
    }

    #[test]
    fn integer_keys_come_first_like_object_keys() {
        assert_eq!(q("1=x&0=y&b=z"), r#"{"0":"y","1":"x","b":"z"}"#);
        assert_eq!(q("b=z&1=x&0=y"), r#"{"0":"y","1":"x","b":"z"}"#);
        assert_eq!(q("5=x&a=y"), r#"{"5":"x","a":"y"}"#);
        assert_eq!(q("05=x"), r#"{"05":"x"}"#);
        assert_eq!(q("4294967295=x"), r#"{"4294967295":"x"}"#);
    }

    #[test]
    fn mixed_scalar_and_structured_values_merge_like_qs() {
        assert_eq!(q("a=1&a[b]=2"), r#"{"a":["1",{"b":"2"}]}"#);
        assert_eq!(q("a[b]=1&a=2"), r#"{"a":[{"b":"1"},"2"]}"#);
        assert_eq!(q("a=&a[b]=1"), r#"{"a":["",{"b":"1"}]}"#);
        assert_eq!(q("a[b]=1&a="), r#"{"a":{"b":"1"}}"#);
        assert_eq!(q("a=&a[b]=1&a="), r#"{"a":{"0":"","1":"","b":"1"}}"#);
        assert_eq!(q("a=1&a=2&a[b]=3"), r#"{"a":{"0":"1","1":"2","b":"3"}}"#);
        assert_eq!(q("a[b]=1&a[b][c]=2"), r#"{"a":{"b":["1",{"c":"2"}]}}"#);
        assert_eq!(q("a[0]=1&a[0][b]=2"), r#"{"a":["1",{"b":"2"}]}"#);
    }

    #[test]
    fn prototype_keys_are_dropped_but_other_builtin_names_survive() {
        assert_eq!(q("__proto__=x"), "{}");
        assert_eq!(q("__proto__[a]=x"), "{}");
        assert_eq!(q("a[__proto__]=x"), r#"{"a":{}}"#);
        assert_eq!(q("a[__proto__][b]=x"), r#"{"a":{}}"#);
        assert_eq!(q("a[__proto__]=x&a[b]=y"), r#"{"a":{"b":"y"}}"#);
        assert_eq!(q("constructor=x"), r#"{"constructor":"x"}"#);
        assert_eq!(
            q("constructor[prototype]=x"),
            r#"{"constructor":{"prototype":"x"}}"#
        );
        assert_eq!(q("a[toString]=x"), r#"{"a":{"toString":"x"}}"#);
        assert_eq!(
            q("a[valueOf]=x&a[toString]=y"),
            r#"{"a":{"valueOf":"x","toString":"y"}}"#
        );
    }

    #[test]
    fn percent_escapes_plus_and_encoded_brackets() {
        assert_eq!(q("a%5Bb%5D=c"), r#"{"a":{"b":"c"}}"#);
        assert_eq!(q("a%5bb%5d=c"), r#"{"a":{"b":"c"}}"#);
        assert_eq!(q("a%5B%5D=c"), r#"{"a":["c"]}"#);
        assert_eq!(q("a%255Bb%255D=c"), r#"{"a%5Bb%5D":"c"}"#);
        assert_eq!(q("a=%41"), r#"{"a":"A"}"#);
        assert_eq!(q("a=%"), r#"{"a":"%"}"#);
        assert_eq!(q("a=%zz"), r#"{"a":"%zz"}"#);
        assert_eq!(q("a=%C3%28"), r#"{"a":"%C3%28"}"#);
        assert_eq!(q("a=%ED%A0%80"), r#"{"a":"%ED%A0%80"}"#);
        assert_eq!(q("a=%E2%9C%93"), r#"{"a":"✓"}"#);
        assert_eq!(q("a=%F0%9F%98%80"), r#"{"a":"😀"}"#);
        assert_eq!(q("a+b=c+d"), r#"{"a b":"c d"}"#);
        assert_eq!(q("a=%2B"), r#"{"a":"+"}"#);
        assert_eq!(q("a%26b=c"), r#"{"a&b":"c"}"#);
        assert_eq!(
            q("stockSymbol=MSFT&fxSymbol=USDILS%3DX"),
            r#"{"stockSymbol":"MSFT","fxSymbol":"USDILS=X"}"#
        );
    }

    #[test]
    fn number_like_values_stay_strings_and_shapes_survive_for_validation() {
        assert_eq!(q("usdNisRate=0x10"), r#"{"usdNisRate":"0x10"}"#);
        assert_eq!(q("usdNisRate[]=5"), r#"{"usdNisRate":["5"]}"#);
        assert_eq!(q("usdNisRate[a]=5"), r#"{"usdNisRate":{"a":"5"}}"#);
        assert_eq!(
            q("usdNisRate[toString]=5"),
            r#"{"usdNisRate":{"toString":"5"}}"#
        );
        assert_eq!(q("asOf[a]=2026-01-01"), r#"{"asOf":{"a":"2026-01-01"}}"#);
    }

    #[test]
    fn the_twenty_first_value_turns_an_array_into_an_object() {
        let dup = |count: usize| {
            (0..count)
                .map(|i| format!("a=v{i}"))
                .collect::<Vec<_>>()
                .join("&")
        };
        let twenty: Value = serde_json::from_str(&q(&dup(20))).unwrap();
        assert_eq!(twenty["a"].as_array().map(Vec::len), Some(20));
        let twenty_one: Value = serde_json::from_str(&q(&dup(21))).unwrap();
        let object = twenty_one["a"].as_object().expect("overflow object");
        assert_eq!(object.len(), 21);
        assert_eq!(object["0"], "v0");
        assert_eq!(object["20"], "v20");
        let keys: Vec<&String> = object.keys().collect();
        assert_eq!(keys[0], "0");
        assert_eq!(keys[20], "20");
    }

    #[test]
    fn only_the_first_thousand_parameters_are_read() {
        let many = (0..1005)
            .map(|i| format!("k{i}={i}"))
            .collect::<Vec<_>>()
            .join("&");
        let parsed: Value = serde_json::from_str(&q(&many)).unwrap();
        let object = parsed.as_object().unwrap();
        assert_eq!(object.len(), 1000);
        assert!(object.contains_key("k999"));
        assert!(!object.contains_key("k1000"));

        let dups = vec!["a=x"; 1005].join("&");
        let parsed: Value = serde_json::from_str(&q(&dups)).unwrap();
        assert_eq!(
            parsed["a"].as_object().map(|object| object.len()),
            Some(1000)
        );
    }

    /// Every case was recorded from the real qs 6.15.2 that Express 4.22.2 loads, driven
    /// exactly like Express (`qs.parse(str, { allowPrototypes: true })`).
    #[test]
    fn matches_the_recorded_qs_6_15_2_output() {
        let golden: Value =
            serde_json::from_str(include_str!("../../tests/golden/qs-cases.json")).unwrap();
        assert_eq!(golden["qs"], "6.15.2");
        let cases = golden["cases"].as_array().expect("cases");
        assert!(cases.len() >= 1000, "golden file looks truncated");
        let mut failures: Vec<String> = Vec::new();
        for case in cases {
            let query = case["q"].as_str().expect("query");
            let expected = serde_json::to_string(&case["out"]).unwrap();
            let actual = q(query);
            if actual != expected {
                failures.push(format!("{query}\n   qs:   {expected}\n   rust: {actual}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} cases differ:\n{}",
            failures.len(),
            cases.len(),
            failures
                .iter()
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}
