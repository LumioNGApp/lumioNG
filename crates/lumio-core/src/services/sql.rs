//! Import a generic SQL dump into one MongoDB collection per table: `sql_import_preview` lists tables; `sql_import_commit` streams and inserts.
use crate::services::import_export::{insert_batch, InsertMode, Tally};
use crate::error::AppError;
use crate::sql_import::{
    insert_problem, insert_table_ident, insert_values_rows, is_mysql_dump, read_statement, resolve_insert_columns,
    resolve_target_collection, row_to_document, DumpStatement, SqlSchemaAccumulator, TableSchema,
};
use crate::sql_stream::SqlStatementReader;
use crate::state::AppState;
use crate::text_file::open_text;
use crate::value_infer::InferOptions;
use mongodb::bson::Document;
use sqlparser::ast::Statement;
use std::collections::HashMap;
use std::io::BufReader;
use std::sync::atomic::Ordering;
use crate::core::{State, Channel};
use tokio::sync::mpsc;

/// The statements of a dump file, its SQL flavour told from the first 64 KB.
struct Dump {
    scanner: SqlStatementReader<BufReader<std::fs::File>>,
    mysql: bool,
}

impl Dump {
    fn open(path: &str) -> Result<Dump, AppError> {
        use std::io::Read;
        let mut head = Vec::new();
        open_text(path)?.take(64 * 1024).read_to_end(&mut head).map_err(AppError::io)?;
        let mysql = is_mysql_dump(&head);
        Ok(Dump { scanner: SqlStatementReader::new(open_text(path)?).mysql(mysql), mysql })
    }

    fn next(&mut self) -> Result<Option<DumpStatement>, AppError> {
        let text = self.scanner.next_statement().map_err(AppError::Parse)?;
        Ok(text.map(|t| read_statement(&t, self.scanner.lossy, self.mysql)))
    }
}

/// The tables and the columns of each.
type DumpSchema = (Vec<TableSchema>, HashMap<String, Vec<String>>);

/// Scans the whole file for its tables, their columns and row counts.
fn scan_schema(path: &str, sample_types: bool) -> Result<DumpSchema, AppError> {
    let mut acc = SqlSchemaAccumulator::new(sample_types, InferOptions { parse_json_like: true, infer_scalars: true });
    let mut dump = Dump::open(path)?;
    while let Some(stmt) = dump.next()? {
        acc.add(&stmt);
    }
    Ok(acc.finish())
}

