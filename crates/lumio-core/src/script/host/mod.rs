//! QuickJS host context and global function bindings for the script engine; `bind(ctx, host)` registers all `__xxx` globals the JS prelude calls. Bindings are split by concern: [`read`] (find/aggregate/count/distinct/listCollections/cursor paging), [`write`] (`__write`), and [`admin`] (`__runCommand`/`__adminCommand`).
pub mod admin;
pub mod read;
pub mod write;
#[cfg(test)]
mod prelude_safety_tests;

use crate::script::cursors::CursorStore;
use crate::script::engine::{OutputSink, SnippetLoader};
use crate::script::outcome::ConsoleEntry;
use mongodb::{bson::Document, Client};
use rquickjs::{Ctx, Exception, Function, Result as JsResult};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

// ── with_interrupt ────────────────────────────────────────────────────────────

/// Race a driver future against the cancel flag and a deadline, polling every 50ms since the future itself isn't pollable for cancellation.
const CANCELLED: &str = "Operation cancelled";
const TIMED_OUT: &str = "Operation timed out";

pub(crate) async fn with_interrupt<T>(
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    fut: impl std::future::Future<Output = Result<T, crate::error::AppError>>,
) -> Result<T, crate::error::AppError> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return r,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(crate::error::AppError::Query(CANCELLED.into()));
                }
                if Instant::now() >= deadline {
                    return Err(crate::error::AppError::Query(TIMED_OUT.into()));
                }
            }
        }
    }
}

// ── Audit ────────────────────────────────────────────────────────────────────

/// Where a script's writes are recorded: the shared audit log plus the session's label/environment
/// at the time the script started.
#[derive(Clone)]
pub struct ScriptAudit {
    pub log: crate::audit::AuditLog,
    pub label: String,
    pub environment: String,
}

impl ScriptAudit {
    /// One audit line (source `script`) for a write the script ran; never fails the script.
    pub fn record(&self, op: &str, ns: &str, filter: Option<&Document>, outcome: &Result<Option<u64>, &crate::error::AppError>) {
        let entry = crate::audit::AuditEntry::new(crate::audit::SOURCE_SCRIPT, op, ns)
            .with_session(&self.label, &self.environment)
            .with_filter(filter);
        let entry = match outcome {
            Ok(count) => entry.with_count(*count),
            Err(e) => entry.with_error(&crate::audit::AuditError::audit_summary(*e)),
        };
        if let Err(e) = self.log.record(entry) {
            tracing::error!("audit log write failed: {e}");
        }
    }
}

/// Records `outcome` when the host context carries an audit sink.
pub(crate) fn audit_write(
    h: &HostCtx,
    op: &str,
    ns: &str,
    filter: Option<&Document>,
    outcome: &Result<Option<u64>, &crate::error::AppError>,
) {
    if let Some(a) = &h.audit {
        a.record(op, ns, filter, outcome);
    }
}

// ── HostCtx ──────────────────────────────────────────────────────────────────

/// Shared context passed into every host function closure; `Rc`-based since QuickJS is single-threaded and all host fn calls happen on the same worker thread.
#[derive(Clone)]
pub struct HostCtx {
    pub client: Client,
    pub handle: Handle,
    pub console: Rc<RefCell<Vec<ConsoleEntry>>>,
    pub cursors: Rc<RefCell<CursorStore>>,
    /// Maximum number of rows returned per cursor open (cap for result display). `0` = unlimited.
    pub cap: usize,
    /// When true, write/DDL host paths reject the operation.
    pub read_only: bool,
    /// Cancel flag shared with the interrupt handler; set to true to abort in-flight ops.
    pub cancel: Arc<AtomicBool>,
    /// Absolute deadline for all DB operations in this script run.
    pub deadline: Instant,
    /// Where write ops are audited; `None` in tests that don't care.
    pub audit: Option<ScriptAudit>,
    /// Receives each console line as it is printed (`None` = only collected into `console`).
    pub sink: Option<OutputSink>,
    /// Resolves `load("name")`; `None` = no snippet library in this context.
    pub loader: Option<SnippetLoader>,
    /// Caps console output at [`PRINT_LINES_PER_SECOND`].
    pub printer: Rc<RefCell<PrintLimiter>>,
    /// Caps the whole run's console output (lines and bytes).
    pub budget: Rc<RefCell<OutputBudget>>,
    /// Whether `load()` may run destructive snippet code.
    pub load_policy: crate::script::engine::LoadPolicy,
}

