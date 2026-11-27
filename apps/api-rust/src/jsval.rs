//! JSON value with JavaScript number semantics (infinities allowed, order preserved).

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum JsVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<JsVal>),
    /// Own properties in insertion order; duplicate keys already collapsed (last value wins).
    Obj(Vec<(String, JsVal)>),
}

impl JsVal {
    pub fn empty_object() -> JsVal {
        JsVal::Obj(Vec::new())
    }

    /// zod `getParsedType` names for JSON values.
    pub fn type_name(&self) -> &'static str {
        match self {
            JsVal::Null => "null",
            JsVal::Bool(_) => "boolean",
            JsVal::Num(n) if n.is_nan() => "nan",
            JsVal::Num(_) => "number",
            JsVal::Str(_) => "string",
            JsVal::Arr(_) => "array",
            JsVal::Obj(_) => "object",
        }
    }

    pub fn is_object(&self) -> bool {
        matches!(self, JsVal::Obj(_))
    }

    pub fn get(&self, key: &str) -> Option<&JsVal> {
        match self {
            JsVal::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn has_own(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Own keys in `Object.keys` order: canonical array indices ascending, then insertion order.
    pub fn js_own_keys(&self) -> Vec<&str> {
        let JsVal::Obj(entries) = self else {
            return Vec::new();
        };
        let mut indices: Vec<(u32, &str)> = Vec::new();
        let mut others: Vec<&str> = Vec::new();
        for (key, _) in entries {
            match array_index(key) {
                Some(index) => indices.push((index, key)),
                None => others.push(key),
            }
        }
        indices.sort_by_key(|(index, _)| *index);
        indices
            .into_iter()
            .map(|(_, key)| key)
            .chain(others)
            .collect()
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsVal::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsVal::Num(n) => Some(*n),
            _ => None,
        }
    }

    /// Converts to `serde_json::Value` as `JSON.stringify` would (non-finite numbers become null).
    /// Nesting beyond a fixed depth is cut to null so hostile input cannot exhaust the stack.
    pub fn to_value(&self) -> Value {
        self.to_value_depth(0)
    }

    fn to_value_depth(&self, depth: usize) -> Value {
        if depth > 256 {
            return Value::Null;
        }
        match self {
            JsVal::Null => Value::Null,
            JsVal::Bool(b) => Value::Bool(*b),
            JsVal::Num(n) => serde_json::Number::from_f64(*n)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            JsVal::Str(s) => Value::String(s.clone()),
            JsVal::Arr(items) => {
                Value::Array(items.iter().map(|v| v.to_value_depth(depth + 1)).collect())
            }
            JsVal::Obj(entries) => {
                let mut map = serde_json::Map::new();
                for (k, v) in entries {
                    map.insert(k.clone(), v.to_value_depth(depth + 1));
                }
                Value::Object(map)
            }
        }
    }
}

/// Canonical array index (`"0"`, `"17"`, up to 2^32 - 2), the keys JS orders before string keys.
fn array_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    let value: u64 = key.parse().ok()?;
    if value < u64::from(u32::MAX) {
        Some(value as u32)
    } else {
        None
    }
}

// Dropping deeply nested values must not recurse (request bodies may nest 100k levels deep).
impl Drop for JsVal {
    fn drop(&mut self) {
        let mut stack: Vec<JsVal> = Vec::new();
        match self {
            JsVal::Arr(items) => stack.append(items),
            JsVal::Obj(entries) => stack.extend(entries.drain(..).map(|(_, v)| v)),
            _ => return,
        }
        while let Some(mut value) = stack.pop() {
            match &mut value {
                JsVal::Arr(items) => stack.append(items),
                JsVal::Obj(entries) => stack.extend(entries.drain(..).map(|(_, v)| v)),
                _ => {}
            }
        }
    }
}
