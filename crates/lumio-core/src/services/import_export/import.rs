use super::{ExportProgress, ImportResult, InsertMode, Tally, PROGRESS_BATCH};
use crate::bson_import::count_bson_docs_streaming;
use crate::core::{Channel, State};
use crate::error::AppError;
use crate::json_import::{count_jsonl_lines, detect_json_array, parse_array_element, parse_jsonl_line};
use crate::state::AppState;
use futures::stream::{self, StreamExt};
use mongodb::bson::Document;
use mongodb::error::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// Folds an unordered `insert_many`'s write errors into `t`, remapping each batch-local index to `raw_idx[index]`.
pub(crate) fn apply_unordered_write_errors(write_errors: &[mongodb::error::IndexedWriteError], raw_idx: &[usize], batch_len: u64, t: &mut Tally) {
    for w in write_errors {
        let raw = raw_idx.get(w.index).copied().unwrap_or(w.index);
        t.fail(format!("doc#{raw}: {}", w.message));
    }
    t.inserted += batch_len.saturating_sub(write_errors.len() as u64);
}

/// Folds an ordered `insert_many`'s single write error: only documents strictly before `write_error.index` actually landed.
pub(crate) fn apply_ordered_write_error(write_error: &mongodb::error::IndexedWriteError, raw_idx: &[usize], t: &mut Tally) {
    t.inserted += write_error.index as u64;
    let raw = raw_idx.get(write_error.index).copied().unwrap_or(write_error.index);
    t.fail(format!("doc#{raw}: {}", write_error.message));
}

/// Inserts one already-parsed batch under `mode`; returns `true` if the caller should stop pulling further batches (`StopOnFirstError` only).
pub(crate) async fn insert_batch(collection: &mongodb::Collection<Document>, batch: Vec<Document>, raw_idx: &[usize], mode: InsertMode, t: &mut Tally) -> bool {
    match mode {
        InsertMode::SkipDuplicates => {
            insert_many(collection, batch, raw_idx, false, t).await;
            false
        }
        InsertMode::StopOnFirstError => insert_many(collection, batch, raw_idx, true, t).await,
        InsertMode::UpsertById => {
            upsert_by_id(collection, batch, raw_idx, t).await;
            false
        }
    }
}

/// Returns `true` if anything failed (an ordered import stops there).
async fn insert_many(collection: &mongodb::Collection<Document>, batch: Vec<Document>, raw_idx: &[usize], ordered: bool, t: &mut Tally) -> bool {
    let batch_len = batch.len() as u64;
    let e = match collection.insert_many(batch).ordered(ordered).await {
        Ok(res) => {
            t.inserted += res.inserted_ids.len() as u64;
            return false;
        }
        Err(e) => e,
    };
    match &*e.kind {
        ErrorKind::InsertMany(ime) => match ime.write_errors.as_deref() {
            Some([first, ..]) if ordered => apply_ordered_write_error(first, raw_idx, t),
            Some(we) if !we.is_empty() => apply_unordered_write_errors(we, raw_idx, batch_len, t),
            // Only a write concern error: the documents were written, just not confirmed by enough nodes.
            _ => {
                t.inserted += batch_len;
                t.note(e.to_string());
            }
        },
        // The whole batch failed. Recorded, not propagated, so the counts so far are still reported.
        _ => t.fail_many(batch_len, e.to_string()),
    }
    true
}

/// Text equal for `_id` values the server treats as equal (1, 1L and 1.0).
fn id_key(id: &mongodb::bson::Bson) -> String {
    use mongodb::bson::Bson;
    match id {
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(d) if d.fract() == 0.0 && d.abs() < 9e18 => (*d as i64).to_string(),
        other => format!("{other:?}"),
    }
}

/// Bounded fan-out for per-document `replace_one` — avoids `Client::bulk_write` (server 8.0+ only) so upsert-by-id stays compatible with older servers.
const UPSERT_CONCURRENCY: usize = 16;

