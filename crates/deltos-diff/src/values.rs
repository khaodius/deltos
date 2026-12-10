//! How two cells compare: as keys, in the order databases sort them, and as values, for
//! whether a row changed.
//!
//! Drivers hand most typed values over as the database's own text ([`Value::Text`] with
//! the column's [`ValueKind`]), and two databases may hand the same number over in
//! different forms (`5`, `5.0`, `5.00`, `true` for MySQL's `1`). Both comparisons read
//! numbers as numbers whatever form they came in, and JSON as JSON, so a difference is
//! reported only when the stored values differ.

use std::cmp::Ordering;

use deltos_data::{Value, ValueKind};

/// Orders two key values as databases do for the common key types: numbers by value,
/// text and bytes by their bytes (the `C`/binary collation, and UUID and ObjectId text),
/// false before true. Values of different types order by type. NULL is never a key; it
/// sorts first here only so the order is total.
pub fn key_cmp(a: &Value, b: &Value, kind: ValueKind) -> Ordering {
    if let (Some(x), Some(y)) = (number(a, kind), number(b, kind)) {
        return x.cmp(&y);
    }
    // Infinities, NaN and exponent forms (`1e+20`, as PostgreSQL prints large floats)
    // have no exact form here; as floats, -inf sorts first and NaN last, as PostgreSQL
    // sorts them.
    if let (Some(x), Some(y)) = (float(a, kind), float(b, kind)) {
        return x.total_cmp(&y);
    }
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) | (Value::Json(x), Value::Json(y)) => {
            x.as_bytes().cmp(y.as_bytes())
        }
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        _ => rank(a).cmp(&rank(b)),
    }
}

/// The value as a float, for the numbers [`number`] has no exact form for.
fn float(v: &Value, kind: ValueKind) -> Option<f64> {
    match v {
        // Every NaN is the same, and sorts last.
        Value::Float(f) if f.is_nan() => Some(f64::NAN),
        Value::Float(f) => Some(*f),
        Value::Int(i) => Some(*i as f64),
        Value::Text(s) if kind.is_numeric() => match s.trim().to_ascii_lowercase().as_str() {
            "nan" => Some(f64::NAN),
            "infinity" | "inf" | "+infinity" => Some(f64::INFINITY),
            "-infinity" | "-inf" => Some(f64::NEG_INFINITY),
            t => t.parse().ok(),
        },
        _ => None,
    }
}

fn rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int(_) | Value::Float(_) => 2,
        Value::Text(_) => 3,
        Value::Bytes(_) => 4,
        Value::Json(_) => 5,
    }
}

/// Whether two cells hold the same value. `kind` is the column's, from either side.
pub fn same_value(a: &Value, b: &Value, kind: ValueKind) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => return true,
        (Value::Null, _) | (_, Value::Null) => return false,
        (Value::Text(x), Value::Text(y)) if x == y => return true,
        (Value::Json(x), Value::Json(y)) if x == y => return true,
        (Value::Bytes(x), Value::Bytes(y)) => return x == y,
        (Value::Bool(x), Value::Bool(y)) => return x == y,
        (Value::Float(x), Value::Float(y)) if x.is_nan() && y.is_nan() => return true,
        _ => {}
    }
    if let (Some(x), Some(y)) = (number(a, kind), number(b, kind)) {
        return x == y;
    }
    match (a, b) {
        (Value::Bytes(x), Value::Text(y)) | (Value::Text(y), Value::Bytes(x)) => {
            x.as_ref() == y.as_bytes()
        }
        (Value::Json(_), _) | (_, Value::Json(_)) | (Value::Text(_), Value::Text(_))
            if matches!(kind, ValueKind::Json | ValueKind::Array)
                || matches!(a, Value::Json(_))
                || matches!(b, Value::Json(_)) =>
        {
            match (json(a), json(b)) {
                (Some(x), Some(y)) => x == y,
                _ => false,
            }
        }
        _ => false,
    }
}

