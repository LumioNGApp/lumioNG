//! The write side of data sync, driven by the same merge-join as the diff.

use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncFlags {
    pub insert_missing: bool,
    pub replace_different: bool,
    pub delete_extra: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCounts {
    pub insert: u64,
    pub replace: u64,
    pub delete: u64,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub dry_run: bool,
    /// What the plan calls for (in a dry run: what would be written).
    pub planned: SyncCounts,
    /// What the server reports as written (always zero in a dry run).
    pub applied: SyncCounts,
    pub failed: u64,
    /// First few write errors, for the user.
    pub errors: Vec<String>,
    pub summary: DiffSummary,
    /// Stopped by the user; batches already sent stay written.
    pub cancelled: bool,
    /// Planned writes that neither applied nor failed: the target changed meanwhile (e.g. a document
    /// to replace was already gone). `planned - applied - failed`; 0 for a dry or cancelled run.
    pub skipped: u64,
    /// Pairs matched by `_id` whose `_id` values have different BSON types (e.g. int vs long): a
    /// replace cannot change `_id` in place, so they are left alone and not planned.
    pub type_conflicts: u64,
}

/// What one write batch did. `Err` from a sink method is fatal and stops the sync.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BatchOutcome {
    pub applied: u64,
    pub failed: u64,
    pub errors: Vec<String>,
}

/// Where sync writes go: the real one talks to MongoDB and audits each batch; tests record calls.
pub trait SyncSink {
    fn insert(&mut self, docs: Vec<Document>) -> impl std::future::Future<Output = Result<BatchOutcome, AppError>> + Send;
    /// `(target _id, replacement)` pairs.
    fn replace(&mut self, docs: Vec<(Bson, Document)>) -> impl std::future::Future<Output = Result<BatchOutcome, AppError>> + Send;
    fn delete(&mut self, ids: Vec<Bson>) -> impl std::future::Future<Output = Result<BatchOutcome, AppError>> + Send;
    /// Which of `keys` exist on a side (the source, else the target) whatever the filter says.
    fn present(&mut self, in_source: bool, keys: Vec<Bson>) -> impl std::future::Future<Output = Result<Vec<Bson>, AppError>> + Send;
}

/// Documents per write batch.
pub const SYNC_BATCH: usize = 1000;

/// A batch is also sent once its documents reach this many bytes, keeping each write command well
/// under the 16 MB command limit.
const SYNC_BATCH_BYTES: usize = 8 * 1024 * 1024;
const MAX_REPORTED_ERRORS: usize = 5;

#[derive(Default)]
struct Pending {
    insert: Vec<Document>,
    replace: Vec<(Bson, Document)>,
    /// Sent last, and only when every insert and replace went through.
    delete: Vec<Bson>,
    insert_bytes: usize,
    replace_bytes: usize,
    /// Filtered run: one-sided documents (with their key) the other side may hold outside the filter.
    unsure_insert: Vec<(Bson, Document)>,
    unsure_delete: Vec<(Bson, Option<Bson>)>,
    unsure_bytes: usize,
}

fn doc_len(d: &Document) -> usize {
    mongodb::bson::to_vec(d).map(|v| v.len()).unwrap_or(0)
}

impl SyncReport {
    fn absorb(&mut self, which: fn(&mut SyncCounts) -> &mut u64, out: BatchOutcome) {
        *which(&mut self.applied) += out.applied;
        self.failed += out.failed;
        for e in out.errors {
            if self.errors.len() < MAX_REPORTED_ERRORS {
                self.errors.push(e);
            }
        }
    }

    fn written(&self) -> u64 {
        self.applied.insert + self.applied.replace + self.applied.delete
    }

    fn note(&mut self, msg: String) {
        if self.errors.len() < MAX_REPORTED_ERRORS {
            self.errors.push(msg);
        }
    }
}

impl SyncCounts {
    fn total(&self) -> u64 {
        self.insert + self.replace + self.delete
    }
}

/// One run's plan, report and writes.
struct Run<'a, K> {
    r: SyncReport,
    p: Pending,
    sink: &'a mut K,
    limits: Option<SyncCounts>,
    /// Dry run, or a ceiling was passed: only count from here on.
    halted: bool,
}