impl HostCtx {
    /// Races one driver call against Stop and the run's deadline; refuses to start it once either has passed.
    pub(crate) async fn interruptible<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, crate::error::AppError>>,
    ) -> Result<T, crate::error::AppError> {
        if self.interrupted() {
            return with_interrupt(self.cancel.clone(), self.deadline, std::future::pending()).await;
        }
        with_interrupt(self.cancel.clone(), self.deadline, fut).await
    }

    /// [`Self::interruptible`] for a write: when it is given up, the server may still finish it.
    pub(crate) async fn interruptible_write<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, crate::error::AppError>>,
    ) -> Result<T, crate::error::AppError> {
        let started = !self.interrupted();
        self.interruptible(fut).await.map_err(|e| match e {
            crate::error::AppError::Query(m) if started && self.interrupted() && (m == CANCELLED || m == TIMED_OUT) => {
                crate::error::AppError::Query(format!("{m}. The server may still finish this write: check the data before running it again."))
            }
            e => e,
        })
    }

    /// Time left for this run, as a `maxTimeMS` (0 would mean no limit).
    pub(crate) fn remaining_ms(&self) -> i64 {
        self.deadline.saturating_duration_since(Instant::now()).as_millis().clamp(1, i32::MAX as u128) as i64
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }

    /// Records one console line (collected for the final outcome and streamed to the sink).
    fn emit(&self, entry: ConsoleEntry) {
        if let Some(sink) = &self.sink {
            sink(&entry);
        }
        self.console.borrow_mut().push(entry);
    }

    /// Prints a script line unless this second's quota is spent; when a new second starts after
    /// suppressing lines, a single "…N lines suppressed" marker goes out first.
    pub(crate) fn print(&self, level: String, text: String) {
        if self.budget.borrow().truncated {
            return;
        }
        let admit = self.printer.borrow_mut().admit(Instant::now());
        if let Some(n) = admit.marker {
            self.emit(suppressed_marker(n));
        }
        if !admit.allow {
            return;
        }
        let verdict = self.budget.borrow_mut().take(text.len());
        match verdict {
            BudgetVerdict::Ok => self.emit(ConsoleEntry { level, text }),
            BudgetVerdict::Truncate(lines) => self.emit(ConsoleEntry {
                level: "log".into(),
                text: format!("…output truncated after {lines} lines"),
            }),
            BudgetVerdict::Dropped => {}
        }
    }

    /// Emits the marker for lines still suppressed when the script ends.
    pub(crate) fn flush_suppressed(&self) {
        if self.budget.borrow().truncated {
            return;
        }
        let pending = self.printer.borrow_mut().take_suppressed();
        if let Some(n) = pending {
            self.emit(suppressed_marker(n));
        }
    }
}

/// Per-run console budget: output past either limit is dropped after a single truncation marker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self { max_lines: 100_000, max_bytes: 10 * 1024 * 1024 }
    }
}

#[derive(Debug, PartialEq)]
pub enum BudgetVerdict {
    Ok,
    /// This line crosses a limit: emit the truncation marker (with the number of lines kept) instead.
    Truncate(usize),
    Dropped,
}

/// Running totals against [`OutputLimits`].
#[derive(Default)]
pub struct OutputBudget {
    limits: OutputLimits,
    lines: usize,
    bytes: usize,
    pub truncated: bool,
}

impl OutputBudget {
    pub fn new(limits: OutputLimits) -> Self {
        Self { limits, ..Default::default() }
    }

    pub fn take(&mut self, bytes: usize) -> BudgetVerdict {
        if self.truncated {
            return BudgetVerdict::Dropped;
        }
        if self.lines >= self.limits.max_lines || self.bytes + bytes > self.limits.max_bytes {
            self.truncated = true;
            return BudgetVerdict::Truncate(self.lines);
        }
        self.lines += 1;
        self.bytes += bytes;
        BudgetVerdict::Ok
    }
}

/// Console lines a script may print per second before the rest are suppressed.
pub const PRINT_LINES_PER_SECOND: u32 = 1000;

