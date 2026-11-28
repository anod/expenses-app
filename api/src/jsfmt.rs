//! JavaScript-compatible number text and JSON serialization.
//!
//! `JSON.stringify` prints numbers with ECMAScript `Number::toString`, which differs from
//! Rust's shortest round-trip formatting (`1e21` vs `1e+21`, `0.000001` vs `1e-6`, `-0`).

use serde::Serialize;
use serde_json::ser::Formatter;
use std::fmt::{self, Write as _};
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

/// The longest `Number::toString(10)` text is 25 bytes and the longest `{:e}` text 23.
const NUMBER_CAPACITY: usize = 40;

/// Integers below 2^53 are exact, so their shortest digits are the decimal digits themselves.
const EXACT_INTEGER_LIMIT: f64 = 9_007_199_254_740_992.0;

/// A fixed-size text buffer: running out of room is reported (`None`), never a panic.
struct NumberBuf {
    bytes: [u8; NUMBER_CAPACITY],
    len: usize,
}

impl NumberBuf {
    fn new() -> Self {
        Self {
            bytes: [0; NUMBER_CAPACITY],
            len: 0,
        }
    }

    fn extend(&mut self, text: &[u8]) -> Option<()> {
        let slot = self.bytes.get_mut(self.len..self.len + text.len())?;
        slot.copy_from_slice(text);
        self.len += text.len();
        Some(())
    }

    fn zeros(&mut self, count: usize) -> Option<()> {
        (0..count).try_for_each(|_| self.extend(b"0"))
    }