impl<K: SyncSink> Run<'_, K> {
    /// Whether the operation just planned may be written.
    fn admit(&mut self) -> bool {
        if !self.halted && self.limits.as_ref().is_some_and(|l| over(&self.r.planned, l).total() > 0) {
            self.halted = true;
            self.p = Pending::default();
        }
        !self.halted
    }

    async fn insert(&mut self, doc: Document) -> Result<(), AppError> {
        self.r.planned.insert += 1;
        if self.admit() {
            self.p.insert_bytes += doc_len(&doc);
            self.p.insert.push(doc);
            if self.p.insert.len() >= SYNC_BATCH || self.p.insert_bytes >= SYNC_BATCH_BYTES {
                self.flush_inserts().await?;
            }
        }
        Ok(())
    }

    async fn replace(&mut self, id: Option<Bson>, doc: Document) -> Result<(), AppError> {
        self.r.planned.replace += 1;
        if !self.admit() {
            return Ok(());
        }
        let Some(id) = id else {
            self.r.absorb(|c| &mut c.replace, no_id());
            return Ok(());
        };
        self.p.replace_bytes += doc_len(&doc);
        self.p.replace.push((id, doc));
        if self.p.replace.len() >= SYNC_BATCH || self.p.replace_bytes >= SYNC_BATCH_BYTES {
            self.flush_replaces().await?;
        }
        Ok(())
    }

    fn delete(&mut self, id: Option<Bson>) {
        self.r.planned.delete += 1;
        if self.admit() {
            match id {
                Some(id) => self.p.delete.push(id),
                None => self.r.absorb(|c| &mut c.delete, no_id()),
            }
        }
    }

    async fn flush_inserts(&mut self) -> Result<(), AppError> {
        if !self.p.insert.is_empty() {
            let out = self.sink.insert(std::mem::take(&mut self.p.insert)).await?;
            self.r.absorb(|c| &mut c.insert, out);
            self.p.insert_bytes = 0;
        }
        Ok(())
    }

    async fn flush_replaces(&mut self) -> Result<(), AppError> {
        if !self.p.replace.is_empty() {
            let out = self.sink.replace(std::mem::take(&mut self.p.replace)).await?;
            self.r.absorb(|c| &mut c.replace, out);
            self.p.replace_bytes = 0;
        }
        Ok(())
    }

    /// Plans the one-sided documents of a filtered run, leaving out those the other side has too:
    /// they only fail the filter there, so they are neither missing nor extra.
    async fn settle(&mut self) -> Result<(), AppError> {
        self.p.unsure_bytes = 0;
        let docs = std::mem::take(&mut self.p.unsure_insert);
        if !docs.is_empty() {
            let there = self.sink.present(false, docs.iter().map(|(k, _)| k.clone()).collect()).await?;
            for (key, doc) in docs {
                if !holds(&there, &key) {
                    self.insert(doc).await?;
                }
            }
        }
        let ids = std::mem::take(&mut self.p.unsure_delete);
        if !ids.is_empty() {
            let there = self.sink.present(true, ids.iter().map(|(k, _)| k.clone()).collect()).await?;
            for (key, id) in ids {
                if !holds(&there, &key) {
                    self.delete(id);
                }
            }
        }
        Ok(())
    }

    /// The writes still waiting; deletes last. A document that could not be written may have its only
    /// other copy among the ones to delete, so nothing is deleted after a failure.
    async fn finish(&mut self, mut go_on: impl FnMut(u64) -> bool) -> Result<(), AppError> {
        self.settle().await?;
        if self.halted {
            return Ok(());
        }
        self.flush_inserts().await?;
        self.flush_replaces().await?;
        let ids = std::mem::take(&mut self.p.delete);
        if ids.is_empty() {
            return Ok(());
        }
        if self.r.failed > 0 {
            self.r.errors.truncate(MAX_REPORTED_ERRORS - 1);
            self.r.errors.insert(0, format!("{} deletes were not run because other writes failed. Fix those first, or sync again with only \"delete\" on.", ids.len()));
            return Ok(());
        }
        for chunk in ids.chunks(SYNC_BATCH) {
            if !go_on(self.r.written()) {
                self.r.cancelled = true;
                return Ok(());
            }
            let out = self.sink.delete(chunk.to_vec()).await?;
            self.r.absorb(|c| &mut c.delete, out);
        }
        Ok(())
    }
}

fn no_id() -> BatchOutcome {
    BatchOutcome { applied: 0, failed: 1, errors: vec!["destination document has no _id".into()] }
}

fn holds(keys: &[Bson], key: &Bson) -> bool {
    keys.iter().any(|k| cmp_key(k, key) == Some(Ordering::Equal))
}

/// Gives `doc` the target's own value (or absence) of an ignored `path`.
fn keep_target_value(doc: &mut Document, target: &Document, path: &[&str]) {
    match path {
        [] => {}
        [name] => match target.get(*name) {
            Some(v) => {
                doc.insert(*name, v.clone());
            }
            None => {
                doc.remove(*name);
            }
        },
        [head, rest @ ..] => {
            let empty = Document::new();
            let below = target.get(*head).and_then(Bson::as_document);
            if let Some(Bson::Document(d)) = doc.get_mut(*head) {
                keep_target_value(d, below.unwrap_or(&empty), rest);
            }
        }
    }
}

/// The target document's `_id`, which every replace and delete is addressed by.
fn target_id(doc: Option<&Document>) -> Option<Bson> {
    doc.and_then(|d| d.get("_id")).cloned()
}

