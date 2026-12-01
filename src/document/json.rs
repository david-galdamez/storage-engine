//! JSON in and out (ADR 0008, ADR 0009).
//!
//! Input goes through `serde_json`'s deserializer with a streaming
//! `DeserializeSeed`/`Visitor` that feeds a [`DocumentBuilder`] directly: no
//! tree is built. Output is a hand-written compact writer over
//! [`fmt::Write`]. Types JSON lacks are written as one-key objects:
//! `{"$uuid":"..."}`, `{"$binary":"<hex>"}`, `{"$date":<ms>}` and, only for
//! NaN and the infinities, `{"$float":"NaN"|"Infinity"|"-Infinity"}`. These
//! extended forms are output only: on input they are plain objects.
//!
//! Known losses: the NaN sign and payload are not written; integers outside
//! `i64` parse as a lossy `f64`; `-0` parses as the float `-0.0`.

use std::fmt;

use serde::Deserializer as _;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use super::{DocumentBuilder, DocumentError, DocumentRef, ObjectRef, Value};

/// Streams the members of one top-level JSON object into `b`'s open object:
/// the root, or a nested object opened with `begin_object`.
///
/// `_id` is neither generated nor checked here: the caller writes `_id` first
/// when it wants one, and a JSON `_id` member then fails with `DuplicateKey`
/// at `finish()`. Call `finish()` yourself afterwards.
///
/// # Errors
/// `Json` for malformed input or a non-object root, `TooDeep`, and any
/// builder error (`TooLarge`, `DuplicateKey` from nested objects, ...)
/// unchanged.
pub fn parse_into(input: &str, b: &mut DocumentBuilder<'_>) -> Result<(), DocumentError> {
    let mut de = serde_json::Deserializer::from_str(input);
    let mut sink = Sink { b, err: None };
    let res = de
        .deserialize_map(RootVisitor(&mut sink))
        .and_then(|()| de.end());
    res.map_err(|e| sink.err.take().unwrap_or(DocumentError::Json(e)))
}

/// Convenience: a new builder on `out`, [`parse_into`], then `finish`.
/// Returns the document length.
///
/// On error `out` may hold partial bytes; discard it.
///
/// # Errors
/// See [`parse_into`]; also `DuplicateKey` and `TooLarge` from `finish`.
pub fn parse(input: &str, out: &mut Vec<u8>) -> Result<usize, DocumentError> {
    let mut b = DocumentBuilder::new(out);
    parse_into(input, &mut b)?;
    b.finish()
}

/// The builder plus the first builder error, which serde cannot carry (its
/// errors are `serde_json::Error`s built from text).
struct Sink<'b, 'a> {
    b: &'b mut DocumentBuilder<'a>,
    err: Option<DocumentError>,
}

impl Sink<'_, '_> {
    /// Passes `Ok` on; stashes a builder error and aborts the deserializer.
    fn feed<E: de::Error>(&mut self, r: Result<(), DocumentError>) -> Result<(), E> {
        r.map_err(|e| {
            self.err = Some(e);
            E::custom("document builder error")
        })
    }
}

/// `u64` to `f64` with round-to-nearest-even, without `as`: the high and low
/// halves are exact in `f64`, and the fused multiply-add rounds once.
fn u64_to_f64(v: u64) -> f64 {
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & 0xFFFF_FFFF).unwrap_or(u32::MAX);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}

/// The members of an object (already open in the builder) until its end.
fn members<'de, A: MapAccess<'de>>(sink: &mut Sink<'_, '_>, mut map: A) -> Result<(), A::Error> {
    while map.next_key_seed(KeySeed(&mut *sink))?.is_some() {
        map.next_value_seed(ValueSeed(&mut *sink))?;
    }
    Ok(())
}

/// The top-level object: its members go into the builder's already-open root.
struct RootVisitor<'s, 'b, 'a>(&'s mut Sink<'b, 'a>);

impl<'de> Visitor<'de> for RootVisitor<'_, '_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        members(self.0, map)
    }
}

