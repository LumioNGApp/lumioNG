//! SQL dump formatting for streaming collection export -- a Rust port of `domain/exporter.ts`'s `toSql`. Column discovery
//! and type flags are combined into one accumulator pass since a Mongo cursor can only be walked once.
use crate::bson_json::describe_bson;
use mongodb::bson::{Bson, Document};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

/// How identifiers and strings are quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqlDialect {
    /// `"name"`: PostgreSQL, SQLite, SQL Server.
    #[default]
    Ansi,
    /// Backticks, and backslashes escaped: MySQL, MariaDB.
    MySql,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlColType {
    Integer,
    Real,
    /// Decimal128 seen: a double would round it.
    Decimal,
    Boolean,
    Text,
}

impl SqlColType {
    /// INTEGER and REAL are 32-bit on most servers; MySQL's TEXT stops at 64 KB.
    fn as_sql(self, dialect: SqlDialect) -> &'static str {
        match self {
            SqlColType::Real if dialect == SqlDialect::MySql => "DOUBLE",
            SqlColType::Text if dialect == SqlDialect::MySql => "LONGTEXT",
            SqlColType::Decimal if dialect == SqlDialect::MySql => "DECIMAL(65,30)",
            SqlColType::Integer => "BIGINT",
            SqlColType::Real => "DOUBLE PRECISION",
            SqlColType::Decimal => "NUMERIC",
            SqlColType::Boolean => "BOOLEAN",
            SqlColType::Text => "TEXT",
        }
    }
}

#[derive(Default, Clone, Copy)]
struct TypeFlags {
    number: bool,
    bool_: bool,
    other: bool,
    float: bool,
    decimal: bool,
}

impl TypeFlags {
    /// Any non-number/bool value, or a column mixing numbers and booleans, is TEXT; else bool wins over number; a decimal wins over a double, a double over an integer.
    fn finalize(self) -> SqlColType {
        if self.other || (self.number && self.bool_) {
            SqlColType::Text
        } else if self.bool_ {
            SqlColType::Boolean
        } else if self.number {
            if self.decimal { SqlColType::Decimal } else if self.float { SqlColType::Real } else { SqlColType::Integer }
        } else {
            SqlColType::Text
        }
    }
}

/// Tracks top-level field names (order + type flags) across a stream of documents.
#[derive(Default)]
pub struct SqlSchemaAccumulator {
    seen: HashSet<String>,
    order: Vec<String>,
    flags: HashMap<String, TypeFlags>,
}

impl SqlSchemaAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, doc: &Document) {
        for (k, v) in doc.iter() {
            if self.seen.insert(k.clone()) {
                self.order.push(k.clone());
            }
            if matches!(v, Bson::Null) {
                continue;
            }
            let f = self.flags.entry(k.clone()).or_default();
            match v {
                Bson::Boolean(_) => f.bool_ = true,
                Bson::Int32(_) | Bson::Int64(_) => f.number = true,
                Bson::Double(_) => {
                    f.number = true;
                    f.float = true;
                }
                Bson::Decimal128(_) => {
                    f.number = true;
                    f.decimal = true;
                }
                _ => f.other = true,
            }
        }
    }

    /// Finalizes into the column list (`_id` promoted to front) and each column's `SqlColType`.
    pub fn finish(self) -> (Vec<String>, HashMap<String, SqlColType>) {
        let mut order = self.order;
        if let Some(idx) = order.iter().position(|p| p == "_id") {
            if idx > 0 {
                let id = order.remove(idx);
                order.insert(0, id);
            }
        }
        let types = self.flags.into_iter().map(|(k, f)| (k, f.finalize())).collect();
        (order, types)
    }
}

/// Quotes a SQL identifier (table/column name) -- port of `quoteIdent`.
pub fn quote_ident(name: &str, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Ansi => format!("\"{}\"", name.replace('"', "\"\"")),
        SqlDialect::MySql => format!("`{}`", name.replace('`', "``")),
    }
}

/// Escapes a single-quoted SQL string literal's body -- port of `escapeSqlString`; MySQL also reads `\` as an escape.
pub fn escape_sql_string(s: &str, dialect: SqlDialect) -> String {
    let s = s.replace('\'', "''");
    match dialect {
        SqlDialect::Ansi => s,
        SqlDialect::MySql => s.replace('\\', "\\\\"),
    }
}