    fn decimal(&mut self, mut value: u64) -> Option<()> {
        let mut digits = [0u8; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.extend(&digits[start..])
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl fmt::Write for NumberBuf {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.extend(text.as_bytes()).ok_or(fmt::Error)
    }
}

/// `Number::toString(10)` of `x` into `out` without allocating: the twin of [`number_to_string`],
/// which the tests compare it with. `None` means the buffers were too small (not reachable for an
/// `f64`), and the caller falls back to the reference.
fn format_number(x: f64, out: &mut NumberBuf) -> Option<()> {
    if x.is_nan() {
        return out.extend(b"NaN");
    }
    if x == 0.0 {
        return out.extend(b"0");
    }
    if x.is_infinite() {
        return out.extend(if x > 0.0 {
            &b"Infinity"[..]
        } else {
            &b"-Infinity"[..]
        });
    }
    if x < 0.0 {
        out.extend(b"-")?;
    }
    let abs = x.abs();
    if abs < EXACT_INTEGER_LIMIT && abs.fract() == 0.0 {
        return out.decimal(abs as u64);
    }

    let mut scientific = NumberBuf::new();
    write!(scientific, "{abs:e}").ok()?;
    let text = scientific.as_bytes();
    let exponent_at = text.iter().position(|&byte| byte == b'e')?;
    let mut digits = [0u8; 24];
    let mut count = 0usize;
    for &byte in &text[..exponent_at] {
        if byte != b'.' {
            *digits.get_mut(count)? = byte;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    let mut exponent = 0i32;
    let mut negative_exponent = false;
    for &byte in &text[exponent_at + 1..] {
        match byte {
            b'-' => negative_exponent = true,
            b'0'..=b'9' => exponent = exponent * 10 + i32::from(byte - b'0'),
            _ => return None,
        }
    }
    if negative_exponent {
        exponent = -exponent;
    }

    let k = count as i32;
    let n = exponent + 1;
    if k <= n && n <= 21 {
        out.extend(&digits[..count])?;
        out.zeros((n - k) as usize)
    } else if 0 < n && n <= 21 {
        let point = n as usize;
        out.extend(&digits[..point])?;
        out.extend(b".")?;
        out.extend(&digits[point..count])
    } else if -6 < n && n <= 0 {
        out.extend(b"0.")?;
        out.zeros((-n) as usize)?;
        out.extend(&digits[..count])
    } else {
        let e = n - 1;
        out.extend(&digits[..1])?;
        if count > 1 {
            out.extend(b".")?;
            out.extend(&digits[1..count])?;
        }
        out.extend(if e < 0 { b"e-" } else { b"e+" })?;
        out.decimal(u64::from(e.unsigned_abs()))
    }
}

fn write_number<W: ?Sized + io::Write>(writer: &mut W, x: f64) -> io::Result<()> {
    let mut text = NumberBuf::new();
    match format_number(x, &mut text) {
        Some(()) => writer.write_all(text.as_bytes()),
        None => writer.write_all(number_to_string(x).as_bytes()),
    }
}

/// serde_json formatter that prints floats the way `JSON.stringify` does.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsFormatter;

impl Formatter for JsFormatter {
    fn write_f64<W>(&mut self, writer: &mut W, value: f64) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        write_number(writer, value)
    }

    fn write_f32<W>(&mut self, writer: &mut W, value: f32) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        write_number(writer, f64::from(value))
    }
}

/// Serializes `value` to compact JSON bytes with JavaScript number formatting.
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, serde_json::Error> {
    to_vec_with_capacity(value, 256)
}

/// [`to_vec`] into a buffer that starts with room for `capacity` bytes, for large bodies whose
/// size is known roughly in advance.
pub fn to_vec_with_capacity<T: Serialize + ?Sized>(
    value: &T,
    capacity: usize,
) -> Result<Vec<u8>, serde_json::Error> {
    let mut out = Vec::with_capacity(capacity);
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
        assert_eq!(
            number_to_string(12345678901234567890.123),
            "12345678901234567000"
        );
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

    fn formatted(x: f64) -> String {
        let mut text = NumberBuf::new();
        format_number(x, &mut text).expect("an f64 always fits the buffer");
        String::from_utf8(text.as_bytes().to_vec()).unwrap()
    }

    #[test]
    fn allocation_free_formatting_matches_the_reference() {
        let edges = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -0.5,
            0.000001,
            1e-7,
            1.5e-7,
            -1.5e-7,
            123.456,
            1234.5,
            0.1 + 0.2,
            1e15,
            1e16,
            1e17,
            1e20,
            1e21,
            -1e21,
            1.2e21,
            12345678901234567890.123,
            4503599627370496.0,
            4503599627370497.0,
            4503599627370497.5,
            9007199254740991.0,
            9007199254740992.0,
            9007199254740994.0,
            f64::MAX,
            -f64::MAX,
            f64::MIN_POSITIVE,
            5e-324,
            f64::EPSILON,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for x in edges {
            assert_eq!(formatted(x), number_to_string(x), "{x:?}");
        }

        // xorshift64*: a deterministic stream of bit patterns, cent amounts and whole numbers.
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for _ in 0..200_000 {
            let bits = next();
            let x = f64::from_bits(bits);
            assert_eq!(formatted(x), number_to_string(x), "bits {bits:#x}");
        }
        for _ in 0..100_000 {
            let cents = (next() % 2_000_000_000) as i64 - 1_000_000_000;
            let amount = cents as f64 / 100.0;
            for x in [amount, amount * 1.0725, amount / 7.0] {
                assert_eq!(formatted(x), number_to_string(x), "{x:?}");
            }
        }
        for _ in 0..50_000 {
            let shift = next() % 64;
            let whole = (next() >> shift) as f64;
            assert_eq!(formatted(whole), number_to_string(whole), "{whole:?}");
            assert_eq!(formatted(-whole), number_to_string(-whole), "-{whole:?}");
        }
    }

    #[test]
    fn presized_serialization_is_the_same_text() {
        let v = json!({"a": [1.5, -0.0, 1e21, 0.1], "b": "x", "c": {"d": null}});
        assert_eq!(to_vec_with_capacity(&v, 4096).unwrap(), to_vec(&v).unwrap());
        assert_eq!(to_vec_with_capacity(&v, 0).unwrap(), to_vec(&v).unwrap());
    }
}