fn suppressed_marker(n: u32) -> ConsoleEntry {
    ConsoleEntry { level: "log".into(), text: format!("…{n} lines suppressed") }
}

/// What to do with one printed line.
#[derive(Debug, PartialEq)]
pub struct Admit {
    /// A new second began after lines were suppressed: report how many first.
    pub marker: Option<u32>,
    pub allow: bool,
}

/// Fixed one-second windows of at most [`PRINT_LINES_PER_SECOND`] lines each.
#[derive(Default)]
pub struct PrintLimiter {
    window_start: Option<Instant>,
    emitted: u32,
    suppressed: u32,
}

impl PrintLimiter {
    pub fn admit(&mut self, now: Instant) -> Admit {
        let mut marker = None;
        let fresh = match self.window_start {
            Some(start) => now.duration_since(start) >= Duration::from_secs(1),
            None => true,
        };
        if fresh {
            marker = self.take_suppressed();
            self.window_start = Some(now);
            self.emitted = 0;
        }
        if self.emitted < PRINT_LINES_PER_SECOND {
            self.emitted += 1;
            Admit { marker, allow: true }
        } else {
            self.suppressed += 1;
            Admit { marker, allow: false }
        }
    }

    pub fn take_suppressed(&mut self) -> Option<u32> {
        let n = std::mem::take(&mut self.suppressed);
        (n > 0).then_some(n)
    }
}

// ── Error helper ─────────────────────────────────────────────────────────────

/// Convert any displayable error into a thrown JS exception.
fn to_js_err<'js>(ctx: &Ctx<'js>, e: impl ToString) -> rquickjs::Error {
    Exception::throw_message(ctx, &e.to_string())
}

/// Shared tail of every read-only `bind_*` host function: runs a DB future on this blocking thread, racing it against `h`'s cancel flag/deadline.
fn run_blocking<'js, T>(
    h: HostCtx,
    ctx: &Ctx<'js>,
    fut: impl std::future::Future<Output = Result<T, crate::error::AppError>>,
) -> JsResult<T> {
    let raced = h.clone();
    run_to_end(h, ctx, async move { raced.interruptible(fut).await })
}

/// Like `run_blocking` for functions that may write: `fut` always runs to its end, so its audit line
/// survives Stop and the timeout. It must race its own driver calls through [`HostCtx::interruptible`].
fn run_to_end<'js, T>(
    h: HostCtx,
    ctx: &Ctx<'js>,
    fut: impl std::future::Future<Output = Result<T, crate::error::AppError>>,
) -> JsResult<T> {
    h.handle.block_on(fut).map_err(|e| to_js_err(ctx, e))
}

// ── Command classification ────────────────────────────────────────────────────

/// What a raw command does, judged by its first key and the arguments that can turn a read into a write.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CommandKind {
    Read,
    /// `rs.*` / `sh.*` / server settings: deliberately outside the data read-only lock, but audited.
    ClusterAdmin,
    /// Everything else, unknown commands included.
    Write,
}

/// Commands that never change data (lowercased). A command missing here is refused on a read-only connection.
const READ_COMMANDS: &[&str] = &[
    "find", "count", "distinct", "getmore", "killcursors",
    "listcollections", "listindexes", "listdatabases", "listcommands",
    "dbstats", "collstats", "datasize", "dbhash", "top", "features",
    "ping", "buildinfo", "hello", "ismaster", "isdbgrid", "whatsmyuri", "connectionstatus",
    "serverstatus", "hostinfo", "getcmdlineopts", "connpoolstats", "lockinfo", "currentop",
    "getlog", "getparameter", "getclusterparameter", "getdefaultrwconcern",
    "usersinfo", "rolesinfo",
    "replsetgetstatus", "replsetgetconfig",
    "listshards", "balancerstatus", "balancercollectionstatus", "getshardmap", "getshardversion", "shardingstate",
    "endsessions", "refreshsessions", "startsession",
];

const CLUSTER_ADMIN_COMMANDS: &[&str] = &[
    "replsetinitiate", "replsetreconfig", "replsetstepdown", "replsetfreeze", "replsetsyncfrom",
    "enablesharding", "shardcollection", "addshard", "removeshard", "addshardtozone", "removeshardfromzone",
    "updatezonekeyrange", "movechunk", "split", "balancerstart", "balancerstop",
    "killop", "setparameter", "profile",
];