/// A decimal number written without an exponent (`1E-8` → `0.00000001`); `None` for NaN and infinity.
fn plain_decimal(s: &str) -> Option<String> {
    let (sign, body) = s.strip_prefix('-').map_or(("", s), |b| ("-", b));
    let (mantissa, exp) = match body.split_once(['E', 'e']) {
        Some((m, e)) => (m, e.parse::<i64>().ok()?),
        None => (body, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = format!("{int}{frac}");
    let point = int.len() as i64 + exp;
    let len = digits.len() as i64;
    Some(if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat(point.unsigned_abs() as usize))
    } else if point >= len {
        format!("{sign}{digits}{}", "0".repeat((point - len) as usize))
    } else {
        let (a, b) = digits.split_at(point as usize);
        format!("{sign}{a}.{b}")
    })
}

/// Formats a finite f64 the way JS's `String(number)` would for typical magnitudes; `-0.0` is normalized to `"0"`.
fn format_js_double(f: f64) -> String {
    if f == 0.0 {
        "0".to_string()
    } else {
        format!("{f}")
    }
}

/// SQL literal for one cell: `None`/`Null` -> `NULL`; bool -> `TRUE`/`FALSE`; finite double -> JS-`String()`-formatted;
/// int/long/decimal -> exact digits, `NULL` for NaN and infinity; everything else -> quoted, escaped text.
pub fn sql_literal(v: Option<&Bson>, dialect: SqlDialect) -> String {
    match v {
        None | Some(Bson::Null) => "NULL".to_string(),
        Some(Bson::Boolean(b)) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Some(Bson::Double(f)) => {
            if f.is_finite() { format_js_double(*f) } else { "NULL".to_string() }
        }
        Some(b @ (Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_))) => {
            let (_, display) = describe_bson(b);
            plain_decimal(&display).unwrap_or_else(|| "NULL".to_string())
        }
        Some(b) => {
            let (_, display) = describe_bson(b);
            format!("'{}'", escape_sql_string(&display, dialect))
        }
    }
}

/// Writes `CREATE TABLE ... (...);` plus the blank-line separator before the INSERT section.
pub fn write_create_table<W: Write>(
    w: &mut W,
    table: &str,
    columns: &[String],
    types: &HashMap<String, SqlColType>,
    dialect: SqlDialect,
) -> io::Result<()> {
    let table_q = quote_ident(table, dialect);
    let create_cols = columns
        .iter()
        .map(|c| {
            let ty = types.get(c).copied().unwrap_or(SqlColType::Text).as_sql(dialect);
            format!("  {} {ty}", quote_ident(c, dialect))
        })
        .collect::<Vec<_>>()
        .join(",\n");
    write!(w, "CREATE TABLE {table_q} (\n{create_cols}\n);\n\n")
}

