//! Read-path bindings: `__find`, `__aggregate`, `__count`, `__distinct`, `__listCollections`, and cursor paging (`__cursorFetch`/`__cursorClose`).
use super::{pipeline_writes, run_blocking, run_to_end, HostCtx};
use crate::error::AppError;
use mongodb::bson::{Bson, Document};
use rquickjs::{Ctx, Function, Result as JsResult};
use std::time::{Duration, Instant};

// ── __find ───────────────────────────────────────────────────────────────────

const FIND_OPTIONS: &[&str] = &[
    "sort", "limit", "skip", "projection", "hint", "collation", "allowDiskUse", "allowPartialResults", "batchSize",
    "comment", "let", "max", "min", "noCursorTimeout", "returnKey", "showRecordId", "readConcern",
];
const AGGREGATE_OPTIONS: &[&str] = &[
    "allowDiskUse", "batchSize", "bypassDocumentValidation", "collation", "comment", "hint", "let", "readConcern", "writeConcern",
];

/// Driver options from a script's options document, plus its `maxTimeMS`. A name outside `allowed`
/// is an error: ignoring it would silently run a different query.
fn read_options<T: serde::de::DeserializeOwned>(opts_json: &str, allowed: &[&str]) -> Result<(T, Option<Duration>), AppError> {
    let mut opts = crate::json_bson::canonical_string_to_doc(opts_json)?;
    let max_time = match opts.remove("maxTimeMS") {
        None | Some(Bson::Null) => None,
        Some(Bson::Int32(n)) if n >= 0 => Some(n as u64),
        Some(Bson::Int64(n)) if n >= 0 => Some(n as u64),
        Some(_) => return Err(AppError::Query("maxTimeMS must be a non-negative whole number".into())),
    };
    if let Some(name) = opts.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(AppError::Query(format!("option \"{name}\" is not supported in LumioNG")));
    }
    let parsed = mongodb::bson::from_document(opts).map_err(|e| AppError::Query(format!("invalid options: {e}")))?;
    Ok((parsed, max_time.map(Duration::from_millis)))
}

/// The caller's `maxTimeMS`, else what is left of the run.
fn max_time_or_remaining(h: &HostCtx, asked: Option<Duration>) -> Option<Duration> {
    asked.or_else(|| Some(h.deadline.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero()))
}

/// First batch of a just-opened cursor as the prelude's reply; keeps the cursor when more rows remain.
async fn open_reply(h: &HostCtx, mut cursor: mongodb::Cursor<Document>) -> Result<String, AppError> {
    let batch_size = if h.cap == 0 { 101 } else { h.cap.min(101) };
    // Drain on the owned cursor (never across the RefCell borrow via `.await`), bytes-capped so huge documents can't fill one giant batch.
    let (rows, exhausted) = crate::script::cursors::CursorStore::drain(&mut cursor, batch_size, crate::script::cursors::MAX_DRAIN_BYTES).await?;
    let mut store = h.cursors.borrow_mut();
    let handle_id = store.next_handle();
    if !exhausted {
        store.put(handle_id, cursor);
    }
    let rows_json = rows.join(",");
    let bytes = rows_json.len();
    Ok(format!(r#"{{"handle":{handle_id},"rows":[{rows_json}],"exhausted":{exhausted},"bytes":{bytes}}}"#))
}

pub(super) fn bind_find(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db, coll, filterJson, optionsJson
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>,
              db: String,
              coll: String,
              filter_json: String,
              options_json: String|
              -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                let filter = crate::json_bson::canonical_string_to_doc(&filter_json)?;
                let (mut find_opts, asked) = read_options::<mongodb::options::FindOptions>(&options_json, FIND_OPTIONS)?;
                find_opts.max_time = max_time_or_remaining(&h, asked);
                let collection = h.client.database(&db).collection::<Document>(&coll);
                let cursor = collection.find(filter).with_options(find_opts).await?;
                open_reply(&h, cursor).await
            })
        },
    )?;
    ctx.globals().set("__find", f)?;
    Ok(())
}