pub(crate) fn command_kind(cmd: &Document) -> CommandKind {
    use mongodb::bson::Bson;
    let Some((first, value)) = cmd.iter().next() else { return CommandKind::Read };
    let read_if = |yes: bool| if yes { CommandKind::Read } else { CommandKind::Write };
    match first.to_ascii_lowercase().as_str() {
        "aggregate" => read_if(match cmd.get("pipeline") {
            Some(Bson::Array(stages)) => !stages
                .iter()
                .any(|s| s.as_document().is_some_and(|d| pipeline_writes(std::slice::from_ref(d)))),
            _ => true, // the server rejects it
        }),
        "mapreduce" => read_if(cmd.get_document("out").is_ok_and(|o| o.len() == 1 && o.contains_key("inline"))),
        // Explaining an update or delete does not run it; only a writing pipeline is refused.
        "explain" => read_if(match value {
            Bson::Document(inner) => {
                !inner.keys().next().is_some_and(|k| k.eq_ignore_ascii_case("aggregate")) || command_kind(inner) == CommandKind::Read
            }
            _ => false,
        }),
        "validate" => read_if(!["repair", "fixMultikey"].iter().any(|k| cmd.contains_key(k) && cmd.get(k) != Some(&Bson::Boolean(false)))),
        "profile" if matches!(value, Bson::Int32(-1) | Bson::Int64(-1)) => CommandKind::Read,
        name if READ_COMMANDS.contains(&name) => CommandKind::Read,
        name if CLUSTER_ADMIN_COMMANDS.contains(&name) => CommandKind::ClusterAdmin,
        _ => CommandKind::Write,
    }
}

/// True unless the command is a known read or cluster-admin command.
pub(crate) fn is_write_command(cmd: &Document) -> bool {
    command_kind(cmd) == CommandKind::Write
}

/// True if an aggregation pipeline writes to a collection: any `$out` or `$merge` stage (scanned defensively, though server rules require them last).
pub(crate) fn pipeline_writes(pipeline: &[Document]) -> bool {
    pipeline.iter().any(|s| s.contains_key("$out") || s.contains_key("$merge"))
}

// ── bind ─────────────────────────────────────────────────────────────────────

/// Register all `__xxx` globals into `ctx`.
pub fn bind(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    read::bind_find(ctx, host.clone())?;
    read::bind_aggregate(ctx, host.clone())?;
    read::bind_count(ctx, host.clone())?;
    read::bind_distinct(ctx, host.clone())?;
    write::bind_write(ctx, host.clone())?;
    admin::bind_run_command(ctx, host.clone())?;
    admin::bind_admin_command(ctx, host.clone())?;
    read::bind_list_collections(ctx, host.clone())?;
    read::bind_cursor_command(ctx, host.clone())?;
    read::bind_cursor_fetch(ctx, host.clone())?;
    read::bind_cursor_close(ctx, host.clone())?;
    bind_load(ctx, host.clone())?;
    bind_print(ctx, host)?;
    Ok(())
}

// ── __print ───────────────────────────────────────────────────────────────────

fn bind_print(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: level ("log" | "error"), text
    let f = Function::new(
        ctx.clone(),
        move |_ctx: Ctx<'_>, level: String, text: String| -> JsResult<()> {
            h.print(level, text);
            Ok(())
        },
    )?;
    ctx.globals().set("__print", f)?;
    Ok(())
}

// ── __loadSnippet ─────────────────────────────────────────────────────────────