async fn upsert_by_id(
    collection: &mongodb::Collection<Document>,
    batch: Vec<Document>,
    raw_idx: &[usize],
    t: &mut Tally,
) {
    // The writes run side by side: of several documents with one _id only the last is sent.
    let last: std::collections::HashMap<String, usize> = batch.iter().enumerate().filter_map(|(i, d)| Some((id_key(d.get("_id")?), i))).collect();
    let superseded = |i: usize, d: &Document| d.get("_id").is_some_and(|id| last.get(&id_key(id)) != Some(&i));
    let (batch, raw_idx): (Vec<Document>, Vec<usize>) = batch
        .into_iter()
        .zip(raw_idx.iter().copied())
        .enumerate()
        .filter_map(|(i, (d, raw))| {
            let drop = superseded(i, &d);
            t.inserted += u64::from(drop);
            (!drop).then_some((d, raw))
        })
        .unzip();
    let mut results: Vec<(usize, Result<(), String>)> = stream::iter(batch.into_iter().zip(raw_idx))
        .map(|(doc, raw)| {
            let collection = collection.clone();
            async move {
                let Some(id) = doc.get("_id").cloned() else {
                    return (raw, Err("upsert requires an _id field".to_string()));
                };
                let filter = mongodb::bson::doc! { "_id": id };
                match collection.replace_one(filter, doc).upsert(true).await {
                    Ok(_) => (raw, Ok(())),
                    Err(e) => (raw, Err(e.to_string())),
                }
            }
        })
        .buffer_unordered(UPSERT_CONCURRENCY)
        .collect()
        .await;
    results.sort_by_key(|(raw, _)| *raw);
    for (raw, r) in results {
        match r {
            Ok(()) => t.inserted += 1,
            Err(e) => t.fail(format!("doc#{raw}: {e}")),
        }
    }
}

/// One item from any JSON/JSONL/BSON import producer: parsed, or an unprefixed parse-error message.
type ImportItem = Result<Document, String>;

/// Drains `rx`, inserting each batch and reporting progress, until the channel closes, `cancel` is set or `insert_batch` signals stop.
async fn consume_import_batches(
    mut rx: mpsc::Receiver<Result<Vec<ImportItem>, AppError>>,
    collection: &mongodb::Collection<Document>,
    insert_mode: InsertMode,
    total: u64,
    cancel: &AtomicBool,
    on_progress: &Channel<ExportProgress>,
) -> Result<ImportResult, AppError> {
    let mut tally = Tally::default();
    let mut done: u64 = 0;

    while let Some(chunk) = rx.recv().await {
        if cancel.load(Ordering::Relaxed) {
            break; // the documents already written stay and are reported
        }
        let items = chunk?;
        let batch_len = items.len();
        let raw_start = done as usize;
        let mut docs = Vec::with_capacity(batch_len);
        let mut raw_idx = Vec::with_capacity(batch_len);
        for (i, item) in items.into_iter().enumerate() {
            match item {
                Ok(d) => {
                    docs.push(d);
                    raw_idx.push(raw_start + i);
                }
                Err(e) => tally.fail(format!("doc#{}: {e}", raw_start + i)),
            }
        }
        let mut stop = false;
        if !docs.is_empty() {
            stop = insert_batch(collection, docs, &raw_idx, insert_mode, &mut tally).await;
        }
        done += batch_len as u64;
        let _ = on_progress.send(ExportProgress { done, total: Some(total) });
        if stop {
            break;
        }
    }
    Ok(tally.into_result())
}

