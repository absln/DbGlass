//! Dialect helpers for DuckDB: identifier/literal quoting, filter and order generation,
//! and decoding DuckDB's `ValueRef` into engine-agnostic `CellValue`s.

use chrono::{Duration, NaiveDate, NaiveTime};
use dbglass_core::{
    CellValue, FilterCondition, FilterConjunction, FilterNode, FilterOperator, PageRequest,
};
use duckdb::types::{TimeUnit, Value, ValueRef};

/// Quote a DuckDB identifier with double quotes, doubling embedded quotes.
pub(super) fn quote_identifier(identifier: &str) -> String {
    let mut quoted = String::with_capacity(identifier.len() + 2);
    quoted.push('"');
    for ch in identifier.chars() {
        if ch == '"' {
            quoted.push('"');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Quote a SQL string literal, doubling embedded single quotes.
pub(super) fn quote_literal(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push('\'');
        }
        quoted.push(ch);
    }
    quoted.push('\'');
    quoted
}

/// Render a `CellValue` as a DuckDB SQL literal.
pub(super) fn render_literal(value: &CellValue) -> String {
    match value {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bool(v) => if *v { "TRUE" } else { "FALSE" }.to_string(),
        CellValue::Int(v) => v.to_string(),
        CellValue::Uint(v) => v.to_string(),
        CellValue::Float(v) => {
            if v.is_finite() {
                v.to_string()
            } else {
                "NULL".to_string()
            }
        }
        CellValue::Text(v) => quote_literal(v),
        CellValue::Bytes(v) => format!("'\\x{}'::BLOB", hex(v)),
        CellValue::Geometry { wkt, srid } => {
            let _ = srid;
            format!("ST_GeomFromText({})", quote_literal(wkt))
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `ORDER BY` clause for the grid's sort columns.
pub(super) fn order_clause(page: &PageRequest) -> String {
    if page.order_by.is_empty() {
        return String::new();
    }
    let terms = page
        .order_by
        .iter()
        .map(|sort| {
            format!(
                "{} {}",
                quote_identifier(&sort.column),
                if sort.descending { "DESC" } else { "ASC" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(" ORDER BY {terms}")
}

/// `WHERE` clause plus its `?`-bound values for the grid's tree filter.
pub(super) fn filter_clause(filter: &[FilterNode]) -> (String, Vec<String>) {
    let mut binds = Vec::new();
    match filter_fragment(filter, &mut binds) {
        Some(expression) => (format!(" WHERE {expression}"), binds),
        None => (String::new(), Vec::new()),
    }
}

fn filter_fragment(filter: &[FilterNode], binds: &mut Vec<String>) -> Option<String> {
    let mut clauses: Vec<String> = Vec::new();
    for node in filter {
        let piece = match node {
            FilterNode::Condition(condition) => condition_piece(condition, binds),
            FilterNode::Group(group) => {
                if !group.enabled {
                    None
                } else {
                    filter_fragment(&group.children, binds).map(|inner| format!("({inner})"))
                }
            }
        };
        let Some(piece) = piece else { continue };
        if clauses.is_empty() {
            clauses.push(piece);
        } else {
            let conjunction = match node.conjunction() {
                FilterConjunction::And => "AND",
                FilterConjunction::Or => "OR",
            };
            clauses.push(format!("{conjunction} {piece}"));
        }
    }
    (!clauses.is_empty()).then(|| clauses.join(" "))
}

fn condition_piece(condition: &FilterCondition, binds: &mut Vec<String>) -> Option<String> {
    if !condition.enabled || condition.column.is_empty() {
        return None;
    }
    let operator = condition.operator;
    if operator.needs_value() && condition.value.is_empty() {
        return None;
    }
    if operator.needs_second_value() && condition.value2.is_empty() {
        return None;
    }

    let column = quote_identifier(&condition.column);
    let piece = match operator {
        FilterOperator::Equal => {
            binds.push(condition.value.clone());
            format!("{column} = ?")
        }
        FilterOperator::NotEqual => {
            binds.push(condition.value.clone());
            format!("{column} <> ?")
        }
        FilterOperator::LessThan => {
            binds.push(condition.value.clone());
            format!("{column} < ?")
        }
        FilterOperator::LessOrEqual => {
            binds.push(condition.value.clone());
            format!("{column} <= ?")
        }
        FilterOperator::GreaterThan => {
            binds.push(condition.value.clone());
            format!("{column} > ?")
        }
        FilterOperator::GreaterOrEqual => {
            binds.push(condition.value.clone());
            format!("{column} >= ?")
        }
        FilterOperator::Contains => {
            binds.push(format!("%{}%", condition.value));
            format!("{column} LIKE ?")
        }
        FilterOperator::NotContains => {
            binds.push(format!("%{}%", condition.value));
            format!("{column} NOT LIKE ?")
        }
        FilterOperator::StartsWith => {
            binds.push(format!("{}%", condition.value));
            format!("{column} LIKE ?")
        }
        FilterOperator::NotStartsWith => {
            binds.push(format!("{}%", condition.value));
            format!("{column} NOT LIKE ?")
        }
        FilterOperator::EndsWith => {
            binds.push(format!("%{}", condition.value));
            format!("{column} LIKE ?")
        }
        FilterOperator::NotEndsWith => {
            binds.push(format!("%{}", condition.value));
            format!("{column} NOT LIKE ?")
        }
        FilterOperator::IsNull => format!("{column} IS NULL"),
        FilterOperator::IsNotNull => format!("{column} IS NOT NULL"),
        FilterOperator::IsEmpty => format!("({column} IS NULL OR {column} = '')"),
        FilterOperator::IsNotEmpty => format!("({column} IS NOT NULL AND {column} <> '')"),
        FilterOperator::Between => {
            binds.push(condition.value.clone());
            binds.push(condition.value2.clone());
            format!("{column} BETWEEN ? AND ?")
        }
        FilterOperator::NotBetween => {
            binds.push(condition.value.clone());
            binds.push(condition.value2.clone());
            format!("{column} NOT BETWEEN ? AND ?")
        }
        FilterOperator::InList => {
            let values = condition.list_values();
            if values.is_empty() {
                return None;
            }
            let placeholders = vec!["?"; values.len()].join(", ");
            binds.extend(values);
            format!("{column} IN ({placeholders})")
        }
        FilterOperator::NotInList => {
            let values = condition.list_values();
            if values.is_empty() {
                return None;
            }
            let placeholders = vec!["?"; values.len()].join(", ");
            binds.extend(values);
            format!("{column} NOT IN ({placeholders})")
        }
    };
    Some(piece)
}

/// Decode one DuckDB result value into DbGlass's portable cell model.
///
/// Scalar types map directly; DECIMAL, temporal and nested types (LIST/STRUCT/MAP/ARRAY/UNION)
/// render as text so nothing is silently lost in the grid.
pub(super) fn decode_cell(value: ValueRef<'_>) -> CellValue {
    match value {
        ValueRef::Null => CellValue::Null,
        ValueRef::Boolean(v) => CellValue::Bool(v),
        ValueRef::TinyInt(v) => CellValue::Int(i64::from(v)),
        ValueRef::SmallInt(v) => CellValue::Int(i64::from(v)),
        ValueRef::Int(v) => CellValue::Int(i64::from(v)),
        ValueRef::BigInt(v) => CellValue::Int(v),
        ValueRef::UTinyInt(v) => CellValue::Int(i64::from(v)),
        ValueRef::USmallInt(v) => CellValue::Int(i64::from(v)),
        ValueRef::UInt(v) => CellValue::Int(i64::from(v)),
        ValueRef::UBigInt(v) => CellValue::Uint(v),
        ValueRef::HugeInt(v) => CellValue::Text(v.to_string()),
        ValueRef::UHugeInt(v) => CellValue::Text(v.to_string()),
        ValueRef::Float(v) => CellValue::Float(f64::from(v)),
        ValueRef::Double(v) => CellValue::Float(v),
        ValueRef::Decimal(v) => CellValue::Text(v.to_string()),
        ValueRef::Text(v) => CellValue::Text(String::from_utf8_lossy(v).into_owned()),
        ValueRef::Blob(v) | ValueRef::Geometry(v) => CellValue::Bytes(v.to_vec()),
        ValueRef::Date32(days) => CellValue::Text(
            NaiveDate::from_ymd_opt(1970, 1, 1)
                .and_then(|epoch| epoch.checked_add_signed(Duration::days(i64::from(days))))
                .map(|date| date.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| days.to_string()),
        ),
        ValueRef::Timestamp(unit, raw) => CellValue::Text(format_timestamp(unit, raw)),
        ValueRef::Time64(unit, raw) => CellValue::Text(format_time(unit, raw)),
        ValueRef::Interval {
            months,
            days,
            nanos,
        } => CellValue::Text(format!("{months} months {days} days {nanos} ns")),
        ValueRef::List(..)
        | ValueRef::Enum(..)
        | ValueRef::Struct(..)
        | ValueRef::Array(..)
        | ValueRef::Map(..)
        | ValueRef::Union(..) => {
            let owned = value.to_owned();
            CellValue::Text(
                serde_json::to_string(&value_to_json(&owned))
                    .unwrap_or_else(|_| format!("{owned:?}")),
            )
        }
        _ => CellValue::Text(format!("{value:?}")),
    }
}

fn format_timestamp(unit: TimeUnit, raw: i64) -> String {
    let nanos = match unit {
        TimeUnit::Second => raw.saturating_mul(1_000_000_000),
        TimeUnit::Millisecond => raw.saturating_mul(1_000_000),
        TimeUnit::Microsecond => raw.saturating_mul(1_000),
        TimeUnit::Nanosecond => raw,
    };
    let secs = nanos.div_euclid(1_000_000_000);
    let sub = nanos.rem_euclid(1_000_000_000);
    let Some(datetime) = chrono::DateTime::from_timestamp(secs, sub as u32) else {
        return raw.to_string();
    };
    let formatted = datetime
        .naive_utc()
        .format("%Y-%m-%d %H:%M:%S%.f")
        .to_string();
    // Trim trailing zeros from the fractional part while keeping at least whole seconds.
    if let Some((head, frac)) = formatted.split_once('.') {
        let trimmed = frac.trim_end_matches('0');
        if trimmed.is_empty() {
            head.to_string()
        } else {
            format!("{head}.{trimmed}")
        }
    } else {
        formatted
    }
}

fn format_time(unit: TimeUnit, raw: i64) -> String {
    let nanos = match unit {
        TimeUnit::Second => raw.saturating_mul(1_000_000_000),
        TimeUnit::Millisecond => raw.saturating_mul(1_000_000),
        TimeUnit::Microsecond => raw.saturating_mul(1_000),
        TimeUnit::Nanosecond => raw,
    };
    let secs = (nanos.div_euclid(1_000_000_000) % 86_400) as u32;
    let sub = nanos.rem_euclid(1_000_000_000) as u32;
    let Some(time) = NaiveTime::from_num_seconds_from_midnight_opt(secs, sub) else {
        return raw.to_string();
    };
    let formatted = time.format("%H:%M:%S%.f").to_string();
    if let Some((head, frac)) = formatted.split_once('.') {
        let trimmed = frac.trim_end_matches('0');
        if trimmed.is_empty() {
            head.to_string()
        } else {
            format!("{head}.{trimmed}")
        }
    } else {
        formatted
    }
}

fn value_to_json(value: &Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        Value::Null => J::Null,
        Value::Boolean(v) => J::Bool(*v),
        Value::TinyInt(v) => J::from(i64::from(*v)),
        Value::SmallInt(v) => J::from(i64::from(*v)),
        Value::Int(v) => J::from(i64::from(*v)),
        Value::BigInt(v) => J::from(*v),
        Value::UTinyInt(v) => J::from(i64::from(*v)),
        Value::USmallInt(v) => J::from(i64::from(*v)),
        Value::UInt(v) => J::from(i64::from(*v)),
        Value::UBigInt(v) => J::from(*v),
        Value::HugeInt(v) => J::from(v.to_string()),
        Value::UHugeInt(v) => J::from(v.to_string()),
        Value::Float(v) => J::from(f64::from(*v)),
        Value::Double(v) => J::from(*v),
        Value::Decimal(v) => J::from(v.to_string()),
        Value::Timestamp(unit, raw) => J::from(format_timestamp(*unit, *raw)),
        Value::Date32(days) => J::from(days.to_string()),
        Value::Time64(unit, raw) => J::from(format_time(*unit, *raw)),
        Value::Interval {
            months,
            days,
            nanos,
        } => J::from(format!("{months} months {days} days {nanos} ns")),
        Value::Text(v) => J::from(v.clone()),
        Value::Blob(v) | Value::Geometry(v) => J::from(hex(v)),
        Value::Enum(v) => J::from(v.clone()),
        Value::List(items) | Value::Array(items) => {
            J::Array(items.iter().map(value_to_json).collect())
        }
        Value::Struct(fields) => {
            let mut map = serde_json::Map::new();
            for (name, value) in fields.iter() {
                map.insert(name.clone(), value_to_json(value));
            }
            J::Object(map)
        }
        Value::Map(entries) => {
            let mut map = serde_json::Map::new();
            for (key, value) in entries.iter() {
                let key = match key {
                    Value::Text(text) => text.clone(),
                    other => value_to_json(other).to_string(),
                };
                map.insert(key, value_to_json(value));
            }
            J::Object(map)
        }
        Value::Union(inner) => value_to_json(inner),
        _ => serde_json::Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_and_literals_double_embedded_quotes() {
        assert_eq!(quote_identifier(r#"a"b"#), r#""a""b""#);
        assert_eq!(quote_literal("O'Brien"), "'O''Brien'");
        assert_eq!(render_literal(&CellValue::Int(7)), "7");
        assert_eq!(render_literal(&CellValue::Text("x".into())), "'x'");
    }

    #[test]
    fn filters_bind_values_in_order() {
        use dbglass_core::{FilterCondition, FilterConjunction, FilterOperator};
        let nodes = vec![FilterNode::Condition(FilterCondition {
            column: "name".into(),
            operator: FilterOperator::Contains,
            value: "ali".into(),
            value2: String::new(),
            conjunction: FilterConjunction::And,
            enabled: true,
        })];
        let (sql, binds) = filter_clause(&nodes);
        assert_eq!(sql, r#" WHERE "name" LIKE ?"#);
        assert_eq!(binds, vec!["%ali%"]);
    }
}
