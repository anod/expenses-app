//! JavaScript-compatible number text and JSON serialization.
//!
//! `JSON.stringify` prints numbers with ECMAScript `Number::toString`, which differs from
//! Rust's shortest round-trip formatting (`1e21` vs `1e+21`, `0.000001` vs `1e-6`, `-0`).

use serde::Serialize;
use serde_json::ser::Formatter;
use std::io;

/// ECMAScript `Number::toString(10)` for finite and non-finite values.
pub fn number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let neg = x < 0.0;
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp + 1;
    let mut out = String::with_capacity(24);
    if neg {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let e = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&e.abs().to_string());
    }
    out
}

/// serde_json formatter that prints floats the way `JSON.stringify` does.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsFormatter;

impl Formatter for JsFormatter {
    fn write_f64<W>(&mut self, writer: &mut W, value: f64) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        writer.write_all(number_to_string(value).as_bytes())
    }

    fn write_f32<W>(&mut self, writer: &mut W, value: f32) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        writer.write_all(number_to_string(f64::from(value)).as_bytes())
    }
}

/// Serializes `value` to compact JSON bytes with JavaScript number formatting.
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut out = Vec::with_capacity(256);
    let mut ser = serde_json::Serializer::with_formatter(&mut out, JsFormatter);
    value.serialize(&mut ser)?;
    Ok(out)
}

pub fn to_string<T: Serialize + ?Sized>(value: &T) -> String {
    match to_vec(value) {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
        Err(_) => "null".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formats_like_javascript() {
        assert_eq!(number_to_string(0.0), "0");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(-1.5), "-1.5");
        assert_eq!(number_to_string(0.000001), "0.000001");
        assert_eq!(number_to_string(0.0000001), "1e-7");
        assert_eq!(number_to_string(1.5e-7), "1.5e-7");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e20), "100000000000000000000");
        assert_eq!(number_to_string(12345678901234567890.123), "12345678901234567000");
        assert_eq!(number_to_string(f64::MAX), "1.7976931348623157e+308");
        assert_eq!(number_to_string(-f64::MAX), "-1.7976931348623157e+308");
        assert_eq!(number_to_string(5e-324), "5e-324");
        assert_eq!(number_to_string(123.456), "123.456");
        assert_eq!(number_to_string(1234.5), "1234.5");
        assert_eq!(number_to_string(0.1 + 0.2), "0.30000000000000004");
    }

    #[test]
    fn serializes_floats_without_trailing_zero_and_negative_zero() {
        let v = json!({"a": 2.0, "b": -0.0, "c": 1e21, "d": 7, "e": "x\n\"", "f": null});
        assert_eq!(
            to_string(&v),
            r#"{"a":2,"b":0,"c":1e+21,"d":7,"e":"x\n\"","f":null}"#
        );
    }
}
