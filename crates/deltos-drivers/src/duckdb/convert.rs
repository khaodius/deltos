//! DuckDB results arrive as Arrow record batches. This turns their columns into
//! [`Column`]s and their cells into [`Value`]s.
//!
//! Numbers, text and bytes map to the matching [`Value`]. Dates, times, decimals and
//! intervals are kept as text, in the form DuckDB itself prints them, so they read back
//! unchanged when bound as parameters. Lists, structs and maps become JSON.

use ::duckdb::arrow::array::{
    Array, ArrayRef, AsArray, BinaryArray, BinaryViewArray, BooleanArray, FixedSizeBinaryArray,
    LargeBinaryArray, LargeStringArray, StringArray, StringViewArray,
};
use ::duckdb::arrow::datatypes::{
    DataType, Date32Type, Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimeUnit, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use ::duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use std::sync::Arc;

use deltos_data::{Column, Value, ValueKind};

use crate::util;

/// How timestamps and times print: DuckDB's own form, with a space between date and time.
fn format_options() -> FormatOptions<'static> {
    FormatOptions::default()
        .with_null("")
        .with_timestamp_format(Some("%Y-%m-%d %H:%M:%S%.f"))
        .with_timestamp_tz_format(Some("%Y-%m-%d %H:%M:%S%.f%:z"))
}

/// The column for an Arrow field, named the way DuckDB names the type.
pub(super) fn column(name: &str, data_type: &DataType) -> Column {
    Column::new(name, type_name(data_type), kind(data_type))
}

pub(super) fn kind(data_type: &DataType) -> ValueKind {
    match data_type {
        DataType::Boolean => ValueKind::Bool,
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32 => ValueKind::Int,
        // A UBIGINT can pass i64::MAX; it is kept exact as text past that.
        DataType::UInt64 => ValueKind::Decimal,
        DataType::Float16 | DataType::Float32 | DataType::Float64 => ValueKind::Float,
        DataType::Decimal32(..)
        | DataType::Decimal64(..)
        | DataType::Decimal128(..)
        | DataType::Decimal256(..) => ValueKind::Decimal,
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => ValueKind::Text,
        DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => ValueKind::Bytes,
        DataType::Date32 | DataType::Date64 => ValueKind::Date,
        DataType::Time32(_) | DataType::Time64(_) => ValueKind::Time,
        DataType::Timestamp(..) => ValueKind::DateTime,
        DataType::List(_)
        | DataType::LargeList(_)
        | DataType::ListView(_)
        | DataType::LargeListView(_)
        | DataType::FixedSizeList(..) => ValueKind::Array,
        DataType::Struct(_) | DataType::Map(..) | DataType::Union(..) => ValueKind::Json,
        DataType::Dictionary(_, value) => kind(value),
        _ => ValueKind::Other,
    }
}

