//! CQL values and types to and from Deltos' [`Value`] and [`ValueKind`].
//!
//! Dates, times, decimals, UUIDs and addresses become text in the form CQL reads back, so
//! an edited cell goes straight into a literal. Collections, tuples, vectors and
//! user-defined types become JSON in the form Cassandra's `toJson` writes, which
//! `fromJson` reads back: map keys as strings, sets as arrays, blobs as `0x` strings and
//! exact numbers as strings so no digit is lost.

use deltos_data::{Error, Result, Value, ValueKind};
use scylla::frame::response::result::{CollectionType, ColumnType, NativeType};
use scylla::value::{CqlDuration, CqlValue};
use serde_json::Value as Json;

use crate::util;

/// Exponents past which a decimal is written as `digitsE<exp>` rather than spelled out.
const MAX_SPELLED_EXPONENT: i64 = 100;

const NANOS_PER_DAY: i64 = 86_400_000_000_000;
const MILLIS_PER_DAY: i64 = 86_400_000;

/// A cell of a result.
pub(crate) fn value(cell: Option<&CqlValue>) -> Value {
    let Some(cell) = cell else {
        return Value::Null;
    };
    match cell {
        CqlValue::Ascii(s) | CqlValue::Text(s) => Value::Text(s.as_str().into()),
        CqlValue::Boolean(b) => Value::Bool(*b),
        CqlValue::Blob(b) => Value::Bytes(b.as_slice().into()),
        CqlValue::Empty => Value::Text("".into()),
        CqlValue::Counter(c) => Value::Int(c.0),
        CqlValue::BigInt(n) => Value::Int(*n),
        CqlValue::Int(n) => Value::Int(i64::from(*n)),
        CqlValue::SmallInt(n) => Value::Int(i64::from(*n)),
        CqlValue::TinyInt(n) => Value::Int(i64::from(*n)),
        CqlValue::Double(f) => Value::Float(*f),
        CqlValue::Float(f) => Value::Float(widen(*f)),
        CqlValue::List(_)
        | CqlValue::Set(_)
        | CqlValue::Map(_)
        | CqlValue::Tuple(_)
        | CqlValue::Vector(_)
        | CqlValue::UserDefinedType { .. } => Value::Json(json(cell).to_string().into()),
        other => match scalar_text(other) {
            Some(text) => Value::Text(text.into()),
            None => Value::Text(other.to_string().into()),
        },
    }
}

/// An `f32` as the `f64` with the same shortest decimal form, so `0.1f32` shows as `0.1`
/// rather than `0.10000000149011612`.
fn widen(f: f32) -> f64 {
    if f.is_finite() {
        f.to_string().parse().unwrap_or(f64::from(f))
    } else {
        f64::from(f)
    }
}

/// The text form of a value that is shown as text: decimals, varints, dates, times,
/// timestamps, durations, addresses and UUIDs.
fn scalar_text(cell: &CqlValue) -> Option<String> {
    Some(match cell {
        CqlValue::Decimal(d) => {
            let (bytes, scale) = d.as_signed_be_bytes_slice_and_exponent();
            decimal_text(bytes, scale)
        }
        CqlValue::Varint(v) => varint_text(v.as_signed_bytes_be_slice()),
        CqlValue::Date(d) => date_text(i64::from(d.0) - (1 << 31)),
        CqlValue::Time(t) => time_text(t.0),
        CqlValue::Timestamp(t) => timestamp_text(t.0),
        CqlValue::Duration(d) => duration_text(d),
        CqlValue::Inet(ip) => ip.to_string(),
        CqlValue::Uuid(u) => u.to_string(),
        CqlValue::Timeuuid(u) => u.to_string(),
        _ => return None,
    })
}