/// What the scanning thread hands to the import.
enum SqlItem {
    Rows(String, Vec<Document>),
    /// A statement or row of this table that could not be read, and why.
    Unreadable(String, String),
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlColumnPreview {
    pub name: String,
    pub inferred_type: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlTablePreview {
    pub table: String,
    pub columns: Vec<SqlColumnPreview>,
    pub row_count: u64,
    /// Statements with rows for this table that cannot be read (they count as failed on import).
    pub unreadable: u64,
}
pub async fn sql_import_preview(path: String) -> Result<Vec<SqlTablePreview>, AppError> {
    tokio::task::spawn_blocking(move || -> Result<_, AppError> {
        let (schemas, _) = scan_schema(&path, true)?;
        let previews = schemas
            .into_iter()
            .map(|t| {
                let columns = t
                    .columns
                    .into_iter()
                    .zip(t.column_types)
                    .map(|(name, inferred_type)| SqlColumnPreview { name, inferred_type })
                    .collect();
                SqlTablePreview { table: t.name, columns, row_count: t.row_count, unreadable: t.unreadable }
            })
            .collect();
        Ok(previews)
    })
    .await
    .map_err(AppError::io)?
}

#[derive(serde::Serialize, Clone)]
pub struct SqlImportProgress {
    pub table: String,
    pub done: u64,
    pub total: u64,
}

#[derive(serde::Serialize)]
pub struct SqlImportTableResult {
    pub table: String,
    pub inserted: u64,
    pub failed: u64,
    pub errors: Vec<String>,
}

/// `cancelled` marks a partial result from a user-requested stop, not a full completion.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlImportCommitResult {
    pub tables: Vec<SqlImportTableResult>,
    pub cancelled: bool,
}

const SQL_IMPORT_BATCH: usize = 1000;

/// Rows buffered across *all* tables before every non-empty buffer is flushed. A dump with hundreds
/// of small tables never reaches `SQL_IMPORT_BATCH` on any single table, so without this cap the
/// whole dump would sit in memory until EOF.
const SQL_IMPORT_MAX_BUFFERED_ROWS: usize = 5000;

/// Streams the SQL file, buffering each table's rows across statements and flushing at `SQL_IMPORT_BATCH`
/// per table or `SQL_IMPORT_MAX_BUFFERED_ROWS` in total.
fn spawn_sql_producer(
    path: String,
    tables: Vec<String>,
    columns_by_table: HashMap<String, Vec<String>>,
    infer_opts: InferOptions,
) -> mpsc::Receiver<Result<SqlItem, AppError>> {
    let (tx, rx) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let mut dump = match Dump::open(&path) {
            Ok(d) => d,
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                return;
            }
        };
        let mut buffers: HashMap<String, Vec<Document>> = HashMap::new();
        let mut buffered_total: usize = 0;
        loop {
            let stmt = match dump.next() {
                Ok(Some(s)) => s,
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            };
            let (table, problem) = match &stmt {
                DumpStatement::Unreadable { table, reason } => (table.clone(), Some(reason.clone())),
                DumpStatement::Parsed(s) => match &**s {
                    Statement::Insert(i) => (insert_table_ident(i), insert_problem(i, &resolve_insert_columns(i, &columns_by_table)).map(str::to_string)),
                    _ => continue,
                },
                DumpStatement::Other => continue,
            };
            if !tables.contains(&table) {
                continue;
            }
            if let Some(reason) = problem {
                if tx.blocking_send(Ok(SqlItem::Unreadable(table, reason))).is_err() {
                    return;
                }
                continue;
            }
            let DumpStatement::Parsed(stmt) = stmt else { continue };
            let Statement::Insert(insert) = *stmt else { continue };
            let cols = resolve_insert_columns(&insert, &columns_by_table);
            let Some(rows) = insert_values_rows(&insert) else { continue };
            let buffer = buffers.entry(table.clone()).or_default();
            for row in rows {
                match row_to_document(&cols, row, &infer_opts) {
                    Ok(d) => buffer.push(d),
                    Err(reason) => {
                        if tx.blocking_send(Ok(SqlItem::Unreadable(table.clone(), reason))).is_err() {
                            return;
                        }
                        continue;
                    }
                }
                buffered_total += 1;
                if buffer.len() >= SQL_IMPORT_BATCH {
                    let batch = std::mem::take(buffer);
                    buffered_total -= batch.len();
                    if tx.blocking_send(Ok(SqlItem::Rows(table.clone(), batch))).is_err() {
                        return; // consumer dropped rx (StopOnFirstError-style early exit)
                    }
                }
            }
            // Bound total memory: flush the largest buffers first, down to a low-water mark (not
            // every table) so a many-small-tables dump doesn't turn into tiny per-table inserts.
            if buffered_total >= SQL_IMPORT_MAX_BUFFERED_ROWS {
                let mut by_size: Vec<String> = buffers
                    .iter()
                    .filter(|(_, b)| !b.is_empty())
                    .map(|(t, _)| t.clone())
                    .collect();
                by_size.sort_by_key(|t| std::cmp::Reverse(buffers[t].len()));
                for buffered_table in by_size {
                    if buffered_total < SQL_IMPORT_MAX_BUFFERED_ROWS / 2 {
                        break;
                    }
                    let Some(buf) = buffers.get_mut(&buffered_table) else { continue };
                    let batch = std::mem::take(buf);
                    buffered_total -= batch.len();
                    if tx.blocking_send(Ok(SqlItem::Rows(buffered_table, batch))).is_err() {
                        return;
                    }
                }
            }
        }
        for (table, batch) in buffers {
            if !batch.is_empty() {
                let _ = tx.blocking_send(Ok(SqlItem::Rows(table, batch)));
            }
        }
    });
    rx
}