/// DuckDB's name for the type behind an Arrow type.
pub(super) fn type_name(data_type: &DataType) -> String {
    match data_type {
        DataType::Boolean => "BOOLEAN".into(),
        DataType::Int8 => "TINYINT".into(),
        DataType::Int16 => "SMALLINT".into(),
        DataType::Int32 => "INTEGER".into(),
        DataType::Int64 => "BIGINT".into(),
        DataType::UInt8 => "UTINYINT".into(),
        DataType::UInt16 => "USMALLINT".into(),
        DataType::UInt32 => "UINTEGER".into(),
        DataType::UInt64 => "UBIGINT".into(),
        DataType::Float16 | DataType::Float32 => "FLOAT".into(),
        DataType::Float64 => "DOUBLE".into(),
        DataType::Decimal32(p, s)
        | DataType::Decimal64(p, s)
        | DataType::Decimal128(p, s)
        | DataType::Decimal256(p, s) => format!("DECIMAL({p},{s})"),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".into(),
        DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => "BLOB".into(),
        DataType::Date32 | DataType::Date64 => "DATE".into(),
        DataType::Time32(_) | DataType::Time64(_) => "TIME".into(),
        DataType::Timestamp(_, None) => "TIMESTAMP".into(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMP WITH TIME ZONE".into(),
        DataType::Interval(_) | DataType::Duration(_) => "INTERVAL".into(),
        DataType::List(field)
        | DataType::LargeList(field)
        | DataType::ListView(field)
        | DataType::LargeListView(field) => format!("{}[]", type_name(field.data_type())),
        DataType::FixedSizeList(field, n) => format!("{}[{n}]", type_name(field.data_type())),
        DataType::Struct(fields) => {
            let inner: Vec<String> = fields
                .iter()
                .map(|f| format!("{} {}", f.name(), type_name(f.data_type())))
                .collect();
            format!("STRUCT({})", inner.join(", "))
        }
        DataType::Map(..) => "MAP".into(),
        DataType::Union(..) => "UNION".into(),
        DataType::Dictionary(..) => "ENUM".into(),
        DataType::Null => "NULL".into(),
        other => other.to_string(),
    }
}

/// A column ready for [`Reader`]: a timestamp with a time zone loses the zone, which
/// Arrow can only print with a time zone database this build leaves out, and the zone is
/// written after each value instead. DuckDB without its ICU extension always answers in
/// UTC.
pub(super) struct Prepared {
    array: ArrayRef,
    zone: Option<String>,
}

pub(super) fn prepare(array: &ArrayRef) -> Prepared {
    let DataType::Timestamp(unit, Some(zone)) = array.data_type() else {
        return Prepared {
            array: array.clone(),
            zone: None,
        };
    };
    let none: Option<String> = None;
    let plain: ArrayRef = match unit {
        TimeUnit::Second => Arc::new(
            array
                .as_primitive::<TimestampSecondType>()
                .clone()
                .with_timezone_opt(none),
        ),
        TimeUnit::Millisecond => Arc::new(
            array
                .as_primitive::<TimestampMillisecondType>()
                .clone()
                .with_timezone_opt(none),
        ),
        TimeUnit::Microsecond => Arc::new(
            array
                .as_primitive::<TimestampMicrosecondType>()
                .clone()
                .with_timezone_opt(none),
        ),
        TimeUnit::Nanosecond => Arc::new(
            array
                .as_primitive::<TimestampNanosecondType>()
                .clone()
                .with_timezone_opt(none),
        ),
    };
    let zone = match zone.as_ref() {
        "UTC" | "Etc/UTC" | "+00:00" | "Z" => "+00".to_string(),
        other => format!(" {other}"),
    };
    Prepared {
        array: plain,
        zone: Some(zone),
    }
}

/// Reads cells out of one Arrow column.
pub(super) struct Reader<'a> {
    array: &'a ArrayRef,
    /// Prints the types kept as text. Made once per column and batch, not per cell.
    formatter: Option<ArrayFormatter<'a>>,
    zone: Option<&'a str>,
}

impl<'a> Reader<'a> {
    pub(super) fn new(prepared: &'a Prepared, options: &'a FormatOptions<'a>) -> Self {
        let array = &prepared.array;
        let formatter = needs_formatter(array.data_type())
            .then(|| ArrayFormatter::try_new(array.as_ref(), options).ok())
            .flatten();
        Self {
            array,
            formatter,
            zone: prepared.zone.as_deref(),
        }
    }

    pub(super) fn value(&self, row: usize) -> Value {
        if self.array.is_null(row) {
            return Value::Null;
        }
        if let Some(infinite) = infinity(self.array.as_ref(), row) {
            return Value::text(infinite);
        }
        if let Some(formatter) = &self.formatter {
            let mut text = formatter.value(row).to_string();
            if text.starts_with("ERROR") {
                text = "(out of range)".to_string();
            } else if let Some(zone) = self.zone {
                text.push_str(zone);
            }
            return Value::Text(text.into());
        }
        scalar(self.array.as_ref(), row, &FORMAT)
            .unwrap_or_else(|| Value::Json(json(self.array.as_ref(), row).into()))
    }
}