struct KeySeed<'s, 'b, 'a>(&'s mut Sink<'b, 'a>);

impl<'de> DeserializeSeed<'de> for KeySeed<'_, '_, '_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_str(self)
    }
}

impl Visitor<'_> for KeySeed<'_, '_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string key")
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<(), E> {
        let r = self.0.b.key(s);
        self.0.feed(r)
    }
}

struct ValueSeed<'s, 'b, 'a>(&'s mut Sink<'b, 'a>);

impl<'de> DeserializeSeed<'de> for ValueSeed<'_, '_, '_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for ValueSeed<'_, '_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        let r = self.0.b.null();
        self.0.feed(r)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<(), E> {
        let r = self.0.b.bool(v);
        self.0.feed(r)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<(), E> {
        let r = self.0.b.int64(v);
        self.0.feed(r)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<(), E> {
        let r = match i64::try_from(v) {
            Ok(n) => self.0.b.int64(n),
            Err(_) => self.0.b.float64(u64_to_f64(v)),
        };
        self.0.feed(r)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<(), E> {
        if !v.is_finite() {
            return Err(E::custom("number out of range"));
        }
        let r = self.0.b.float64(v);
        self.0.feed(r)
    }

    fn visit_str<E: de::Error>(self, s: &str) -> Result<(), E> {
        let r = self.0.b.string(s);
        self.0.feed(r)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        // `begin_*` runs before any child is read, so depth is bounded first.
        let r = self.0.b.begin_array();
        self.0.feed(r)?;
        while seq.next_element_seed(ValueSeed(&mut *self.0))?.is_some() {}
        let r = self.0.b.end();
        self.0.feed(r)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        let r = self.0.b.begin_object();
        self.0.feed(r)?;
        members(&mut *self.0, map)?;
        let r = self.0.b.end();
        self.0.feed(r)
    }
}

// ---- output ----
//
// The writers only pass on an error from `w`; they never invent one, so
// `ToString` (which panics on a failing `Display`) is safe on their output.

/// Writes one value as compact JSON.
///
/// # Errors
/// Only what `w` returns.
pub fn write_value<W: fmt::Write>(w: &mut W, v: Value<'_>) -> fmt::Result {
    match v {
        Value::Null => w.write_str("null"),
        Value::Bool(b) => w.write_str(if b { "true" } else { "false" }),
        Value::Int64(n) => write!(w, "{n}"),
        Value::Float64(f) => write_float(w, f),
        Value::String(s) => write_json_string(w, s),
        Value::Binary(bytes) => {
            w.write_str("{\"$binary\":\"")?;
            for byte in bytes {
                write!(w, "{byte:02x}")?;
            }
            w.write_str("\"}")
        }
        Value::Array(a) => {
            w.write_char('[')?;
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    w.write_char(',')?;
                }
                write_value(w, item)?;
            }
            w.write_char(']')
        }
        Value::Object(o) => write_object(w, o),
        Value::Uuid(u) => write!(w, "{{\"$uuid\":\"{u}\"}}"),
        Value::Datetime(ms) => write!(w, "{{\"$date\":{ms}}}"),
    }
}

/// Writes an object as compact JSON, keys in stored (sorted) order.
///
/// # Errors
/// Only what `w` returns.
pub fn write_object<W: fmt::Write>(w: &mut W, o: ObjectRef<'_>) -> fmt::Result {
    w.write_char('{')?;
    for (i, (k, v)) in o.iter().enumerate() {
        if i > 0 {
            w.write_char(',')?;
        }
        write_json_string(w, k)?;
        w.write_char(':')?;
        write_value(w, v)?;
    }
    w.write_char('}')
}