// ── __aggregate ──────────────────────────────────────────────────────────────

pub(super) fn bind_aggregate(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db, coll, pipelineJson (array), optionsJson
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>,
              db: String,
              coll: String,
              pipeline_json: String,
              options_json: String|
              -> JsResult<String> {
            let h = h.clone();
            run_to_end(h.clone(), &ctx, async move {
                let pipeline = crate::json_bson::canonical_string_to_doc_array(
                    &pipeline_json, "pipeline must be array", "pipeline stage must be a document",
                )?;
                if h.read_only && pipeline_writes(&pipeline) {
                    return Err(AppError::Query("Connection is read-only".into()));
                }
                let (mut agg_opts, asked) = read_options::<mongodb::options::AggregateOptions>(&options_json, AGGREGATE_OPTIONS)?;
                agg_opts.max_time = max_time_or_remaining(&h, asked);

                // $out/$merge executes when the command is issued: audit it against its destination.
                let write_target = crate::audit::pipeline_write_target(&pipeline, &db, &coll);
                let database = h.client.database(&db);
                // An empty collection name is `db.aggregate()`: a database-level pipeline.
                let started = h
                    .interruptible(async {
                        Ok(if coll.is_empty() {
                            database.aggregate(pipeline).with_options(agg_opts).await?
                        } else {
                            database.collection::<Document>(&coll).aggregate(pipeline).with_options(agg_opts).await?
                        })
                    })
                    .await;
                if let Some((op, ns)) = write_target {
                    super::audit_write(&h, op, &ns, None, &started.as_ref().map(|_| None));
                }
                h.interruptible(open_reply(&h, started?)).await
            })
        },
    )?;
    ctx.globals().set("__aggregate", f)?;
    Ok(())
}

// ── __count ───────────────────────────────────────────────────────────────────

pub(super) fn bind_count(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db, coll, filterJson, mode ("estimated" | "exact")
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>,
              db: String,
              coll: String,
              filter_json: String,
              mode: String|
              -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                let c = h.client.database(&db).collection::<Document>(&coll);
                let n: i64 = match mode.as_str() {
                    "estimated" => c.estimated_document_count().await? as i64,
                    _ => {
                        let f = crate::json_bson::canonical_string_to_doc(&filter_json)?;
                        c.count_documents(f).await? as i64
                    }
                };
                Ok::<String, crate::error::AppError>(format!(r#"{{"$numberLong":"{n}"}}"#))
            })
        },
    )?;
    ctx.globals().set("__count", f)?;
    Ok(())
}

// ── __distinct ────────────────────────────────────────────────────────────────

pub(super) fn bind_distinct(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db, coll, field, filterJson
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>,
              db: String,
              coll: String,
              field: String,
              filter_json: String|
              -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                use crate::bson_json::bson_to_canonical_string;

                let filter = crate::json_bson::canonical_string_to_doc(&filter_json)?;
                let c = h.client.database(&db).collection::<Document>(&coll);
                let values = c.distinct(&field, filter).await?;

                let parts: Result<Vec<String>, _> =
                    values.iter().map(bson_to_canonical_string).collect();
                Ok::<String, crate::error::AppError>(format!("[{}]", parts?.join(",")))
            })
        },
    )?;
    ctx.globals().set("__distinct", f)?;
    Ok(())
}

// ── __listCollections ─────────────────────────────────────────────────────────

pub(super) fn bind_list_collections(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, db: String| -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                let names: Vec<String> = h.client.database(&db).list_collection_names().await?;

                // Serialize as a JSON array; serde handles quotes, backslashes, control chars.
                serde_json::to_string(&names)
                    .map_err(|e| crate::error::AppError::Query(e.to_string()))
            })
        },
    )?;
    ctx.globals().set("__listCollections", f)?;
    Ok(())
}