/// Writes one `INSERT INTO ... VALUES (...);` line, preceded by `\n` unless `first`; a `columns` entry missing from `doc` renders as `NULL`.
pub fn write_insert<W: Write>(
    w: &mut W,
    table: &str,
    columns: &[String],
    doc: &Document,
    first: bool,
    dialect: SqlDialect,
) -> io::Result<()> {
    if !first {
        w.write_all(b"\n")?;
    }
    let table_q = quote_ident(table, dialect);
    let col_list = columns.iter().map(|c| quote_ident(c, dialect)).collect::<Vec<_>>().join(", ");
    let values = columns.iter().map(|c| sql_literal(doc.get(c), dialect)).collect::<Vec<_>>().join(", ");
    write!(w, "INSERT INTO {table_q} ({col_list}) VALUES ({values});")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::doc;

    #[test]
    fn quote_ident_wraps_and_escapes_inner_quotes() {
        assert_eq!(quote_ident("users", SqlDialect::Ansi), "\"users\"");
        assert_eq!(quote_ident("a\"b", SqlDialect::Ansi), "\"a\"\"b\"");
    }

    #[test]
    fn escape_sql_string_doubles_embedded_single_quotes() {
        assert_eq!(escape_sql_string("O'Brien", SqlDialect::Ansi), "O''Brien");
        assert_eq!(escape_sql_string("hello", SqlDialect::Ansi), "hello");
    }

    #[test]
    fn sql_literal_null_and_missing() {
        assert_eq!(sql_literal(None, SqlDialect::Ansi), "NULL");
        assert_eq!(sql_literal(Some(&Bson::Null), SqlDialect::Ansi), "NULL");
    }

    #[test]
    fn sql_literal_boolean() {
        assert_eq!(sql_literal(Some(&Bson::Boolean(true)), SqlDialect::Ansi), "TRUE");
        assert_eq!(sql_literal(Some(&Bson::Boolean(false)), SqlDialect::Ansi), "FALSE");
    }

    #[test]
    fn sql_literal_numeric_wrapper_is_bare_digits() {
        assert_eq!(sql_literal(Some(&Bson::Int32(5)), SqlDialect::Ansi), "5");
        assert_eq!(sql_literal(Some(&Bson::Double(3.14)), SqlDialect::Ansi), "3.14");
    }

    #[test]
    fn sql_literal_whole_number_double_has_no_trailing_dot_zero() {
        // Unlike describe_bson's canonical text (forces "2.0"), sql_literal drops the trailing ".0" (JS Number()/String() semantics).
        assert_eq!(sql_literal(Some(&Bson::Double(2.0)), SqlDialect::Ansi), "2");
    }

    #[test]
    fn sql_literal_non_finite_double_is_null() {
        assert_eq!(sql_literal(Some(&Bson::Double(f64::NAN)), SqlDialect::Ansi), "NULL");
        assert_eq!(sql_literal(Some(&Bson::Double(f64::INFINITY)), SqlDialect::Ansi), "NULL");
    }

    #[test]
    fn sql_literal_long_and_decimal_outside_safe_integer_range_keep_exact_digits() {
        assert_eq!(sql_literal(Some(&Bson::Int64(9_223_372_036_854_775_807)), SqlDialect::Ansi), "9223372036854775807");
        use mongodb::bson::Decimal128;
        use std::str::FromStr;
        let d = Decimal128::from_str("123456789012345678901234.5").unwrap();
        assert_eq!(sql_literal(Some(&Bson::Decimal128(d)), SqlDialect::Ansi), "123456789012345678901234.5");
    }

    #[test]
    fn sql_literal_string_is_quoted_and_escaped() {
        assert_eq!(sql_literal(Some(&Bson::String("O'Brien".into())), SqlDialect::Ansi), "'O''Brien'");
    }

    #[test]
    fn sql_literal_object_and_array_are_quoted_full_json_text() {
        assert_eq!(sql_literal(Some(&Bson::Document(doc! { "a": 1i32 })), SqlDialect::Ansi), "'{\"a\":{\"$numberInt\":\"1\"}}'");
        assert_eq!(sql_literal(Some(&Bson::Array(vec![Bson::Int32(1)])), SqlDialect::Ansi), "'[{\"$numberInt\":\"1\"}]'");
    }

    #[test]
    fn sql_schema_accumulator_orders_columns_with_id_promoted() {
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&doc! { "name": "x", "_id": "a" });
        let (columns, _) = acc.finish();
        assert_eq!(columns, vec!["_id", "name"]);
    }

    #[test]
    fn sql_schema_accumulator_mixed_number_and_non_number_is_text() {
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&doc! { "_id": 1i32, "v": 5i32 });
        acc.observe(&doc! { "_id": 2i32, "v": "x" });
        let (_, types) = acc.finish();
        assert_eq!(types["v"], SqlColType::Text);
    }

    #[test]
    fn sql_schema_accumulator_float_only_is_real_int_only_is_integer() {
        let mut floats = SqlSchemaAccumulator::new();
        floats.observe(&doc! { "_id": 1i32, "v": 1.5 });
        assert_eq!(floats.finish().1["v"], SqlColType::Real);

        let mut ints = SqlSchemaAccumulator::new();
        ints.observe(&doc! { "_id": 1i32, "v": 5i32 });
        assert_eq!(ints.finish().1["v"], SqlColType::Integer);
    }

    #[test]
    fn sql_schema_accumulator_bool_only_is_boolean_nulls_dont_count() {
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&doc! { "_id": 1i32, "v": true });
        acc.observe(&doc! { "_id": 2i32, "v": Bson::Null });
        assert_eq!(acc.finish().1["v"], SqlColType::Boolean);
    }

    #[test]
    fn sql_schema_accumulator_nested_object_stays_one_text_column_not_flattened() {
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&doc! { "_id": 1i32, "address": { "city": "Hanoi" }, "tags": ["a", "b"] });
        let (columns, types) = acc.finish();
        assert!(columns.contains(&"address".to_string()));
        assert!(!columns.iter().any(|c| c.contains("address.city")));
        assert_eq!(types["address"], SqlColType::Text);
        assert_eq!(types["tags"], SqlColType::Text);
    }

    // Golden byte-for-byte fixture, copied verbatim from `exporter.test.ts`'s "creates a table
    // with _id first and inserts one row per doc" case.
    #[test]
    #[allow(non_snake_case)] // name embeds `toSql` on purpose, for traceability to exporter.test.ts's fixture
    fn golden_sql_matches_toSql_fixture() {
        let doc1 = doc! { "_id": "a", "name": "Ada", "age": 30i32, "active": true };
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&doc1);
        let (columns, types) = acc.finish();
        assert_eq!(columns, vec!["_id", "name", "age", "active"]);

        let mut buf: Vec<u8> = Vec::new();
        write_create_table(&mut buf, "users", &columns, &types, SqlDialect::Ansi).unwrap();
        write_insert(&mut buf, "users", &columns, &doc1, true, SqlDialect::Ansi).unwrap();
        let expected = "CREATE TABLE \"users\" (\n  \"_id\" TEXT,\n  \"name\" TEXT,\n  \"age\" BIGINT,\n  \"active\" BOOLEAN\n);\n\nINSERT INTO \"users\" (\"_id\", \"name\", \"age\", \"active\") VALUES ('a', 'Ada', 30, TRUE);";
        assert_eq!(String::from_utf8(buf).unwrap(), expected);
    }

    #[test]
    fn write_insert_second_row_is_prefixed_by_a_single_newline() {
        let doc1 = doc! { "_id": 1i32 };
        let doc2 = doc! { "_id": 2i32 };
        let columns = vec!["_id".to_string()];
        let mut buf: Vec<u8> = Vec::new();
        write_insert(&mut buf, "t", &columns, &doc1, true, SqlDialect::Ansi).unwrap();
        write_insert(&mut buf, "t", &columns, &doc2, false, SqlDialect::Ansi).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "INSERT INTO \"t\" (\"_id\") VALUES (1);\nINSERT INTO \"t\" (\"_id\") VALUES (2);"
        );
    }

    #[test]
    fn write_insert_drops_a_field_not_in_the_fixed_column_list() {
        // Schema drift: pass 1 only saw "_id"; pass 2's document has an extra "name" field.
        let columns = vec!["_id".to_string()];
        let drifted = doc! { "_id": 1i32, "name": "x" };
        let mut buf: Vec<u8> = Vec::new();
        write_insert(&mut buf, "t", &columns, &drifted, true, SqlDialect::Ansi).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "INSERT INTO \"t\" (\"_id\") VALUES (1);");
    }

    #[test]
    fn write_insert_missing_column_in_this_doc_is_null() {
        let columns = vec!["_id".to_string(), "name".to_string()];
        let partial = doc! { "_id": 1i32 };
        let mut buf: Vec<u8> = Vec::new();
        write_insert(&mut buf, "t", &columns, &partial, true, SqlDialect::Ansi).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "INSERT INTO \"t\" (\"_id\", \"name\") VALUES (1, NULL);");
    }
}

#[cfg(test)]
mod decimal_tests {
    use super::*;

    #[test]
    fn decimals_keep_their_digits() {
        let lit = |s: &str| sql_literal(Some(&Bson::Decimal128(s.parse().unwrap())), SqlDialect::Ansi);
        for (text, sql) in [("1E-8", "0.00000001"), ("1E+3", "1000"), ("-1.5E-7", "-0.00000015"), ("123.45", "123.45"), ("-0.10", "-0.10"), ("NaN", "NULL"), ("Infinity", "NULL")] {
            assert_eq!(lit(text), sql, "{text}");
        }
        let mut acc = SqlSchemaAccumulator::new();
        acc.observe(&mongodb::bson::doc! { "v": Bson::Decimal128("1.1".parse().unwrap()), "w": 1.5, "n": 1i64 });
        let types = acc.finish().1;
        assert_eq!([types["v"], types["w"], types["n"]].map(|t| t.as_sql(SqlDialect::Ansi)), ["NUMERIC", "DOUBLE PRECISION", "BIGINT"]);
    }
}