/// Planned operations beyond `limits`, per kind.
fn over(planned: &SyncCounts, limits: &SyncCounts) -> SyncCounts {
    SyncCounts {
        insert: planned.insert.saturating_sub(limits.insert),
        replace: planned.replace.saturating_sub(limits.replace),
        delete: planned.delete.saturating_sub(limits.delete),
    }
}

/// Makes the target collection match the source for the enabled operations: documents only in the
/// source are inserted, differing ones replaced with the source version, ones only in the target
/// deleted. The join's "src" is the side read from, "dst" the side written to (the caller resolves
/// the direction). A dry run walks the same join and counts, but never calls `sink`.
///
/// `limits` (the dry run's planned counts) are per-operation ceilings for a real run: the moment one
/// would be passed, nothing more is written (unsent batches are dropped), the rest of the join is
/// only counted, and the run fails with the extra operations by kind and what was already written.
///
/// `filtered`: the cursors carry a filter, so a one-sided document is first looked up on the other side
/// ([`SyncSink::present`], dry run included). Replaced documents keep the target's ignored fields.
///
/// `tick(read, written)` runs after every step; returning `false` stops (report `cancelled`), leaving
/// batches already sent in place and dropping the unsent remainder.
pub async fn run_sync<S, D, K>(
    mut join: MergeJoin<S, D>,
    flags: SyncFlags,
    filtered: bool,
    dry_run: bool,
    limits: Option<SyncCounts>,
    sink: &mut K,
    mut tick: impl FnMut(u64, u64) -> bool,
) -> Result<SyncReport, AppError>
where
    S: Stream<Item = Result<Document, AppError>> + Unpin,
    D: Stream<Item = Result<Document, AppError>> + Unpin,
    K: SyncSink,
{
    let key_is_id = join.key == "_id";
    let ignored: Vec<String> = join.ignore.iter().filter(|f| *f != "_id").cloned().collect();
    // A dry run only counts.
    let mut run = Run { r: SyncReport { dry_run, ..Default::default() }, p: Pending::default(), sink, limits, halted: dry_run };
    let res: Result<(), AppError> = async {
        loop {
            let (a, b) = join.read();
            if !tick(a + b, run.r.written()) {
                run.r.cancelled = true;
                return Ok(());
            }
            let Some(item) = join.next().await? else { break };
            count(&mut run.r.summary, item.kind);
            match (item.kind, item.src, item.dst) {
                (DiffKind::OnlySrc, Some(doc), _) if flags.insert_missing => {
                    if filtered {
                        run.p.unsure_bytes += doc_len(&doc);
                        run.p.unsure_insert.push((item.key, doc));
                    } else {
                        run.insert(doc).await?;
                    }
                }
                (DiffKind::OnlyDst, _, dst) if flags.delete_extra => {
                    let id = target_id(dst.as_ref());
                    if filtered {
                        run.p.unsure_delete.push((item.key, id));
                    } else {
                        run.delete(id);
                    }
                }
                (DiffKind::Different, Some(mut doc), Some(dst)) if flags.replace_different => {
                    let ty = |d: &Document| d.get("_id").map(|v| v.element_type());
                    if key_is_id && ty(&doc) != ty(&dst) {
                        run.r.type_conflicts += 1;
                        let key = crate::bson_json::bson_to_canonical_string(&item.key).unwrap_or_default();
                        run.r.note(format!("_id {key}: type change — cannot replace in place (skipped)"));
                        continue;
                    }
                    // Matched by another key: the target keeps its own _id.
                    if !key_is_id {
                        doc.remove("_id");
                    }
                    for path in &ignored {
                        keep_target_value(&mut doc, &dst, &path.split('.').collect::<Vec<_>>());
                    }
                    run.replace(target_id(Some(&dst)), doc).await?;
                }
                _ => {}
            }
            if run.p.unsure_insert.len() >= SYNC_BATCH || run.p.unsure_delete.len() >= SYNC_BATCH || run.p.unsure_bytes >= SYNC_BATCH_BYTES {
                run.settle().await?;
            }
        }
        let (a, b) = join.read();
        run.finish(|written| tick(a + b, written)).await
    }
    .await;
    let Run { mut r, limits, .. } = run;
    let written = || {
        format!("Already written: {} inserted, {} replaced, {} deleted.", r.applied.insert, r.applied.replace, r.applied.delete)
    };
    if let Err(e) = res {
        return Err(if r.written() == 0 { e } else { AppError::Query(format!("{e} — stopped. {}", written())) });
    }
    if let (false, false, Some(l)) = (dry_run, r.cancelled, &limits) {
        let x = over(&r.planned, l);
        if x.total() > 0 {
            return Err(AppError::Query(format!(
                "The data changed since the dry run: {} more inserts, {} more replaces, {} more deletes than it announced. \
                 Nothing further was written; run the dry run again. {}",
                x.insert,
                x.replace,
                x.delete,
                written()
            )));
        }
    }
    if !dry_run && !r.cancelled {
        r.skipped = r.planned.total().saturating_sub(r.written() + r.failed);
    }
    Ok(r)
}