fn write_json_string<W: fmt::Write>(w: &mut W, s: &str) -> fmt::Result {
    w.write_char('"')?;
    let mut run = 0;
    for (i, c) in s.char_indices() {
        if !matches!(c, '"' | '\\' | '\0'..='\u{1f}' | '\u{7f}') {
            continue;
        }
        if let Some(text) = s.get(run..i) {
            w.write_str(text)?;
        }
        match c {
            '"' => w.write_str("\\\"")?,
            '\\' => w.write_str("\\\\")?,
            '\u{8}' => w.write_str("\\b")?,
            '\u{c}' => w.write_str("\\f")?,
            '\n' => w.write_str("\\n")?,
            '\r' => w.write_str("\\r")?,
            '\t' => w.write_str("\\t")?,
            other => write!(w, "\\u{:04x}", u32::from(other))?,
        }
        run = i.saturating_add(c.len_utf8());
    }
    if let Some(text) = s.get(run..) {
        w.write_str(text)?;
    }
    w.write_char('"')
}

/// Remembers whether a `.` went through.
struct DotWatch<'w, W> {
    inner: &'w mut W,
    dot: bool,
}

impl<W: fmt::Write> fmt::Write for DotWatch<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.dot |= s.contains('.');
        self.inner.write_str(s)
    }
}

/// Finite floats always carry a `.` or an exponent so they read back as
/// floats. NaN and the infinities use `{"$float": ...}` (the NaN sign and
/// payload are lost).
fn write_float<W: fmt::Write>(w: &mut W, v: f64) -> fmt::Result {
    if v.is_nan() {
        return w.write_str("{\"$float\":\"NaN\"}");
    }
    if v.is_infinite() {
        return w.write_str(if v.is_sign_negative() {
            "{\"$float\":\"-Infinity\"}"
        } else {
            "{\"$float\":\"Infinity\"}"
        });
    }
    let a = v.abs();
    if v.classify() == std::num::FpCategory::Zero || (1e-5..1e16).contains(&a) {
        let mut watch = DotWatch {
            inner: w,
            dot: false,
        };
        fmt::Write::write_fmt(&mut watch, format_args!("{v}"))?;
        if !watch.dot {
            w.write_str(".0")?;
        }
        Ok(())
    } else {
        write!(w, "{v:e}")
    }
}

impl fmt::Display for DocumentRef<'_> {
    /// Compact JSON of the root object.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_object(f, self.root())
    }
}

impl fmt::Display for Value<'_> {
    /// Compact JSON of the value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_value(f, *self)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::ensure;

    use super::*;

    #[test]
    fn u64_to_f64_matches_std_parse() -> anyhow::Result<()> {
        let cases = [
            1_u64 << 63,
            (1 << 63) + 1,
            (((1 << 53) + 1) << 8) + 0x7f,
            (((1 << 53) + 1) << 8) + 0x80,
            (((1 << 53) + 3) << 8) + 0x80,
            u64::MAX,
            0x1234_5678_9abc_def0,
            9_223_372_036_854_775_808,
            u64::from(u32::MAX),
            0,
        ];
        for v in cases {
            let want = v.to_string().parse::<f64>()?;
            ensure!(
                u64_to_f64(v).to_bits() == want.to_bits(),
                "{v}: {} vs {want}",
                u64_to_f64(v)
            );
        }
        Ok(())
    }

    fn float(v: f64) -> anyhow::Result<String> {
        let mut s = String::new();
        write_float(&mut s, v)?;
        Ok(s)
    }

    #[test]
    fn float_output() -> anyhow::Result<()> {
        let cases = [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (0.1, "0.1"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e16"),
            (1e-5, "0.00001"),
            (9.999e-6, "9.999e-6"),
            (f64::MAX, "1.7976931348623157e308"),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
            (5e-324, "5e-324"),
            (f64::NAN, "{\"$float\":\"NaN\"}"),
            (f64::INFINITY, "{\"$float\":\"Infinity\"}"),
            (f64::NEG_INFINITY, "{\"$float\":\"-Infinity\"}"),
        ];
        for (v, want) in cases {
            let got = float(v)?;
            ensure!(got == want, "{v:?}: got {got}, want {want}");
        }
        Ok(())
    }
}