/// `__loadSnippet(name)` → the saved query's source; the prelude's `load()` evals it (depth-capped there).
fn bind_load(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let f = Function::new(ctx.clone(), move |ctx: Ctx<'_>, name: String| -> JsResult<String> {
        let Some(loader) = &host.loader else {
            return Err(to_js_err(&ctx, "load() is not available in this context"));
        };
        match loader(&name) {
            Ok(Some(src)) => {
                let policy = host.load_policy;
                if policy.prod && !policy.confirmed {
                    let ops = crate::script::scan::destructive_ops(&src);
                    if !ops.is_empty() {
                        return Err(to_js_err(
                            &ctx,
                            format!(
                                "load(\"{name}\"): refused, the saved query calls {} and this PROD run was not confirmed. Run the script again and confirm the warning.",
                                ops.join(", ")
                            ),
                        ));
                    }
                }
                Ok(src)
            }
            Ok(None) => Err(to_js_err(
                &ctx,
                format!("load(\"{name}\"): saved query \"{name}\" not found (names are case-sensitive)"),
            )),
            Err(e) => Err(to_js_err(&ctx, format!("load(\"{name}\"): {e}"))),
        }
    })?;
    ctx.globals().set("__loadSnippet", f)?;
    Ok(())
}

#[cfg(test)]
mod output_budget_tests {
    use super::*;

    #[test]
    fn line_and_byte_limits_truncate_once_then_drop() {
        let mut b = OutputBudget::new(OutputLimits { max_lines: 2, max_bytes: 100 });
        assert_eq!(b.take(5), BudgetVerdict::Ok);
        assert_eq!(b.take(5), BudgetVerdict::Ok);
        assert_eq!(b.take(5), BudgetVerdict::Truncate(2));
        assert_eq!(b.take(5), BudgetVerdict::Dropped);

        let mut b = OutputBudget::new(OutputLimits { max_lines: 10, max_bytes: 8 });
        assert_eq!(b.take(5), BudgetVerdict::Ok);
        assert_eq!(b.take(5), BudgetVerdict::Truncate(1));
    }

    #[test]
    fn defaults_are_100k_lines_and_10mb() {
        let l = OutputLimits::default();
        assert_eq!((l.max_lines, l.max_bytes), (100_000, 10 * 1024 * 1024));
    }
}

#[cfg(test)]
mod print_limiter_tests {
    use super::*;

    #[test]
    fn caps_at_1000_per_second_then_reports_once_in_the_next_second() {
        let mut l = PrintLimiter::default();
        let t0 = Instant::now();
        for _ in 0..1000 {
            assert_eq!(l.admit(t0), Admit { marker: None, allow: true });
        }
        for _ in 0..7 {
            assert_eq!(l.admit(t0 + Duration::from_millis(900)), Admit { marker: None, allow: false });
        }
        assert_eq!(l.admit(t0 + Duration::from_millis(1000)), Admit { marker: Some(7), allow: true });
        assert_eq!(l.admit(t0 + Duration::from_millis(1001)), Admit { marker: None, allow: true });
        assert_eq!(l.take_suppressed(), None);
    }
}

#[cfg(test)]
mod interrupt_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn cancel_flag_aborts_pending_future() {
        let cancel = Arc::new(AtomicBool::new(true)); // already cancelled
        let deadline = Instant::now() + Duration::from_secs(60);
        let fut = async { futures::future::pending::<Result<(), crate::error::AppError>>().await };
        let r = with_interrupt(cancel, deadline, fut).await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn deadline_aborts_pending_future() {
        let cancel = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_millis(80);
        let fut = async { futures::future::pending::<Result<(), crate::error::AppError>>().await };
        let r = with_interrupt(cancel, deadline, fut).await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn completes_when_future_resolves_first() {
        let cancel = Arc::new(AtomicBool::new(false));
        let deadline = Instant::now() + Duration::from_secs(60);
        let fut = async { Ok::<u8, crate::error::AppError>(7) };
        assert_eq!(with_interrupt(cancel, deadline, fut).await.unwrap(), 7);
    }
}

#[cfg(test)]
mod write_guard_tests {
    use super::*;
    use mongodb::bson::doc;

    #[test]
    fn write_commands_are_detected() {
        for k in ["insert", "update", "delete", "findAndModify", "drop",
                  "dropDatabase", "create", "renameCollection", "createIndexes",
                  "dropIndexes", "createUser", "dropUser", "reIndex"] {
            assert!(is_write_command(&doc! { k: 1 }), "{k} should be a write");
        }
        // Match is case-insensitive on the first key.
        assert!(is_write_command(&doc! { "DropDatabase": 1 }));
    }