/// A value as `toJson` writes it.
pub(crate) fn json(cell: &CqlValue) -> Json {
    let float = |f: f64| {
        serde_json::Number::from_f64(f)
            .map(Json::Number)
            .unwrap_or_else(|| Json::String(util::float_text(f)))
    };
    match cell {
        CqlValue::Ascii(s) | CqlValue::Text(s) => Json::String(s.clone()),
        CqlValue::Boolean(b) => Json::Bool(*b),
        CqlValue::Blob(b) => {
            let mut out = String::from("0x");
            util::push_hex(&mut out, b);
            Json::String(out)
        }
        CqlValue::Empty => Json::String(String::new()),
        CqlValue::Counter(c) => Json::from(c.0),
        CqlValue::BigInt(n) => Json::from(*n),
        CqlValue::Int(n) => Json::from(*n),
        CqlValue::SmallInt(n) => Json::from(*n),
        CqlValue::TinyInt(n) => Json::from(*n),
        CqlValue::Double(f) => float(*f),
        CqlValue::Float(f) => float(widen(*f)),
        CqlValue::List(items) | CqlValue::Set(items) | CqlValue::Vector(items) => {
            Json::Array(items.iter().map(json).collect())
        }
        CqlValue::Tuple(items) => Json::Array(
            items
                .iter()
                .map(|v| v.as_ref().map_or(Json::Null, json))
                .collect(),
        ),
        CqlValue::Map(pairs) => Json::Object(
            pairs
                .iter()
                .map(|(k, v)| {
                    let key = match json(k) {
                        Json::String(s) => s,
                        other => other.to_string(),
                    };
                    (key, json(v))
                })
                .collect(),
        ),
        CqlValue::UserDefinedType { fields, .. } => Json::Object(
            fields
                .iter()
                .map(|(name, v)| (name.clone(), v.as_ref().map_or(Json::Null, json)))
                .collect(),
        ),
        other => Json::String(scalar_text(other).unwrap_or_else(|| other.to_string())),
    }
}

/// Bytes past which a varint is shown in hex: decimal conversion takes time that grows
/// with the square of the length.
const MAX_DECIMAL_BYTES: usize = 4096;

/// A two's complement big-endian integer in decimal, or as `blobAsVarint(0x...)`, which
/// CQL reads back, past [`MAX_DECIMAL_BYTES`].
pub(crate) fn varint_text(bytes: &[u8]) -> String {
    if bytes.len() > MAX_DECIMAL_BYTES {
        let mut out = String::from("blobAsVarint(0x");
        util::push_hex(&mut out, bytes);
        out.push(')');
        return out;
    }
    let negative = bytes.first().is_some_and(|b| b & 0x80 != 0);
    let mut magnitude: Vec<u8> = bytes.to_vec();
    if negative {
        // Two's complement: invert and add one.
        for b in magnitude.iter_mut() {
            *b = !*b;
        }
        for b in magnitude.iter_mut().rev() {
            let (sum, carry) = b.overflowing_add(1);
            *b = sum;
            if !carry {
                break;
            }
        }
    }
    // Base 10^9 limbs, least significant first.
    let mut limbs: Vec<u32> = Vec::new();
    for byte in magnitude {
        let mut carry = u64::from(byte);
        for limb in limbs.iter_mut() {
            let v = u64::from(*limb) * 256 + carry;
            *limb = (v % 1_000_000_000) as u32;
            carry = v / 1_000_000_000;
        }
        while carry > 0 {
            limbs.push((carry % 1_000_000_000) as u32);
            carry /= 1_000_000_000;
        }
    }
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    match limbs.split_last() {
        None => return "0".to_string(),
        Some((top, rest)) => {
            out.push_str(&top.to_string());
            for limb in rest.iter().rev() {
                out.push_str(&format!("{limb:09}"));
            }
        }
    }
    out
}