/// DuckDB's `infinity` and `-infinity` dates and timestamps, which are the largest and
/// smallest values of their storage and no calendar can print.
fn infinity(array: &dyn Array, row: usize) -> Option<&'static str> {
    let raw = match array.data_type() {
        DataType::Date32 => i64::from(array.as_primitive::<Date32Type>().value(row)),
        DataType::Timestamp(TimeUnit::Second, _) => {
            array.as_primitive::<TimestampSecondType>().value(row)
        }
        DataType::Timestamp(TimeUnit::Millisecond, _) => {
            array.as_primitive::<TimestampMillisecondType>().value(row)
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            array.as_primitive::<TimestampMicrosecondType>().value(row)
        }
        DataType::Timestamp(TimeUnit::Nanosecond, _) => {
            array.as_primitive::<TimestampNanosecondType>().value(row)
        }
        _ => return None,
    };
    let (high, low) = match array.data_type() {
        DataType::Date32 => (i64::from(i32::MAX), -i64::from(i32::MAX)),
        _ => (i64::MAX, -i64::MAX),
    };
    if raw == high {
        Some("infinity")
    } else if raw == low {
        Some("-infinity")
    } else {
        None
    }
}

static FORMAT: std::sync::LazyLock<FormatOptions<'static>> =
    std::sync::LazyLock::new(format_options);

/// The options readers share.
pub(super) fn options() -> &'static FormatOptions<'static> {
    &FORMAT
}

/// Types printed as text, as opposed to read as numbers, text, bytes or JSON.
fn needs_formatter(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Decimal32(..)
            | DataType::Decimal64(..)
            | DataType::Decimal128(..)
            | DataType::Decimal256(..)
            | DataType::Date32
            | DataType::Date64
            | DataType::Time32(_)
            | DataType::Time64(_)
            | DataType::Timestamp(..)
            | DataType::Interval(_)
            | DataType::Duration(_)
            | DataType::Dictionary(..)
    )
}

/// A cell that is not nested, or `None` for lists, structs and maps.
fn scalar(array: &dyn Array, row: usize, options: &FormatOptions<'_>) -> Option<Value> {
    if array.is_null(row) {
        return Some(Value::Null);
    }
    let any = array.as_any();
    let value = match array.data_type() {
        DataType::Boolean => Value::Bool(any.downcast_ref::<BooleanArray>()?.value(row)),
        DataType::Int8 => Value::Int(i64::from(array.as_primitive::<Int8Type>().value(row))),
        DataType::Int16 => Value::Int(i64::from(array.as_primitive::<Int16Type>().value(row))),
        DataType::Int32 => Value::Int(i64::from(array.as_primitive::<Int32Type>().value(row))),
        DataType::Int64 => Value::Int(array.as_primitive::<Int64Type>().value(row)),
        DataType::UInt8 => Value::Int(i64::from(array.as_primitive::<UInt8Type>().value(row))),
        DataType::UInt16 => Value::Int(i64::from(array.as_primitive::<UInt16Type>().value(row))),
        DataType::UInt32 => Value::Int(i64::from(array.as_primitive::<UInt32Type>().value(row))),
        DataType::UInt64 => Value::Text(
            array
                .as_primitive::<UInt64Type>()
                .value(row)
                .to_string()
                .into(),
        ),
        DataType::Float16 => Value::Float(f64::from(
            array.as_primitive::<Float16Type>().value(row).to_f32(),
        )),
        DataType::Float32 => {
            Value::Float(f64::from(array.as_primitive::<Float32Type>().value(row)))
        }
        DataType::Float64 => Value::Float(array.as_primitive::<Float64Type>().value(row)),
        DataType::Utf8 => Value::Text(any.downcast_ref::<StringArray>()?.value(row).into()),
        DataType::LargeUtf8 => {
            Value::Text(any.downcast_ref::<LargeStringArray>()?.value(row).into())
        }
        DataType::Utf8View => Value::Text(any.downcast_ref::<StringViewArray>()?.value(row).into()),
        DataType::Binary => Value::Bytes(any.downcast_ref::<BinaryArray>()?.value(row).into()),
        DataType::LargeBinary => {
            Value::Bytes(any.downcast_ref::<LargeBinaryArray>()?.value(row).into())
        }
        DataType::BinaryView => {
            Value::Bytes(any.downcast_ref::<BinaryViewArray>()?.value(row).into())
        }
        DataType::FixedSizeBinary(_) => Value::Bytes(
            any.downcast_ref::<FixedSizeBinaryArray>()?
                .value(row)
                .into(),
        ),
        DataType::Null => Value::Null,
        data_type if needs_formatter(data_type) => {
            let formatter = ArrayFormatter::try_new(array, options).ok()?;
            Value::Text(formatter.value(row).to_string().into())
        }
        DataType::List(_)
        | DataType::LargeList(_)
        | DataType::ListView(_)
        | DataType::LargeListView(_)
        | DataType::FixedSizeList(..)
        | DataType::Struct(_)
        | DataType::Map(..)
        | DataType::Union(..) => return None,
        _ => {
            let formatter = ArrayFormatter::try_new(array, options).ok()?;
            Value::Text(formatter.value(row).to_string().into())
        }
    };
    Some(value)
}