// ── __cursorCommand ───────────────────────────────────────────────────────────

/// Runs a read command that replies with a cursor (listCollections, listIndexes) so every batch can be fetched.
pub(super) fn bind_cursor_command(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: db, cmdJson
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, db: String, cmd_json: String| -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                let cmd = crate::json_bson::canonical_string_to_doc(&cmd_json)?;
                if super::command_kind(&cmd) != super::CommandKind::Read {
                    return Err(AppError::Query("not a read command".into()));
                }
                let cursor = h.client.database(&db).run_cursor_command(cmd).await?;
                open_reply(&h, cursor).await
            })
        },
    )?;
    ctx.globals().set("__cursorCommand", f)?;
    Ok(())
}

// ── __cursorFetch ─────────────────────────────────────────────────────────────

pub(super) fn bind_cursor_fetch(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: handle (u32), n (usize)
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, handle: u32, n: usize| -> JsResult<String> {
            let h = h.clone();
            run_blocking(h.clone(), &ctx, async move {
                // Take the cursor out so the RefCell isn't borrowed across `.await`.
                let taken = h.cursors.borrow_mut().take(handle);
                let mut cursor = match taken {
                    Some(c) => c,
                    None => return Err(crate::error::AppError::Query("unknown cursor".into())),
                };
                let (rows, exhausted) = crate::script::cursors::CursorStore::drain(
                    &mut cursor, n, crate::script::cursors::MAX_DRAIN_BYTES,
                )
                .await?;
                if !exhausted {
                    h.cursors.borrow_mut().put(handle, cursor);
                }
                let rows_json = rows.join(",");
                let bytes = rows_json.len();
                Ok::<String, crate::error::AppError>(format!(
                    r#"{{"rows":[{rows_json}],"exhausted":{exhausted},"bytes":{bytes}}}"#
                ))
            })
        },
    )?;
    ctx.globals().set("__cursorFetch", f)?;
    Ok(())
}

// ── __cursorClose ─────────────────────────────────────────────────────────────

pub(super) fn bind_cursor_close(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    // args: handle (u32)
    let f = Function::new(
        ctx.clone(),
        move |_ctx: Ctx<'_>, handle: u32| -> JsResult<()> {
            h.cursors.borrow_mut().close(handle);
            Ok(())
        },
    )?;
    ctx.globals().set("__cursorClose", f)?;
    Ok(())
}

#[cfg(test)]
mod prelude_read_tests {
    use rquickjs::{Context, Runtime};

    const PRELUDE: &str = include_str!("../prelude.js");

    // Read-focused stubs: count host-query opens + closes so we can prove a Cursor opens the
    // server-side query at most once even when hasNext()/next() ran before materialization.
    const STUBS: &str = r#"
globalThis.__openCount = 0;
globalThis.__closeCount = 0;
globalThis.__find = function(db, coll, q, o){
  var h = __openCount;            // unique handle per open
  __openCount += 1;
  return JSON.stringify({ handle: h, rows: [{ _id: { "$numberInt": "1" } }], exhausted: false });
};
globalThis.__aggregate = globalThis.__find;
globalThis.__cursorFetch = function(handle, n){ return JSON.stringify({ rows: [], exhausted: true }); };
globalThis.__cursorClose = function(handle){ __closeCount += 1; };
globalThis.__count = function(){ throw new Error("no count in read test"); };
globalThis.__distinct = function(){ throw new Error("no distinct in read test"); };
globalThis.__runCommand = function(){ return JSON.stringify({ ok: 1 }); };
globalThis.__listCollections = function(){ return "[]"; };
globalThis.__write = function(){ throw new Error("no write in read test"); };
globalThis.__print = function(){};
globalThis.__DBNAME = "testdb";
"#;

