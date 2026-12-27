//! File import/export services: JSON/JSONL/BSON import (`import.rs`), JSON/BSON/CSV/SQL export and
//! "Show all" (`export.rs`), plus the small file helpers the frontend calls directly.

use crate::error::AppError;
use std::sync::atomic::Ordering;

mod export;
mod import;
pub use export::*;
pub use import::*;

#[cfg(test)]
mod tests;

const MAX_IMPORT_ERRORS: usize = 5;
const PROGRESS_BATCH: u64 = 1000;

#[derive(serde::Serialize, Clone)]
pub struct ExportProgress {
    pub done: u64,
    /// `None` while the match count is unknown (filtered count timed out) -> indeterminate progress.
    pub total: Option<u64>,
}

/// An export being written: it goes to a temporary file next to `path` and takes its place in
/// [`OutputFile::finish`], so a failed or cancelled run leaves an existing file as it was.
pub(crate) struct OutputFile {
    w: Option<std::io::BufWriter<std::fs::File>>,
    part: std::path::PathBuf,
    path: std::path::PathBuf,
}

impl OutputFile {
    /// Creates the parent directory if needed.
    pub fn create(path: &str) -> Result<Self, AppError> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::path::PathBuf::from(path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(AppError::io)?;
        }
        if path.is_dir() {
            return Err(AppError::Io(format!("{} is a folder", path.display())));
        }
        // A link keeps pointing at its file.
        let path = if path.is_symlink() { path.canonicalize().unwrap_or(path) } else { path };
        let mut part = path.as_os_str().to_owned();
        part.push(format!(".{}-{}.part", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let part = std::path::PathBuf::from(part);
        let file = std::fs::File::create(&part).map_err(AppError::io)?;
        Ok(OutputFile { w: Some(std::io::BufWriter::new(file)), part, path })
    }

    pub fn finish(mut self) -> Result<(), AppError> {
        if let Some(w) = self.w.take() {
            let file = w.into_inner().map_err(|e| AppError::io(e.into_error()))?;
            file.sync_all().map_err(AppError::io)?;
        }
        std::fs::rename(&self.part, &self.path).map_err(AppError::io)
    }
}

impl std::io::Write for OutputFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.w.as_mut().map_or(Ok(0), |w| w.write(buf))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.as_mut().map_or(Ok(()), std::io::Write::flush)
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        self.w = None;
        // Already renamed after a successful `finish`.
        let _ = std::fs::remove_file(&self.part);
    }
}

#[derive(serde::Serialize)]
pub struct ImportResult {
    pub inserted: u64,
    pub failed: u64,
    pub errors: Vec<String>,
}

/// Running counts of an import; only the first MAX_IMPORT_ERRORS messages are kept.
#[derive(Default)]
pub(crate) struct Tally {
    pub inserted: u64,
    pub failed: u64,
    pub errors: Vec<String>,
}

impl Tally {
    pub fn fail(&mut self, message: String) {
        self.fail_many(1, message);
    }

    /// One message standing for `n` documents (a whole batch that failed).
    pub fn fail_many(&mut self, n: u64, message: String) {
        self.failed += n;
        self.note(message);
    }

    /// A message that is not about a failed document.
    pub fn note(&mut self, message: String) {
        if self.errors.len() < MAX_IMPORT_ERRORS {
            self.errors.push(message);
        }
    }

    pub fn into_result(self) -> ImportResult {
        ImportResult { inserted: self.inserted, failed: self.failed, errors: self.errors }
    }
}

/// Shared insert behavior across every import path; default is `SkipDuplicates`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InsertMode {
    /// `insert_many(..).ordered(false)` — every document in the batch is
    /// attempted regardless of an earlier one failing (e.g. a duplicate `_id`).
    SkipDuplicates,
    /// `replace_one` with `upsert: true`, keyed on `_id`, looped one document at a time within the
    /// batch (still bounded to one batch's documents in flight).
    UpsertById,
    /// `insert_many(..).ordered(true)` — stops at the first write error; documents after the
    /// failing one (in this batch and in any later batch) are never attempted.
    StopOnFirstError,
}

pub fn write_text_file(path: String, contents: String) -> Result<(), AppError> {
    use std::io::Write;
    let mut w = OutputFile::create(&path)?;
    w.write_all(contents.as_bytes()).map_err(AppError::io)?;
    w.finish()
}

/// Reads a file's byte length without loading its content — backs the frontend's large-file
/// confirm gate, checked before any import path starts parsing.
pub fn import_file_size(path: String) -> Result<u64, AppError> {
    std::fs::metadata(&path)
        .map(|m| m.len())
        .map_err(AppError::io)
}

/// Full paths of the regular files directly inside `dir` (not recursive), sorted — the frontend
/// picks the importable ones when a whole folder (e.g. a `mongodump` database directory) is chosen.
pub fn list_dir_files(dir: String) -> Result<Vec<String>, AppError> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(AppError::io)? {
        let entry = entry.map_err(AppError::io)?;
        if entry.file_type().map_err(AppError::io)?.is_file() {
            out.push(entry.path().to_string_lossy().into_owned());
        }
    }
    out.sort();
    Ok(out)
}

/// Reads a text file if it exists, `None` if it doesn't — used to detect a companion
/// `.metadata.json` sidecar next to a chosen import file without treating "missing" as an error.
pub fn read_text_file_if_exists(path: String) -> Result<Option<String>, AppError> {
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(AppError::io(e)),
    }
}

/// Checks the per-session cancel flag; returns an error to unwind the export/import loop once the user requests cancellation.
pub(crate) fn check_cancelled(cancel: &std::sync::atomic::AtomicBool) -> Result<(), AppError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(AppError::Query("Export cancelled".into()));
    }
    Ok(())
}