pub async fn sql_import_commit(
    session_id: String,
    db: String,
    path: String,
    tables: Vec<String>,
    target_coll: Option<String>,
    insert_mode: InsertMode,
    on_progress: Channel<SqlImportProgress>,
    state: State<'_, AppState>,
) -> Result<SqlImportCommitResult, AppError> {
    state.ensure_writable(&session_id).await?;
    let cancel = crate::state::run_cancel();

    state
        .audited(&session_id, crate::audit::SOURCE_IMPORT, "sql_import", &db.clone(), None, |r: &SqlImportCommitResult| Some(r.tables.iter().map(|t| t.inserted).sum()), async {
        let schema_path = path.clone();
        let (schemas, columns_by_table) = tokio::task::spawn_blocking(move || -> Result<_, AppError> {
            scan_schema(&schema_path, false)
        })
        .await
        .map_err(AppError::io)??;

        let client = state.client(&session_id).await?;

        let totals: HashMap<String, u64> = schemas.iter().map(|s| (s.name.clone(), s.row_count)).collect();
        // Preserve the dump's first-seen table order, restricted to the selected tables — matches the
        // pre-rewrite output order and keeps a selected-but-empty table in the results (inserted: 0).
        let order: Vec<String> = schemas.into_iter().map(|s| s.name).filter(|n| tables.contains(n)).collect();
        let infer_opts = InferOptions { parse_json_like: true, infer_scalars: true };

        let mut rx = spawn_sql_producer(path, tables, columns_by_table, infer_opts);
        // Per table: its counts and the rows read so far.
        let mut tallies: HashMap<String, (Tally, usize)> = HashMap::new();
        let mut cancelled = false;

        while let Some(msg) = rx.recv().await {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break; // dropping rx here signals spawn_sql_producer's blocking_send to stop, same as `stop` below
            }
            let (table, batch) = match msg? {
                SqlItem::Rows(table, batch) => (table, batch),
                SqlItem::Unreadable(table, reason) => {
                    tallies.entry(table).or_default().0.fail(format!("skipped: {reason}"));
                    continue;
                }
            };
            let coll_name = resolve_target_collection(&table, target_coll.as_deref());
            let collection = client.database(&db).collection::<Document>(&coll_name);
            let total = *totals.get(&table).unwrap_or(&0);

            let (tally, read) = tallies.entry(table.clone()).or_default();
            let raw_idx: Vec<usize> = (*read..*read + batch.len()).collect();
            *read += batch.len();
            let stop = insert_batch(&collection, batch, &raw_idx, insert_mode, tally).await;
            let _ = on_progress.send(SqlImportProgress { table: table.clone(), done: (*read as u64).min(total), total });
            if stop {
                break; // dropping rx here signals spawn_sql_producer's blocking_send to stop
            }
        }

        let tables = order
            .into_iter()
            .map(|table| {
                let r = tallies.remove(&table).unwrap_or_default().0.into_result();
                SqlImportTableResult { table, inserted: r.inserted, failed: r.failed, errors: r.errors }
            })
            .collect();
        Ok(SqlImportCommitResult { tables, cancelled })
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each message received is one DB round trip, so same-table rows must coalesce, not stream 1:1.
    #[tokio::test]
    async fn many_single_row_inserts_for_the_same_table_are_coalesced_into_one_batch() {
        let dir = std::env::temp_dir().join("lumiong_test_sql_producer_coalesce");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dump.sql");
        let mut sql = String::from("CREATE TABLE t (a INT);\n");
        for i in 0..5 {
            sql.push_str(&format!("INSERT INTO t (a) VALUES ({i});\n"));
        }
        std::fs::write(&path, &sql).unwrap();

        let mut columns_by_table = HashMap::new();
        columns_by_table.insert("t".to_string(), vec!["a".to_string()]);
        let infer_opts = InferOptions { parse_json_like: true, infer_scalars: true };
        let mut rx = spawn_sql_producer(
            path.to_string_lossy().to_string(),
            vec!["t".to_string()],
            columns_by_table,
            infer_opts,
        );

        let mut messages = 0;
        let mut total_docs = 0;
        while let Some(msg) = rx.recv().await {
            let SqlItem::Rows(table, batch) = msg.unwrap() else { panic!("unreadable") };
            assert_eq!(table, "t");
            messages += 1;
            total_docs += batch.len();
        }
        assert_eq!(total_docs, 5);
        assert_eq!(messages, 1, "5 single-row INSERT statements should coalesce into 1 batch, not 5 round trips");

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_mysqldump_with_escaped_quotes_is_read_and_bad_statements_are_reported() {
        let dir = std::env::temp_dir().join("lumiong_test_sql_mysqldump");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dump.sql").to_string_lossy().to_string();
        let sql = r"-- MySQL dump 10.13
CREATE TABLE `t` (`a` text) ENGINE=InnoDB;
INSERT INTO `t` VALUES ('it\'s; one'),('two');
INSERT INTO `t` VALUES ((('broken';
INSERT INTO `t` VALUES ('three');
";
        std::fs::write(&path, sql).unwrap();
        let (schemas, cols) = scan_schema(&path, false).unwrap();
        assert_eq!((schemas[0].row_count, schemas[0].unreadable), (3, 1));
        let mut rx = spawn_sql_producer(path.clone(), vec!["t".into()], cols, InferOptions { parse_json_like: true, infer_scalars: true });
        let (mut values, mut bad) = (Vec::new(), 0);
        while let Some(m) = rx.recv().await {
            match m.unwrap() {
                SqlItem::Rows(_, docs) => values.extend(docs.iter().map(|d| d.get_str("a").unwrap().to_string())),
                SqlItem::Unreadable(..) => bad += 1,
            }
        }
        assert_eq!((values, bad), (vec!["it's; one".to_string(), "two".into(), "three".into()], 1));
        let _ = std::fs::remove_file(&path);
    }

    /// Many tables each below `SQL_IMPORT_BATCH` must still flush mid-scan, otherwise the whole
    /// dump is resident before the first row reaches the consumer.
    #[tokio::test]
    async fn many_small_tables_flush_before_eof_instead_of_buffering_the_whole_dump() {
        const TABLES: usize = 10;
        const ROUNDS: usize = 6;
        const ROWS_PER_STATEMENT: usize = 100;

        let dir = std::env::temp_dir().join("lumiong_test_sql_producer_total_cap");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dump.sql");

        let mut sql = String::new();
        for t in 0..TABLES {
            sql.push_str(&format!("CREATE TABLE t{t} (a INT);\n"));
        }
        // Round-robin over the tables so no single table ever reaches SQL_IMPORT_BATCH (600 rows each).
        for round in 0..ROUNDS {
            for t in 0..TABLES {
                let values: Vec<String> = (0..ROWS_PER_STATEMENT)
                    .map(|i| format!("({})", round * ROWS_PER_STATEMENT + i))
                    .collect();
                sql.push_str(&format!("INSERT INTO t{t} (a) VALUES {};\n", values.join(", ")));
            }
        }
        std::fs::write(&path, &sql).unwrap();

        let mut columns_by_table = HashMap::new();
        let tables: Vec<String> = (0..TABLES).map(|t| format!("t{t}")).collect();
        for table in &tables {
            columns_by_table.insert(table.clone(), vec!["a".to_string()]);
        }
        let infer_opts = InferOptions { parse_json_like: true, infer_scalars: true };
        let mut rx = spawn_sql_producer(
            path.to_string_lossy().to_string(),
            tables.clone(),
            columns_by_table,
            infer_opts,
        );

        let mut messages = 0;
        let mut total_docs = 0;
        let mut t0_values: Vec<i64> = Vec::new();
        while let Some(msg) = rx.recv().await {
            let SqlItem::Rows(table, batch) = msg.unwrap() else { panic!("unreadable") };
            messages += 1;
            total_docs += batch.len();
            if table == "t0" {
                t0_values.extend(batch.iter().map(|d| d.get_i64("a").unwrap()));
            }
        }

        assert_eq!(total_docs, TABLES * ROUNDS * ROWS_PER_STATEMENT);
        assert!(
            messages > TABLES,
            "expected at least one mid-scan flush per table beyond the final drain, got {messages} messages"
        );
        // A table split across flushes must still arrive in insert order.
        assert_eq!(t0_values, (0..(ROUNDS * ROWS_PER_STATEMENT) as i64).collect::<Vec<_>>());

        let _ = std::fs::remove_file(&path);
    }
}