    fn eval_int(user_js: &str, expr: &str) -> i32 {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(user_js).unwrap();
            ctx.eval::<i32, _>(expr).unwrap()
        })
    }

    #[test]
    fn hasnext_then_finalize_opens_the_query_once() {
        // `c.hasNext()` opens a buffered handle; finalizing the same cursor must reuse it,
        // not re-run __find (which would leak the first handle until close_all).
        let opens = eval_int(r#"var c = db.c.find(); c.hasNext(); var r = __finalize(c);"#, "__openCount");
        assert_eq!(opens, 1, "cursor should open the host query exactly once");
    }

    #[test]
    fn hasnext_then_finalize_still_returns_the_buffered_row() {
        // Reusing the open handle must not drop the row already buffered by hasNext().
        let rows = eval_int(
            r#"var c = db.c.find(); c.hasNext(); globalThis.__r = __finalize(c);"#,
            "__r.rows.length",
        );
        assert_eq!(rows, 1, "the row buffered by hasNext() must survive finalization");
    }

    #[test]
    fn plain_finalize_without_hasnext_opens_once() {
        // Superseded: a pure find with no prior hasNext()/next() now bypasses materialization entirely and never opens the host query.
        let opens = eval_int(r#"var c = db.c.find(); var r = __finalize(c);"#, "__openCount");
        assert_eq!(opens, 0, "pure find with no hasNext() bypasses materialization, so it never opens the host query");
    }

    // First batch already meeting __CAP must skip __cursorFetch entirely.
    const CAP_STUBS: &str = r#"
globalThis.__CAP = 2;
globalThis.__fetchCount = 0;
globalThis.__find = function(db, coll, q, o){
  return JSON.stringify({ handle: 1, rows: [{a:1},{a:2}], exhausted: false });
};
globalThis.__aggregate = globalThis.__find;
globalThis.__cursorFetch = function(handle, n){
  __fetchCount += 1;
  return JSON.stringify({ rows: [{a:3}], exhausted: true });
};
globalThis.__cursorClose = function(){};
globalThis.__count = function(){ throw new Error("no count in read test"); };
globalThis.__distinct = function(){ throw new Error("no distinct in read test"); };
globalThis.__runCommand = function(){ return JSON.stringify({ ok: 1 }); };
globalThis.__listCollections = function(){ return "[]"; };
globalThis.__write = function(){ throw new Error("no write in read test"); };
globalThis.__print = function(){};
globalThis.__DBNAME = "testdb";
"#;

    #[test]
    fn a_displayed_cursor_stops_draining_once_cap_already_met() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (rows, fetches) = ctx.with(|ctx| {
            ctx.eval::<(), _>(CAP_STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({}, {_id: 0})).rows;"#).unwrap();
            let rows: i32 = ctx.eval("__r.length").unwrap();
            let fetches: i32 = ctx.eval("__fetchCount").unwrap();
            (rows, fetches)
        });
        assert_eq!(rows, 2, "should not pull past the cap");
        assert_eq!(fetches, 0, "cursorFetch must not run once the first batch already meets cap");
    }

    #[test]
    fn to_array_ignores_cap_when_zero() {
        // __CAP == 0 means unlimited: existing unbounded-drain behavior is preserved.
        let opens = eval_int(
            r#"var c = db.c.find(); var r = c.toArray();"#,
            "__openCount",
        );
        assert_eq!(opens, 1);
    }

    // A handful of huge documents must stop toArray() on byte size, not just row count.
    const BYTE_CAP_STUBS: &str = r#"
globalThis.__fetchCount = 0;
globalThis.__find = function(db, coll, q, o){
  return JSON.stringify({ handle: 1, rows: [{a:1}], exhausted: false, bytes: 999999999999 });
};
globalThis.__aggregate = globalThis.__find;
globalThis.__cursorFetch = function(handle, n){
  __fetchCount += 1;
  return JSON.stringify({ rows: [{a:2}], exhausted: true, bytes: 1 });
};
globalThis.__cursorClose = function(){};
globalThis.__count = function(){ throw new Error("no count in read test"); };
globalThis.__distinct = function(){ throw new Error("no distinct in read test"); };
globalThis.__runCommand = function(){ return JSON.stringify({ ok: 1 }); };
globalThis.__listCollections = function(){ return "[]"; };
globalThis.__write = function(){ throw new Error("no write in read test"); };
globalThis.__print = function(){};
globalThis.__DBNAME = "testdb";
"#;

    #[test]
    fn past_the_byte_cap_a_displayed_cursor_stops_and_to_array_throws() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (rows, fetches, capped, err) = ctx.with(|ctx| {
            ctx.eval::<(), _>(BYTE_CAP_STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({}, {_id: 0}));"#).unwrap();
            let rows: i32 = ctx.eval("__r.rows.length").unwrap();
            let fetches: i32 = ctx.eval("__fetchCount").unwrap();
            let capped: bool = ctx.eval("__r.capped").unwrap();
            let err: String = ctx.eval("var e = ''; try { db.c.find().toArray(); } catch (x) { e = x.message; } e").unwrap();
            (rows, fetches, capped, err)
        });
        assert_eq!((rows, fetches, capped), (1, 0, true), "stops after the first oversized batch and says so");
        assert!(err.contains("too large"), "a script must not get a shortened array: {err:?}");
    }

    #[test]
    fn to_array_reports_uncapped_when_cursor_exhausts_naturally() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let capped: bool = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__c = db.c.find(); globalThis.__r = __c.toArray();"#).unwrap();
            ctx.eval("__c._capped").unwrap()
        });
        assert!(!capped, "a fully-drained cursor is not capped");
    }

    #[test]
    fn pure_find_finalizes_to_cursor_ref_without_opening_the_host_query() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (tag, opens) = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({a:1}));"#).unwrap();
            let tag: String = ctx.eval("__r.t").unwrap();
            let opens: i32 = ctx.eval("__openCount").unwrap();
            (tag, opens)
        });
        assert_eq!(tag, "cursorRef");
        assert_eq!(opens, 0, "a pure cursor must not open the host query at all");
    }

    #[test]
    fn cursor_ref_carries_db_coll_kind_and_options() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (kind, db, coll, limit): (String, String, String, i32) = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({a:1}).limit(5));"#).unwrap();
            (
                ctx.eval("__r.kind").unwrap(),
                ctx.eval("__r.db").unwrap(),
                ctx.eval("__r.coll").unwrap(),
                ctx.eval("__r.o.limit").unwrap(),
            )
        });
        assert_eq!(kind, "find");
        assert_eq!(db, "testdb");
        assert_eq!(coll, "c");
        assert_eq!(limit, 5);
    }

    #[test]
    fn pretty_is_chainable_and_does_not_alter_cursor_options() {
        // mongosh scripts commonly end a find with .pretty() — it must not error and must not
        // change the cursor's kind/options, since Grid/Tree already format the result.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (kind, limit): (String, i32) = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({a:1}).limit(5).pretty());"#).unwrap();
            (ctx.eval("__r.kind").unwrap(), ctx.eval("__r.o.limit").unwrap())
        });
        assert_eq!(kind, "find");
        assert_eq!(limit, 5);
    }

    #[test]
    fn mapped_cursor_still_materializes_via_to_array() {
        // Cursor.map() returns a plain array, not `this`, so __finalize tags it "array" not "cursor" — either way, never "cursorRef".
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({}).map(function(d){return d;}));"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "array", ".map() must keep using the old materialize path (never cursorRef)");
    }

    #[test]
    fn mapped_cursor_still_carries_explain_hint_for_its_source_query() {
        // .map() loses the Cursor wrapper (see note above) but explainHint is derived from
        // __cursorsConstructed, independent of what __finalize's `v` argument ended up being.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (kind, coll): (String, String) = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({a:1}).map(function(d){return d;}));"#).unwrap();
            (ctx.eval("__r.explainHint.kind").unwrap(), ctx.eval("__r.explainHint.coll").unwrap())
        });
        assert_eq!(kind, "find");
        assert_eq!(coll, "c");
    }

    #[test]
    fn foreach_cursor_still_carries_explain_hint_for_its_source_query() {
        // .forEach()'s completion value is `undefined` ("none" tag) — explainHint must still
        // survive since exactly one Cursor was constructed.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let (t, kind): (String, String) = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({a:1}).forEach(function(d){}));"#).unwrap();
            (ctx.eval("__r.t").unwrap(), ctx.eval("__r.explainHint.kind").unwrap())
        });
        assert_eq!(t, "none");
        assert_eq!(kind, "find");
    }

    #[test]
    fn two_queries_in_one_script_yield_no_explain_hint() {
        // Ambiguous: more than one Cursor constructed means there's no single query to explain.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let hint_is_null: bool = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"db.c.find({a:1}).toArray(); globalThis.__r = __finalize(db.c.find({b:2}));"#).unwrap();
            ctx.eval("__r.explainHint === null").unwrap()
        });
        assert!(hint_is_null, "two Cursors constructed in one run must yield explainHint: null");
    }

    #[test]
    fn projection_excluding_id_still_materializes_via_to_array() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.find({}, {_id: 0}));"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "cursor", "{{_id:0}} projection disables the recipe bypass (matches editable-grid gating)");
    }

    #[test]
    fn aggregate_pipeline_with_out_stage_is_excluded_from_the_bypass() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.aggregate([{"$out":"other"}]));"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "cursor", "$out/$merge pipelines must not use the recipe bypass (would re-run the write stage repeatedly)");
    }

    #[test]
    fn aggregate_pipeline_with_merge_stage_is_excluded_from_the_bypass() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.aggregate([{"$merge":"other"}]));"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "cursor");
    }

    #[test]
    fn plain_aggregate_pipeline_without_out_or_merge_uses_the_bypass() {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"globalThis.__r = __finalize(db.c.aggregate([{"$match":{}}]));"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "cursorRef");
    }

    /// `(tag, reshaped, pure)` of `__finalize(<expr>)`.
    fn finalized(expr: &str) -> (String, bool, bool) {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(format!("globalThis.__r = __finalize({expr});")).unwrap();
            (ctx.eval("__r.t").unwrap(), ctx.eval("__r.reshaped === true").unwrap(), ctx.eval("__r.pure === true").unwrap())
        })
    }

    #[test]
    fn pipelines_that_keep_source_documents_stay_editable() {
        for p in [
            "[]",
            r#"[{"$match":{"a":1}},{"$sort":{"a":-1}},{"$skip":5},{"$limit":10}]"#,
            r#"[{"$sample":{"size":3}}]"#,
            r#"[{"$project":{"a":1,"b.c":true}}]"#,
            r#"[{"$project":{"secret":0,"_id":1}}]"#,
            r#"[{"$unset":"secret"}]"#,
            r#"[{"$unset":["a","b.c"]}]"#,
        ] {
            assert_eq!(finalized(&format!("db.c.aggregate({p})")), ("cursorRef".into(), false, false), "{p}");
        }
        assert!(!finalized("db.c.find({a:1})").1, "find is never reshaped");
    }

    #[test]
    fn reshaping_pipelines_are_read_only() {
        for p in [
            r#"[{"$group":{"_id":"$a"}}]"#,
            r#"[{"$lookup":{"from":"u","localField":"u","foreignField":"_id","as":"user"}}]"#,
            r#"[{"$addFields":{"x":1}}]"#,
            r#"[{"$set":{"x":1}}]"#,
            r#"[{"$unwind":"$tags"}]"#,
            r#"[{"$replaceRoot":{"newRoot":"$sub"}}]"#,
            r#"[{"$replaceWith":"$sub"}]"#,
            r#"[{"$facet":{"a":[]}}]"#,
            r#"[{"$bucket":{"groupBy":"$a","boundaries":[0,10]}}]"#,
            r#"[{"$sortByCount":"$a"}]"#,
            r#"[{"$count":"n"}]"#,
            r#"[{"$unionWith":"other"}]"#,
            r#"[{"$project":{"_id":0,"a":1}}]"#,
            r#"[{"$project":{"a":"$b"}}]"#,
            r#"[{"$project":{"a":{"b":1}}}]"#,
            r#"[{"$project":{}}]"#,
            r#"[{"$unset":"_id"}]"#,
            r#"[{"$unset":["a","_id.x"]}]"#,
            r#"[{"$match":{}},{"$group":{"_id":null}}]"#,
            r#"[{"$match":{},"$sort":{"a":1}}]"#,
        ] {
            assert_eq!(finalized(&format!("db.c.aggregate({p})")), ("cursorRef".into(), true, false), "{p}");
        }
    }

    #[test]
    fn an_opened_reshaping_cursor_materializes_without_provenance() {
        let (tag, reshaped, pure) = finalized(r#"(function(){ var c = db.c.aggregate([{"$group":{"_id":"$a"}}]); c.hasNext(); return c; })()"#);
        assert_eq!((tag.as_str(), reshaped, pure), ("cursor", true, false));
        let (tag, reshaped, pure) = finalized(r#"(function(){ var c = db.c.aggregate([{"$match":{}}]); c.hasNext(); return c; })()"#);
        assert_eq!((tag.as_str(), reshaped, pure), ("cursor", false, true));
    }

    #[test]
    fn impure_cursor_returned_directly_still_materializes_via_to_array() {
        // When the original (impure) cursor instance is returned directly, __finalize must fall through to the materialize/toArray path.
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        let tag: String = ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(r#"var c = db.c.find({}); c.map(function(d){return d;}); globalThis.__r = __finalize(c);"#).unwrap();
            ctx.eval("__r.t").unwrap()
        });
        assert_eq!(tag, "cursor", "impure cursor (_pure=false) returned directly to __finalize must materialize via toArray()");
    }
}