/// A nested cell as compact JSON.
fn json(array: &dyn Array, row: usize) -> String {
    let mut out = String::new();
    push_json(&mut out, array, row);
    out
}

fn push_json(out: &mut String, array: &dyn Array, row: usize) {
    if array.is_null(row) {
        out.push_str("null");
        return;
    }
    match array.data_type() {
        DataType::List(_) => push_list(out, &array.as_list::<i32>().value(row)),
        DataType::LargeList(_) => push_list(out, &array.as_list::<i64>().value(row)),
        DataType::FixedSizeList(..) => push_list(out, &array.as_fixed_size_list().value(row)),
        DataType::Struct(fields) => {
            let array = array.as_struct();
            out.push('{');
            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_string(out, field.name());
                out.push(':');
                push_json(out, array.column(i).as_ref(), row);
            }
            out.push('}');
        }
        DataType::Map(..) => {
            let map = array.as_map();
            let entries = map.value(row);
            let (keys, values) = (entries.column(0), entries.column(1));
            out.push('{');
            for i in 0..entries.len() {
                if i > 0 {
                    out.push(',');
                }
                // JSON keys are strings, so every key is written as text.
                let key = match scalar(keys.as_ref(), i, &FORMAT) {
                    Some(Value::Text(s)) => s.into_string(),
                    Some(other) => other.to_string(),
                    None => json(keys.as_ref(), i),
                };
                push_json_string(out, &key);
                out.push(':');
                push_json(out, values.as_ref(), i);
            }
            out.push('}');
        }
        _ => match scalar(array, row, &FORMAT) {
            Some(Value::Null) => out.push_str("null"),
            Some(Value::Bool(b)) => out.push_str(if b { "true" } else { "false" }),
            Some(Value::Int(i)) => out.push_str(&i.to_string()),
            Some(Value::Float(f)) if f.is_finite() => out.push_str(&f.to_string()),
            Some(Value::Float(f)) => push_json_string(out, &util::float_text(f)),
            Some(Value::Bytes(b)) => {
                let mut hex = String::from("\\x");
                util::push_hex(&mut hex, &b);
                push_json_string(out, &hex);
            }
            Some(Value::Json(s)) => out.push_str(&s),
            Some(Value::Text(s)) => push_json_string(out, &s),
            // A union or another type with no JSON form of its own: as Arrow prints it.
            None => match ArrayFormatter::try_new(array, &FORMAT) {
                Ok(formatter) => push_json_string(out, &formatter.value(row).to_string()),
                Err(_) => out.push_str("null"),
            },
        },
    }
}

fn push_list(out: &mut String, items: &ArrayRef) {
    out.push('[');
    for i in 0..items.len() {
        if i > 0 {
            out.push(',');
        }
        push_json(out, items.as_ref(), i);
    }
    out.push(']');
}

fn push_json_string(out: &mut String, text: &str) {
    match serde_json::to_string(text) {
        Ok(quoted) => out.push_str(&quoted),
        Err(_) => out.push_str("\"\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_types_the_duckdb_way() {
        assert_eq!(type_name(&DataType::Int64), "BIGINT");
        assert_eq!(type_name(&DataType::Utf8), "VARCHAR");
        assert_eq!(type_name(&DataType::Decimal128(18, 3)), "DECIMAL(18,3)");
        assert_eq!(kind(&DataType::UInt64), ValueKind::Decimal);
        assert_eq!(kind(&DataType::Date32), ValueKind::Date);
    }
}