/// An unscaled integer and a scale as a decimal number: `12345` with scale 2 is
/// `123.45`. Very large or very small exponents use `E` notation, which CQL reads too.
pub(crate) fn decimal_text(unscaled: &[u8], scale: i32) -> String {
    if unscaled.len() > MAX_DECIMAL_BYTES {
        // CQL's own form for a value this long: the scale, then the digits, as bytes.
        let mut out = String::from("blobAsDecimal(0x");
        util::push_hex(&mut out, &scale.to_be_bytes());
        util::push_hex(&mut out, unscaled);
        out.push(')');
        return out;
    }
    let digits = varint_text(unscaled);
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(d) => ("-", d.to_string()),
        None => ("", digits),
    };
    let scale = i64::from(scale);
    let len = digits.len() as i64;
    if scale == 0 {
        format!("{sign}{digits}")
    } else if scale < 0 {
        if -scale <= MAX_SPELLED_EXPONENT {
            format!("{sign}{digits}{}", "0".repeat((-scale) as usize))
        } else {
            format!("{sign}{digits}E+{}", -scale)
        }
    } else if scale < len {
        let (whole, fraction) = digits.split_at((len - scale) as usize);
        format!("{sign}{whole}.{fraction}")
    } else if scale - len <= MAX_SPELLED_EXPONENT {
        format!("{sign}0.{}{digits}", "0".repeat((scale - len) as usize))
    } else {
        format!("{sign}{digits}E-{scale}")
    }
}

/// Days since 1970-01-01 as `YYYY-MM-DD`.
pub(crate) fn date_text(days: i64) -> String {
    let (y, m, d) = util::civil_from_days(days);
    if (0..=9999).contains(&y) {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y}-{m:02}-{d:02}")
    }
}

/// Nanoseconds since midnight as `HH:MM:SS` with as many fraction digits as it needs.
pub(crate) fn time_text(nanos: i64) -> String {
    let nanos = nanos.rem_euclid(NANOS_PER_DAY);
    let seconds = nanos / 1_000_000_000;
    let mut out = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    );
    let fraction = nanos % 1_000_000_000;
    if fraction > 0 {
        let digits = format!("{fraction:09}");
        out.push('.');
        out.push_str(digits.trim_end_matches('0'));
    }
    out
}

/// Milliseconds since the epoch as `YYYY-MM-DD HH:MM:SS[.mmm]Z`, which CQL reads back.
pub(crate) fn timestamp_text(millis: i64) -> String {
    let days = millis.div_euclid(MILLIS_PER_DAY);
    let rest = millis.rem_euclid(MILLIS_PER_DAY);
    let mut out = date_text(days);
    out.push(' ');
    out.push_str(&time_text(rest * 1_000_000));
    out.push('Z');
    out
}

/// A duration as a CQL duration literal, such as `1y2mo3d4h5m6s`.
pub(crate) fn duration_text(d: &CqlDuration) -> String {
    let negative = d.months < 0 || d.days < 0 || d.nanoseconds < 0;
    let months = i64::from(d.months).unsigned_abs();
    let days = i64::from(d.days).unsigned_abs();
    let nanos = d.nanoseconds.unsigned_abs();
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    let mut part = |n: u64, unit: &str| {
        if n > 0 {
            out.push_str(&n.to_string());
            out.push_str(unit);
        }
    };
    part(months / 12, "y");
    part(months % 12, "mo");
    part(days, "d");
    part(nanos / 3_600_000_000_000, "h");
    part(nanos / 60_000_000_000 % 60, "m");
    part(nanos / 1_000_000_000 % 60, "s");
    part(nanos / 1_000_000 % 1000, "ms");
    part(nanos / 1000 % 1000, "us");
    part(nanos % 1000, "ns");
    if out.is_empty() || out == "-" {
        return "0s".to_string();
    }
    out
}

/// The name of a type in a result, as CQL spells it.
pub(crate) fn type_name(typ: &ColumnType<'_>) -> String {
    match typ {
        ColumnType::Native(native) => native_name(native).to_string(),
        ColumnType::Collection { typ, .. } => match typ {
            CollectionType::List(t) => format!("list<{}>", type_name(t)),
            CollectionType::Set(t) => format!("set<{}>", type_name(t)),
            CollectionType::Map(k, v) => format!("map<{}, {}>", type_name(k), type_name(v)),
            _ => "collection".to_string(),
        },
        ColumnType::Vector { typ, dimensions } => {
            format!("vector<{}, {dimensions}>", type_name(typ))
        }
        ColumnType::UserDefinedType { definition, .. } => definition.name.to_string(),
        ColumnType::Tuple(items) => format!(
            "tuple<{}>",
            items.iter().map(type_name).collect::<Vec<_>>().join(", ")
        ),
        _ => "custom".to_string(),
    }
}