fn json(v: &Value) -> Option<serde_json::Value> {
    match v {
        Value::Json(s) | Value::Text(s) => serde_json::from_str(s).ok(),
        _ => None,
    }
}

/// A number in a form that compares exactly: sign, significant digits without leading or
/// trailing zeros, and where the point goes among them (`point` digits from the left;
/// negative or past the end for small and large numbers). Zero has no digits.
#[derive(Debug, Clone)]
pub(crate) struct Decimal {
    negative: bool,
    digits: String,
    point: i64,
}

impl Ord for Decimal {
    fn cmp(&self, other: &Self) -> Ordering {
        let zero = |d: &Decimal| d.digits.is_empty();
        let (a_neg, b_neg) = (self.negative && !zero(self), other.negative && !zero(other));
        let magnitude = || match (zero(self), zero(other)) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            // Both start with a non-zero digit, so the one whose point is further right
            // is larger; with the point in the same place, the digits decide.
            (false, false) => self
                .point
                .cmp(&other.point)
                .then_with(|| self.digits.cmp(&other.digits)),
        };
        match (a_neg, b_neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => magnitude(),
            (true, true) => magnitude().reverse(),
        }
    }
}

impl PartialEq for Decimal {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Decimal {}

impl PartialOrd for Decimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The value as an exact number, when it is one: integers, finite floats, booleans
/// against numbers (MySQL's `tinyint(1)`), and text in a numeric column or that reads as a
/// plain decimal number.
pub(crate) fn number(v: &Value, kind: ValueKind) -> Option<Decimal> {
    match v {
        Value::Int(i) => parse_decimal(&i.to_string()),
        Value::Float(f) if f.is_finite() => parse_decimal(&format_float(*f)),
        Value::Bool(b) if kind.is_numeric() || kind == ValueKind::Bool => {
            parse_decimal(if *b { "1" } else { "0" })
        }
        Value::Text(s) if kind.is_numeric() => parse_decimal(s.trim()),
        _ => None,
    }
}

/// A float written out in full, without an exponent, so it parses as a decimal.
fn format_float(f: f64) -> String {
    let text = f.to_string();
    if text.contains(['e', 'E']) {
        format!("{f:.17}")
    } else {
        text
    }
}

fn parse_decimal(text: &str) -> Option<Decimal> {
    let (negative, rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    // An exponent, as in `1.5e+20`, moves the point.
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], rest[at + 1..].parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    if !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let all = format!("{int}{frac}");
    let leading = all.len() - all.trim_start_matches('0').len();
    let digits = all.trim_start_matches('0').trim_end_matches('0').to_owned();
    let point = i64::try_from(int.len())
        .ok()?
        .saturating_sub(i64::try_from(leading).ok()?)
        .saturating_add(exponent);
    Some(Decimal {
        negative,
        point: if digits.is_empty() { 0 } else { point },
        digits,
    })
}

/// The kind both sides agree on for comparing a column: a numeric kind wins, so `5` and
/// `"5.0"` compare as numbers.
pub fn common_kind(a: ValueKind, b: ValueKind) -> ValueKind {
    let vague = matches!(a, ValueKind::Text | ValueKind::Other);
    if a.is_numeric() {
        a
    } else if b.is_numeric() || vague {
        b
    } else {
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Value {
        Value::text(s)
    }

    #[test]
    fn exponent_forms_are_exact() {
        let n = ValueKind::Decimal;
        assert!(same_value(&t("1e500"), &t("10e499"), n));
        assert_eq!(key_cmp(&t("1e-401"), &Value::Int(0), n), Ordering::Greater);
        assert_eq!(key_cmp(&t("-1e-401"), &t("-0.0"), n), Ordering::Less);
        assert!(same_value(&t("-0e5"), &Value::Int(0), n));
        assert!(same_value(&t("1.5e+3"), &Value::Int(1500), n));
        assert!(same_value(&t("25E-3"), &t("0.025"), n));
        assert_eq!(key_cmp(&t("1e+20"), &Value::Int(5), n), Ordering::Greater);
        assert_eq!(key_cmp(&t("-1e-20"), &Value::Int(0), n), Ordering::Less);
        assert_eq!(
            key_cmp(&t("100000000000000000001"), &t("1e+20"), n),
            Ordering::Greater
        );
    }

    #[test]
    fn infinities_and_nan_sort_at_the_ends() {
        let f = ValueKind::Float;
        let sorted = [
            Value::Float(f64::NEG_INFINITY),
            Value::Int(-5),
            Value::Float(2.5),
            t("1e300"),
            t("1.5e+301"),
            Value::Float(f64::INFINITY),
            t("NaN"),
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(key_cmp(a, b, f), i.cmp(&j), "{a:?} vs {b:?}");
            }
        }
        assert_eq!(
            key_cmp(&Value::Float(f64::NAN), &Value::Float(-f64::NAN), f),
            Ordering::Equal
        );
    }

    #[test]
    fn numbers_compare_by_value_in_any_form() {
        let k = ValueKind::Decimal;
        assert!(same_value(&t("1.50"), &t("1.5"), k));
        assert!(same_value(&Value::Int(5), &t("5.000"), k));
        assert!(same_value(
            &Value::Int(5),
            &Value::Float(5.0),
            ValueKind::Int
        ));
        assert!(same_value(
            &Value::Bool(true),
            &Value::Int(1),
            ValueKind::Bool
        ));
        assert!(!same_value(&t("1.5"), &t("1.05"), k));
        assert!(same_value(&t("-0"), &t("0.00"), k));
        assert!(same_value(
            &Value::Float(1e20),
            &t("100000000000000000000"),
            k
        ));
        assert_eq!(key_cmp(&t("9"), &t("10"), k), Ordering::Less);
        assert_eq!(key_cmp(&t("-10"), &t("-9"), k), Ordering::Less);
        assert_eq!(key_cmp(&t("-0.5"), &t("0.1"), k), Ordering::Less);
        assert_eq!(key_cmp(&Value::Int(2), &Value::Int(10), k), Ordering::Less);
    }

    #[test]
    fn text_keys_order_by_bytes() {
        let k = ValueKind::Text;
        assert_eq!(key_cmp(&t("B"), &t("a"), k), Ordering::Less);
        assert_eq!(key_cmp(&t("a"), &t("ab"), k), Ordering::Less);
        // Text that looks like a number is still text in a text column.
        assert_eq!(key_cmp(&t("10"), &t("9"), k), Ordering::Less);
    }

    #[test]
    fn json_compares_as_json() {
        let a = Value::Json(r#"{"a":1,"b":[1,2]}"#.into());
        let b = Value::Json(r#"{ "b": [1, 2], "a": 1 }"#.into());
        assert!(same_value(&a, &b, ValueKind::Json));
        assert!(same_value(&a, &t(r#"{"b":[1,2],"a":1}"#), ValueKind::Json));
        assert!(!same_value(
            &a,
            &Value::Json(r#"{"a":2}"#.into()),
            ValueKind::Json
        ));
        // Plain text is not parsed.
        assert!(!same_value(&t("1"), &t("1.0"), ValueKind::Text));
    }

    #[test]
    fn nulls_and_bytes() {
        assert!(same_value(&Value::Null, &Value::Null, ValueKind::Text));
        assert!(!same_value(&Value::Null, &t(""), ValueKind::Text));
        assert!(same_value(
            &Value::Bytes(b"hi".to_vec().into()),
            &t("hi"),
            ValueKind::Bytes
        ));
        assert!(same_value(
            &Value::Float(f64::NAN),
            &Value::Float(f64::NAN),
            ValueKind::Float
        ));
    }
}