/// Drives a per-document producer on a blocking thread, batching `PROGRESS_BATCH` items at a time
/// over a bounded channel -- shared scaffolding for the JSONL/JSON-array/BSON import producers.
/// `next` is called repeatedly and should return `Ok(Some(item))` per parsed item, `Ok(None)` at
/// end of input, or `Err` for a fatal read/parse error that aborts the whole import.
fn spawn_batched_producer(
    mut next: impl FnMut() -> Result<Option<ImportItem>, AppError> + Send + 'static,
) -> mpsc::Receiver<Result<Vec<ImportItem>, AppError>> {
    let (tx, rx) = mpsc::channel(2);
    tokio::task::spawn_blocking(move || {
        let mut batch: Vec<ImportItem> = Vec::with_capacity(PROGRESS_BATCH as usize);
        loop {
            match next() {
                Ok(Some(item)) => {
                    batch.push(item);
                    if batch.len() >= PROGRESS_BATCH as usize
                        && tx.blocking_send(Ok(std::mem::take(&mut batch))).is_err()
                    {
                        return; // consumer dropped rx (StopOnFirstError early exit)
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            }
        }
        if !batch.is_empty() {
            let _ = tx.blocking_send(Ok(batch));
        }
    });
    rx
}

/// Streams a JSONL file, sending `PROGRESS_BATCH`-sized batches over a bounded channel.
fn spawn_jsonl_producer(path: String) -> mpsc::Receiver<Result<Vec<ImportItem>, AppError>> {
    use std::io::BufRead as _;
    let mut lines: Option<std::io::Lines<std::io::BufReader<std::fs::File>>> = None;
    spawn_batched_producer(move || {
        let it = match &mut lines {
            Some(it) => it,
            None => {
                lines.insert(crate::text_file::open_text(&path)?.lines())
            }
        };
        loop {
            match it.next() {
                Some(Ok(line)) => {
                    if let Some(item) = parse_jsonl_line(&line) {
                        return Ok(Some(item));
                    } // else: blank line, pull the next one
                }
                Some(Err(e)) => return Err(AppError::io(e)),
                None => return Ok(None),
            }
        }
    })
}

/// Streams a JSON-array file via `json_stream::ArrayElementReader`, sending `PROGRESS_BATCH`-sized
/// batches over a bounded channel.
fn spawn_json_array_producer(path: String) -> mpsc::Receiver<Result<Vec<ImportItem>, AppError>> {
    let mut elements: Option<crate::json_stream::ArrayElementReader<std::io::BufReader<std::fs::File>>> = None;
    spawn_batched_producer(move || {
        let it = match &mut elements {
            Some(it) => it,
            None => {
                let reader = crate::text_file::open_text(&path)?;
                let reader = crate::json_stream::ArrayElementReader::new(reader).map_err(AppError::Parse)?;
                elements.insert(reader)
            }
        };
        match it.next_element() {
            Ok(Some(text)) => Ok(Some(parse_array_element(&text))),
            Ok(None) => Ok(None),
            Err(e) => Err(AppError::Parse(e)),
        }
    })
}

/// Streams concatenated BSON documents, reading exactly `total` documents (already validated by
/// the count pass), sending `PROGRESS_BATCH`-sized batches over a bounded channel.
fn spawn_bson_producer(path: String, total: u64) -> mpsc::Receiver<Result<Vec<ImportItem>, AppError>> {
    let mut reader: Option<std::io::BufReader<std::fs::File>> = None;
    let mut remaining = total;
    spawn_batched_producer(move || {
        let r = match &mut reader {
            Some(r) => r,
            None => {
                let file = std::fs::File::open(&path).map_err(AppError::io)?;
                reader.insert(std::io::BufReader::new(file))
            }
        };
        if remaining == 0 {
            return Ok(None);
        }
        remaining -= 1;
        match Document::from_reader(r) {
            Ok(d) => Ok(Some(Ok(d))),
            Err(e) => Err(AppError::Parse(e.to_string())),
        }
    })
}
pub async fn import_documents(
    session_id: String,
    db: String,
    coll: String,
    path: String,
    insert_mode: InsertMode,
    on_progress: Channel<ExportProgress>,
    state: State<'_, AppState>,
) -> Result<ImportResult, AppError> {
    state.ensure_writable(&session_id).await?;
    let cancel = crate::state::run_cancel();

    state
        .audited(&session_id, crate::audit::SOURCE_IMPORT, "import_documents", &format!("{db}.{coll}"), None, |r: &ImportResult| Some(r.inserted), async {
        let count_path = path.clone();
        let (is_array, total) = tokio::task::spawn_blocking(move || -> Result<(bool, u64), AppError> {
            let is_array = detect_json_array(&count_path)?;
            let reader = crate::text_file::open_text(&count_path)?;
            let total = if is_array {
                crate::json_stream::count_array_elements(reader).map_err(AppError::Parse)?
            } else {
                count_jsonl_lines(reader)?
            };
            Ok((is_array, total))
        })
        .await
        .map_err(AppError::io)??;

        let client = state.client(&session_id).await?;
        let collection = client.database(&db).collection::<Document>(&coll);

        let rx = if is_array {
            spawn_json_array_producer(path)
        } else {
            spawn_jsonl_producer(path)
        };
        consume_import_batches(rx, &collection, insert_mode, total, &cancel, &on_progress).await
        })
        .await
}

pub async fn import_bson(
    session_id: String,
    db: String,
    coll: String,
    path: String,
    insert_mode: InsertMode,
    on_progress: Channel<ExportProgress>,
    state: State<'_, AppState>,
) -> Result<ImportResult, AppError> {
    state.ensure_writable(&session_id).await?;
    let cancel = crate::state::run_cancel();

    state
        .audited(&session_id, crate::audit::SOURCE_IMPORT, "import_bson", &format!("{db}.{coll}"), None, |r: &ImportResult| Some(r.inserted), async {
        let count_path = path.clone();
        let total = tokio::task::spawn_blocking(move || -> Result<u64, AppError> {
            let file = std::fs::File::open(&count_path).map_err(AppError::io)?;
            count_bson_docs_streaming(std::io::BufReader::new(file))
        })
        .await
        .map_err(AppError::io)??;

        let client = state.client(&session_id).await?;
        let collection = client.database(&db).collection::<Document>(&coll);

        let rx = spawn_bson_producer(path, total);
        consume_import_batches(rx, &collection, insert_mode, total, &cancel, &on_progress).await
        })
        .await
}