fn native_name(native: &NativeType) -> &'static str {
    match native {
        NativeType::Ascii => "ascii",
        NativeType::Boolean => "boolean",
        NativeType::Blob => "blob",
        NativeType::Counter => "counter",
        NativeType::Date => "date",
        NativeType::Decimal => "decimal",
        NativeType::Double => "double",
        NativeType::Duration => "duration",
        NativeType::Float => "float",
        NativeType::Int => "int",
        NativeType::BigInt => "bigint",
        NativeType::Text => "text",
        NativeType::Timestamp => "timestamp",
        NativeType::Inet => "inet",
        NativeType::SmallInt => "smallint",
        NativeType::TinyInt => "tinyint",
        NativeType::Time => "time",
        NativeType::Timeuuid => "timeuuid",
        NativeType::Uuid => "uuid",
        NativeType::Varint => "varint",
        _ => "custom",
    }
}

/// The outer type of a type name: `frozen<list<int>>` is `list`, `'org.x.Custom'` is a
/// custom type, and a user-defined type keeps its own name.
fn base_type(type_name: &str) -> String {
    let mut name = type_name.trim();
    while let Some(inner) = name
        .strip_prefix("frozen<")
        .and_then(|rest| rest.strip_suffix('>'))
    {
        name = inner.trim();
    }
    let base = name.split('<').next().unwrap_or(name).trim();
    base.to_ascii_lowercase()
}

/// What the grid shows for a column of a type, by its CQL name.
pub(crate) fn kind_of(type_name: &str) -> ValueKind {
    match base_type(type_name).as_str() {
        "ascii" | "text" | "varchar" => ValueKind::Text,
        "boolean" => ValueKind::Bool,
        "tinyint" | "smallint" | "int" | "bigint" | "counter" => ValueKind::Int,
        "varint" | "decimal" => ValueKind::Decimal,
        "float" | "double" => ValueKind::Float,
        "blob" => ValueKind::Bytes,
        "date" => ValueKind::Date,
        "time" => ValueKind::Time,
        "timestamp" => ValueKind::DateTime,
        "uuid" | "timeuuid" => ValueKind::Uuid,
        "inet" | "duration" | "custom" | "collection" => ValueKind::Other,
        "" => ValueKind::Other,
        b if b.starts_with('\'') => ValueKind::Other,
        // Collections, tuples, vectors and user-defined types.
        _ => ValueKind::Json,
    }
}