#[cfg(test)]
mod read_options_tests {
    use super::*;
    use mongodb::bson::doc;
    use mongodb::options::{AggregateOptions, FindOptions};

    #[test]
    fn find_options_reach_the_driver() {
        let json = r#"{"sort":{"a":-1},"limit":5,"skip":2,"projection":{"a":1},"hint":"a_1","collation":{"locale":"en","strength":2},"maxTimeMS":50}"#;
        let (o, max) = read_options::<FindOptions>(json, FIND_OPTIONS).unwrap();
        assert_eq!((o.sort, o.limit, o.skip, o.projection), (Some(doc! { "a": -1 }), Some(5), Some(2), Some(doc! { "a": 1 })));
        assert!(o.hint.is_some() && o.collation.is_some());
        assert_eq!(max, Some(Duration::from_millis(50)));
    }

    #[test]
    fn aggregate_options_reach_the_driver() {
        let (o, _) = read_options::<AggregateOptions>(r#"{"allowDiskUse":true,"let":{"x":1}}"#, AGGREGATE_OPTIONS).unwrap();
        assert_eq!((o.allow_disk_use, o.let_vars), (Some(true), Some(doc! { "x": 1 })));
    }

    #[test]
    fn unknown_or_malformed_options_are_errors() {
        assert!(read_options::<FindOptions>(r#"{"colation":{}}"#, FIND_OPTIONS).unwrap_err().to_string().contains("colation"));
        assert!(read_options::<FindOptions>(r#"{"maxTimeMS":"5"}"#, FIND_OPTIONS).is_err());
        assert!(read_options::<FindOptions>("{}", FIND_OPTIONS).unwrap().1.is_none());
    }
}