    #[test]
    fn commands_that_can_write_are_judged_by_their_arguments() {
        let out = doc! { "aggregate": "c", "pipeline": [{ "$match": {} }, { "$out": "x" }], "cursor": {} };
        let merge = doc! { "aggregate": "c", "pipeline": [{ "$merge": { "into": "x" } }], "cursor": {} };
        for cmd in [
            out.clone(), merge,
            doc! { "explain": out },
            doc! { "mapReduce": "c", "out": "x" },
            doc! { "mapReduce": "c", "out": { "merge": "x" } },
            doc! { "validate": "c", "repair": true },
            doc! { "bulkWrite": 1, "ops": [] },
        ] {
            assert!(is_write_command(&cmd), "{cmd}");
        }
        for cmd in [
            doc! { "aggregate": "c", "pipeline": [{ "$match": {} }], "cursor": {} },
            doc! { "explain": { "delete": "c", "deletes": [] } },
            doc! { "mapReduce": "c", "out": { "inline": 1 } },
            doc! { "validate": "c", "full": true },
            doc! { "profile": -1 },
        ] {
            assert_eq!(command_kind(&cmd), CommandKind::Read, "{cmd}");
        }
    }

    #[test]
    fn unknown_commands_count_as_writes() {
        for k in ["compact", "createSearchIndexes", "cloneCollectionAsCapped", "someFutureCommand"] {
            assert!(is_write_command(&doc! { k: 1 }), "{k}");
        }
    }

    #[test]
    fn read_commands_are_allowed() {
        for k in ["find", "aggregate", "count", "distinct", "dbStats",
                  "collStats", "listCollections", "ping", "buildInfo", "serverStatus"] {
            assert!(!is_write_command(&doc! { k: 1 }), "{k} should be allowed");
        }
        // An empty command document has no first key → not a write.
        assert!(!is_write_command(&Document::new()));
    }

    #[test]
    fn aggregate_out_or_merge_is_a_write() {
        use mongodb::bson::doc;
        assert!(pipeline_writes(&[doc!{"$match": {}}, doc!{"$out": "c"}]));
        assert!(pipeline_writes(&[doc!{"$merge": {"into": "c"}}]));
        assert!(!pipeline_writes(&[doc!{"$match": {}}, doc!{"$group": {"_id": 1}}]));
        assert!(!pipeline_writes(&[]));
    }
}

#[cfg(test)]
mod admin_command_tests {
    use super::*;
    use mongodb::bson::doc;

    #[test]
    fn read_command_passes_admin_gate() {
        // serverStatus is not in the write denylist → allowed even when read-only.
        assert!(!is_write_command(&doc! { "serverStatus": 1 }));
    }

    #[test]
    fn admin_write_command_is_gated() {
        // A write command sent via the admin channel must still be caught by the denylist.
        assert!(is_write_command(&doc! { "dropDatabase": 1 }));
    }
}

#[cfg(test)]
mod audit_on_stop_tests {
    use super::*;
    use crate::script::engine::{self, ScriptIo};

    /// Runs `script` against an unreachable server until the 300 ms timeout; returns the audit file's text.
    async fn audit_after_timeout(script: &str) -> String {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("lumiong_script_audit_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = crate::audit::AuditLog::new(dir.clone());
        let audit = ScriptAudit { log, label: "l".into(), environment: "prod".into() };
        let client = Client::with_uri_str("mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=20000").await.unwrap();
        let (handle, script) = (Handle::current(), script.to_string());
        let outcome = tokio::task::spawn_blocking(move || {
            engine::run(client, handle, "d".into(), script, 300, 10, false, Arc::new(AtomicBool::new(false)), Some(audit), ScriptIo::default())
        })
        .await
        .unwrap();
        assert!(outcome.error.is_some());
        let text = std::fs::read_dir(&dir).unwrap().map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap()).collect();
        std::fs::remove_dir_all(&dir).unwrap();
        text
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_cut_off_by_the_timeout_is_still_audited() {
        for (script, op) in [
            ("db.c.deleteMany({})", "deleteMany"),
            ("db.c.drop()", "runCommand:drop"),
            ("db.c.aggregate([{$out: 'x'}]).toArray()", "aggregate:$out"),
        ] {
            let text = audit_after_timeout(script).await;
            assert!(text.contains(op), "{script} left no audit line: {text:?}");
        }
    }
}