/// `name` as a CQL identifier, always quoted so case and reserved words are kept.
pub(crate) fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `text` as a CQL string literal.
pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `value` as a CQL literal for a column of `type_name`. Text the person typed is checked
/// against the type, so nothing but a literal of that type reaches the statement.
pub(crate) fn literal(type_name: &str, value: &Value) -> Result<String> {
    if value.is_null() {
        return Ok("null".to_string());
    }
    let text = || util::value_text(value).map(|t| t.trim().to_string());
    let bad = |what: &str| Error::Query(format!("{} is not {what}.", value.preview(60).trim()));
    let base = base_type(type_name);
    match base.as_str() {
        "ascii" | "text" | "varchar" => Ok(quote(&util::value_text(value).unwrap_or_default())),
        "boolean" => match value {
            Value::Bool(b) => Ok(b.to_string()),
            Value::Int(0) => Ok("false".into()),
            Value::Int(1) => Ok("true".into()),
            _ => match text().unwrap_or_default().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" => Ok("true".into()),
                "false" | "f" | "0" | "no" => Ok("false".into()),
                _ => Err(bad("true or false")),
            },
        },
        "varint" | "decimal" if is_blob_call(&text().unwrap_or_default()) => {
            // The form a value too long to show in digits is shown in.
            Ok(text().unwrap_or_default())
        }
        "tinyint" | "smallint" | "int" | "bigint" | "varint" => {
            let t = text().unwrap_or_default();
            if is_integer(&t) {
                // CQL has no unary plus.
                Ok(t.trim_start_matches('+').to_string())
            } else {
                Err(bad("a whole number"))
            }
        }
        "counter" => Err(Error::Query(
            "A counter changes only by adding to it: run UPDATE ... SET c = c + n in the editor."
                .into(),
        )),
        "float" | "double" => {
            let t = match value {
                Value::Float(f) => util::float_text(*f),
                _ => text().unwrap_or_default(),
            };
            match t.as_str() {
                "NaN" | "nan" => Ok("NaN".into()),
                "Infinity" | "inf" | "+Infinity" => Ok("Infinity".into()),
                "-Infinity" | "-inf" => Ok("-Infinity".into()),
                _ if is_number(&t) => Ok(t.trim_start_matches('+').to_string()),
                _ => Err(bad("a number")),
            }
        }
        "decimal" => {
            let t = match value {
                Value::Float(f) if f.is_finite() => f.to_string(),
                _ => text().unwrap_or_default(),
            };
            if is_number(&t) {
                Ok(t.trim_start_matches('+').to_string())
            } else {
                Err(bad("a number"))
            }
        }
        "blob" => {
            let bytes = match value {
                Value::Bytes(b) => b.to_vec(),
                _ => {
                    util::parse_hex(&text().unwrap_or_default()).ok_or_else(|| bad("hex bytes"))?
                }
            };
            let mut out = String::from("0x");
            util::push_hex(&mut out, &bytes);
            Ok(out)
        }
        "uuid" | "timeuuid" => {
            let t = text().unwrap_or_default();
            if is_uuid(&t) {
                Ok(t.to_ascii_lowercase())
            } else {
                Err(bad("a UUID"))
            }
        }
        "timestamp" => match value {
            Value::Int(ms) => Ok(ms.to_string()),
            _ => Ok(quote(&text().unwrap_or_default())),
        },
        "date" | "time" | "inet" => Ok(quote(&text().unwrap_or_default())),
        "duration" => {
            let t = text().unwrap_or_default();
            if is_duration(&t) {
                Ok(t)
            } else {
                Err(bad("a duration such as 1h30m"))
            }
        }
        b if b.is_empty() || b.starts_with('\'') => Err(Error::Query(format!(
            "Deltos cannot write values of the type {type_name}."
        ))),
        // Collections, tuples, vectors and user-defined types, from their JSON form.
        _ => {
            let t = util::value_text(value).unwrap_or_default();
            serde_json::from_str::<Json>(&t).map_err(|e| {
                Error::Query(format!("A {type_name} value is written as JSON here: {e}."))
            })?;
            Ok(format!("fromJson({})", quote(&t)))
        }
    }
}

/// `blobAsVarint(0x...)` or `blobAsDecimal(0x...)` with hex digits inside.
fn is_blob_call(t: &str) -> bool {
    ["blobAsVarint(0x", "blobAsDecimal(0x"].iter().any(|head| {
        t.strip_prefix(head)
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn is_integer(t: &str) -> bool {
    let digits = t.strip_prefix(['-', '+']).unwrap_or(t);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// A decimal number with an optional fraction and exponent.
fn is_number(t: &str) -> bool {
    let t = t.strip_prefix(['-', '+']).unwrap_or(t);
    let (mantissa, exponent) = match t.find(['e', 'E']) {
        Some(i) => (&t[..i], Some(&t[i + 1..])),
        None => (t, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    // CQL needs a digit before the point: `.5` does not parse.
    let mantissa_ok = !whole.is_empty() && digits(whole) && digits(fraction);
    mantissa_ok && exponent.is_none_or(is_integer)
}

/// A CQL duration literal: `1h30m`, `-2d`, or the ISO 8601 forms `P1DT2H` and `P2W`.
fn is_duration(t: &str) -> bool {
    let t = t.strip_prefix('-').unwrap_or(t);
    if let Some(iso) = t.strip_prefix(['P', 'p']) {
        return !iso.is_empty()
            && iso
                .bytes()
                .all(|b| b.is_ascii_digit() || b"YMWDTHSymwdths.".contains(&b));
    }
    if t.is_empty() {
        return false;
    }
    let mut rest = t;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        rest = &rest[digits..];
        let unit = rest
            .char_indices()
            .find(|(_, c)| !(c.is_ascii_alphabetic() || *c == 'µ'))
            .map_or(rest.len(), |(i, _)| i);
        let lower = rest[..unit].to_lowercase();
        if !["y", "mo", "w", "d", "h", "m", "s", "ms", "us", "µs", "ns"].contains(&lower.as_str())
        {
            return false;
        }
        rest = &rest[unit..];
    }
    true
}

fn is_uuid(t: &str) -> bool {
    let groups: Vec<&str> = t.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::value::{CqlDecimal, CqlTime, CqlTimestamp, CqlVarint};

    #[test]
    fn varints_and_decimals() {
        assert_eq!(varint_text(&[]), "0");
        assert_eq!(varint_text(&[0x00]), "0");
        assert_eq!(varint_text(&[0x7f]), "127");
        assert_eq!(varint_text(&[0x80]), "-128");
        assert_eq!(varint_text(&[0xff]), "-1");
        assert_eq!(varint_text(&[0x00, 0xff]), "255");
        assert_eq!(
            varint_text(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0]),
            "18446744073709551616"
        );
        assert_eq!(decimal_text(&[0x30, 0x39], 2), "123.45");
        assert_eq!(decimal_text(&[0xcf, 0xc7], 2), "-123.45");
        assert_eq!(decimal_text(&[0x05], 3), "0.005");
        assert_eq!(decimal_text(&[0x05], -2), "500");
        assert_eq!(decimal_text(&[0x05], 1000), "5E-1000");
        assert_eq!(decimal_text(&[0x05], -1000), "5E+1000");
        let d = CqlValue::Decimal(CqlDecimal::from_signed_be_bytes_and_exponent(
            vec![0x30, 0x39],
            2,
        ));
        assert_eq!(value(Some(&d)), Value::Text("123.45".into()));
        let v = CqlValue::Varint(CqlVarint::from_signed_bytes_be(vec![0xff, 0x00]));
        assert_eq!(value(Some(&v)), Value::Text("-256".into()));
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(date_text(0), "1970-01-01");
        assert_eq!(date_text(-1), "1969-12-31");
        assert_eq!(time_text(0), "00:00:00");
        assert_eq!(time_text(3_723_000_000_123), "01:02:03.000000123");
        assert_eq!(timestamp_text(0), "1970-01-01 00:00:00Z");
        assert_eq!(timestamp_text(-1), "1969-12-31 23:59:59.999Z");
        let t = CqlValue::Timestamp(CqlTimestamp(1_700_000_000_250));
        assert_eq!(
            value(Some(&t)),
            Value::Text("2023-11-14 22:13:20.25Z".into())
        );
        let t = CqlValue::Time(CqlTime(i64::MIN));
        // Out of range from the server still gives text, not a panic.
        assert!(matches!(value(Some(&t)), Value::Text(_)));
        let d = CqlDuration {
            months: 14,
            days: 3,
            nanoseconds: 3_661_000_000_001,
        };
        assert_eq!(duration_text(&d), "1y2mo3d1h1m1s1ns");
        let d = CqlDuration {
            months: 0,
            days: -1,
            nanoseconds: 0,
        };
        assert_eq!(duration_text(&d), "-1d");
        assert_eq!(
            duration_text(&CqlDuration {
                months: 0,
                days: 0,
                nanoseconds: 0
            }),
            "0s"
        );
    }

    #[test]
    fn collections_become_json() {
        let map = CqlValue::Map(vec![
            (CqlValue::Int(1), CqlValue::Text("a".into())),
            (CqlValue::Int(2), CqlValue::Blob(vec![0xab])),
        ]);
        assert_eq!(
            value(Some(&map)),
            Value::Json(r#"{"1":"a","2":"0xab"}"#.into())
        );
        let tuple = CqlValue::Tuple(vec![Some(CqlValue::Float(0.1)), None]);
        assert_eq!(value(Some(&tuple)), Value::Json("[0.1,null]".into()));
        let udt = CqlValue::UserDefinedType {
            keyspace: "k".into(),
            name: "u".into(),
            fields: vec![("x".into(), Some(CqlValue::Double(f64::NAN)))],
        };
        assert_eq!(value(Some(&udt)), Value::Json(r#"{"x":"NaN"}"#.into()));
        assert_eq!(value(None), Value::Null);
        assert_eq!(value(Some(&CqlValue::Float(0.1))), Value::Float(0.1));
    }

    #[test]
    fn kinds_by_name() {
        assert_eq!(kind_of("text"), ValueKind::Text);
        assert_eq!(kind_of("frozen<list<int>>"), ValueKind::Json);
        assert_eq!(kind_of("map<text, int>"), ValueKind::Json);
        assert_eq!(kind_of("address"), ValueKind::Json);
        assert_eq!(kind_of("timestamp"), ValueKind::DateTime);
        assert_eq!(
            kind_of("'org.apache.cassandra.db.marshal.X'"),
            ValueKind::Other
        );
    }

    #[test]
    fn literals_are_checked_against_the_type() {
        let lit = |t: &str, v: Value| literal(t, &v);
        assert_eq!(
            lit("text", Value::text("it's")).ok(),
            Some("'it''s'".into())
        );
        assert_eq!(lit("int", Value::text(" 42 ")).ok(), Some("42".into()));
        assert!(lit("int", Value::text("1; DROP TABLE t")).is_err());
        assert!(lit("bigint", Value::text("")).is_err());
        assert_eq!(
            lit("double", Value::Float(f64::NAN)).ok(),
            Some("NaN".into())
        );
        assert_eq!(
            lit("decimal", Value::text("-1.5e3")).ok(),
            Some("-1.5e3".into())
        );
        assert!(lit("decimal", Value::text("1e")).is_err());
        assert!(lit("decimal", Value::text(".")).is_err());
        assert_eq!(lit("blob", Value::text("0xAB")).ok(), Some("0xab".into()));
        assert!(lit("blob", Value::text("zz")).is_err());
        assert_eq!(
            lit("uuid", Value::text("123E4567-e89b-12d3-a456-426614174000")).ok(),
            Some("123e4567-e89b-12d3-a456-426614174000".into())
        );
        assert!(lit("uuid", Value::text("123e4567")).is_err());
        assert_eq!(
            lit("boolean", Value::text("TRUE")).ok(),
            Some("true".into())
        );
        assert_eq!(
            lit("duration", Value::text("1h30m")).ok(),
            Some("1h30m".into())
        );
        assert_eq!(
            lit("duration", Value::text("-1y2mo")).ok(),
            Some("-1y2mo".into())
        );
        assert_eq!(
            lit("duration", Value::text("P1DT2H")).ok(),
            Some("P1DT2H".into())
        );
        assert!(lit("duration", Value::text("1h'")).is_err());
        assert!(lit("duration", Value::text("abc")).is_err());
        assert!(lit("duration", Value::text("1x")).is_err());
        assert_eq!(lit("int", Value::text("+5")).ok(), Some("5".into()));
        assert_eq!(
            lit("varint", Value::text("blobAsVarint(0x01ff)")).ok(),
            Some("blobAsVarint(0x01ff)".into())
        );
        assert!(lit("varint", Value::text("blobAsVarint(0x01ff); x)")).is_err());
        assert!(lit("int", Value::text("blobAsVarint(0x01)")).is_err());
        let long = vec![1u8; MAX_DECIMAL_BYTES + 1];
        assert!(varint_text(&long).starts_with("blobAsVarint(0x0101"));
        assert!(decimal_text(&long, 2).starts_with("blobAsDecimal(0x000000020101"));
        assert!(lit("double", Value::text(".5")).is_err());
        assert_eq!(
            lit("frozen<list<int>>", Value::Json("[1,2]".into())).ok(),
            Some("fromJson('[1,2]')".into())
        );
        assert!(lit("list<int>", Value::text("[1,")).is_err());
        assert!(lit("counter", Value::Int(1)).is_err());
        assert_eq!(lit("int", Value::Null).ok(), Some("null".into()));
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
    }
}
