//! `__write` binding: parses the batched write-op payload from `prelude.js` and applies each op via the driver, gated by [`crate::error::ensure_writable`].
use super::{audit_write, run_to_end, HostCtx};
use crate::error::ensure_writable;
use mongodb::bson::{doc, Bson, Document};
use mongodb::options::{DeleteOptions, InsertManyOptions, InsertOneOptions, ReplaceOptions, UpdateModifications, UpdateOptions};
use rquickjs::{Ctx, Function, Result as JsResult};

// ── Write helpers ─────────────────────────────────────────────────────────────

/// One parsed write op (BSON already materialized).
pub(crate) enum WriteOp {
    InsertOne(Document, InsertOneOptions),
    InsertMany(Vec<Document>, InsertManyOptions),
    UpdateOne { filter: Document, update: UpdateModifications, options: UpdateOptions },
    UpdateMany { filter: Document, update: UpdateModifications, options: Document },
    ReplaceOne { filter: Document, replacement: Document, options: ReplaceOptions },
    DeleteOne(Document, DeleteOptions),
    DeleteMany(Document, Document),
}

impl WriteOp {
    /// Operation name and (for ops that have one) the filter, as recorded in the audit log.
    pub(crate) fn audit_info(&self) -> (&'static str, Option<Document>) {
        match self {
            WriteOp::InsertOne(..) => ("insertOne", None),
            WriteOp::InsertMany(..) => ("insertMany", None),
            WriteOp::UpdateOne { filter, .. } => ("updateOne", Some(filter.clone())),
            WriteOp::UpdateMany { filter, .. } => ("updateMany", Some(filter.clone())),
            WriteOp::ReplaceOne { filter, .. } => ("replaceOne", Some(filter.clone())),
            WriteOp::DeleteOne(f, _) => ("deleteOne", Some(f.clone())),
            WriteOp::DeleteMany(f, _) => ("deleteMany", Some(f.clone())),
        }
    }
}

/// Accumulated write counts + ids across an op array.
#[derive(Default)]
pub(crate) struct WriteAccum {
    pub inserted_count: u64,
    pub matched_count: u64,
    pub modified_count: u64,
    pub upserted_count: u64,
    pub deleted_count: u64,
    pub inserted_ids: Vec<String>, // each is Canonical ExtJSON
    pub upserted_ids: Vec<String>,
}

impl WriteAccum {
    pub fn build_ack(&self) -> String {
        let ids = self.inserted_ids.join(",");
        let ups = self.upserted_ids.join(",");
        format!(
            r#"{{"acknowledged":true,"insertedCount":{{"$numberLong":"{}"}},"matchedCount":{{"$numberLong":"{}"}},"modifiedCount":{{"$numberLong":"{}"}},"upsertedCount":{{"$numberLong":"{}"}},"deletedCount":{{"$numberLong":"{}"}},"insertedIds":[{ids}],"upsertedIds":[{ups}]}}"#,
            self.inserted_count, self.matched_count, self.modified_count,
            self.upserted_count, self.deleted_count
        )
    }
}

/// The op's `options` as driver options (the prelude already refused unknown names).
fn options<T: serde::de::DeserializeOwned>(d: &Document) -> Result<T, crate::error::AppError> {
    let opts = d.get_document("options").cloned().unwrap_or_default();
    mongodb::bson::from_document(opts).map_err(|e| crate::error::AppError::Query(format!("invalid write options: {e}")))
}

/// [`options`] kept as given, for ops sent as raw commands.
fn raw_options<T: serde::de::DeserializeOwned>(d: &Document) -> Result<Document, crate::error::AppError> {
    options::<T>(d)?;
    Ok(d.get_document("options").cloned().unwrap_or_default())
}

/// An `update` / `delete` of every match: unlike the driver's calls, the command carries a time limit,
/// so the server stops with the script. `entry` is the one statement, without its options.
fn many_command(name: &str, coll: &str, list: &str, mut entry: Document, options: Document, max_ms: i64) -> Document {
    let mut cmd = doc! { name: coll };
    let mut top = Document::new();
    for (k, v) in options {
        if matches!(k.as_str(), "let" | "comment" | "writeConcern" | "bypassDocumentValidation") { top.insert(k, v) } else { entry.insert(k, v) };
    }
    cmd.insert(list, vec![entry]);
    cmd.extend(top);
    cmd.insert("maxTimeMS", max_ms);
    cmd
}

/// Runs a [`many_command`]; errors inside a successful reply are errors too.
async fn run_many(h: &HostCtx, db: &str, coll: &mongodb::Collection<Document>, mut cmd: Document) -> Result<Document, crate::error::AppError> {
    // The connection string's write concern applies to the driver's own calls only.
    if let (false, Some(w)) = (cmd.contains_key("writeConcern"), coll.write_concern()) {
        cmd.insert("writeConcern", mongodb::bson::to_bson(w).map_err(|e| crate::error::AppError::Query(e.to_string()))?);
    }
    let reply = h.client.database(db).run_command(cmd).await?;
    let failed = reply.get_array("writeErrors").ok().and_then(|a| a.first()).and_then(Bson::as_document).or_else(|| reply.get_document("writeConcernError").ok());
    match failed {
        Some(e) => Err(crate::error::AppError::Query(e.get_str("errmsg").unwrap_or("write failed").to_string())),
        None => Ok(reply),
    }
}

fn count_of(reply: &Document, key: &str) -> u64 {
    match reply.get(key) {
        Some(Bson::Int32(n)) => *n as u64,
        Some(Bson::Int64(n)) => *n as u64,
        Some(Bson::Double(n)) => *n as u64,
        _ => 0,
    }
}

/// An update document, or an aggregation pipeline.
fn req_update(d: &Document) -> Result<UpdateModifications, crate::error::AppError> {
    let bad = || crate::error::AppError::Query("write op 'update' must be a document or a pipeline of documents".into());
    match d.get("update") {
        Some(Bson::Document(u)) => Ok(UpdateModifications::Document(u.clone())),
        Some(Bson::Array(stages)) => stages
            .iter()
            .map(|s| s.as_document().cloned().ok_or_else(bad))
            .collect::<Result<Vec<_>, _>>()
            .map(UpdateModifications::Pipeline),
        _ => Err(bad()),
    }
}

fn req_doc(d: &Document, k: &str) -> Result<Document, crate::error::AppError> {
    d.get_document(k).cloned()
        .map_err(|_| crate::error::AppError::Query(format!("write op missing '{k}' document")))
}

/// Parse the `__write` payload JSON into (ordered, ops).
pub(crate) fn parse_write_ops(ops_json: &str) -> Result<(bool, Vec<WriteOp>), crate::error::AppError> {
    let root = crate::json_bson::canonical_string_to_doc(ops_json)?;
    let ordered = match root.get("ordered") {
        Some(Bson::Boolean(b)) => *b,
        _ => true,
    };
    let arr = root
        .get_array("ops")
        .map_err(|_| crate::error::AppError::Query("write payload missing 'ops' array".into()))?;
    let mut ops = Vec::with_capacity(arr.len());
    for b in arr {
        let d = b
            .as_document()
            .ok_or_else(|| crate::error::AppError::Query("each write op must be a document".into()))?;
        let kind = d
            .get_str("op")
            .map_err(|_| crate::error::AppError::Query("write op missing 'op'".into()))?;
        let op = match kind {
            "insertOne" => WriteOp::InsertOne(req_doc(d, "document")?, options(d)?),
            "insertMany" => {
                let arr = d.get_array("documents").map_err(|_| {
                    crate::error::AppError::Query("insertMany 'documents' must be an array".into())
                })?;
                let docs: Result<Vec<Document>, crate::error::AppError> = arr
                    .iter()
                    .map(|b| {
                        b.as_document()
                            .cloned()
                            .ok_or_else(|| crate::error::AppError::Query(
                                "each insertMany document must be a document".into(),
                            ))
                    })
                    .collect();
                let mut opts: InsertManyOptions = options(d)?;
                opts.write_concern = options::<InsertOneOptions>(d)?.write_concern; // not deserialized by the driver
                opts.ordered = Some(ordered);
                WriteOp::InsertMany(docs?, opts)
            }
            "updateOne" => WriteOp::UpdateOne { filter: req_doc(d, "filter")?, update: req_update(d)?, options: options(d)? },
            "updateMany" => WriteOp::UpdateMany { filter: req_doc(d, "filter")?, update: req_update(d)?, options: raw_options::<UpdateOptions>(d)? },
            "replaceOne" => WriteOp::ReplaceOne { filter: req_doc(d, "filter")?, replacement: req_doc(d, "replacement")?, options: options(d)? },
            "deleteOne" => WriteOp::DeleteOne(req_doc(d, "filter")?, options(d)?),
            "deleteMany" => WriteOp::DeleteMany(req_doc(d, "filter")?, raw_options::<DeleteOptions>(d)?),
            other => {
                return Err(crate::error::AppError::Query(format!("unknown write op '{other}'")))
            }
        };
        ops.push(op);
    }
    Ok((ordered, ops))
}

// ── __write ──────────────────────────────────────────────────────────────────

pub(super) fn bind_write(ctx: &Ctx<'_>, host: HostCtx) -> JsResult<()> {
    let h = host.clone();
    let f = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, db: String, coll: String, ops_json: String| -> JsResult<String> {
            let h = h.clone();
            run_to_end(h.clone(), &ctx, async move {
                use crate::bson_json::bson_to_canonical_string;

                ensure_writable(h.read_only)?;
                let (ordered, ops) = parse_write_ops(&ops_json)?;
                let c = h.client.database(&db).collection::<Document>(&coll);

                let mut acc = WriteAccum::default();
                let mut first_err: Option<crate::error::AppError> = None;

                let ns = format!("{db}.{coll}");
                for op in ops {
                    let (op_name, op_filter) = op.audit_info();
                    let step: Result<Option<u64>, crate::error::AppError> = h.interruptible_write(async {
                        let count = match op {
                            WriteOp::InsertOne(doc, options) => {
                                let r = c.insert_one(doc).with_options(options).await?;
                                acc.inserted_count += 1;
                                acc.inserted_ids.push(bson_to_canonical_string(&r.inserted_id)?);
                                1
                            }
                            WriteOp::InsertMany(docs, options) => {
                                let r = c.insert_many(docs).with_options(options).await?;
                                acc.inserted_count += r.inserted_ids.len() as u64;
                                let mut entries: Vec<_> = r.inserted_ids.iter().collect();
                                entries.sort_by_key(|(k, _)| **k);
                                for (_, b) in entries {
                                    acc.inserted_ids.push(bson_to_canonical_string(b)?);
                                }
                                r.inserted_ids.len() as u64
                            }
                            WriteOp::UpdateOne { filter, update, options } => {
                                let r = c.update_one(filter, update).with_options(options).await?;
                                acc.matched_count += r.matched_count;
                                acc.modified_count += r.modified_count;
                                if let Some(id) = r.upserted_id {
                                    acc.upserted_count += 1;
                                    acc.upserted_ids.push(bson_to_canonical_string(&id)?);
                                }
                                r.modified_count
                            }
                            WriteOp::UpdateMany { filter, update, options } => {
                                let update = match update {
                                    UpdateModifications::Pipeline(p) => Bson::from(p),
                                    UpdateModifications::Document(d) => Bson::from(d),
                                    _ => return Err(crate::error::AppError::Query("unknown update kind".into())),
                                };
                                let entry = doc! { "q": filter, "u": update, "multi": true };
                                let r = run_many(&h, &db, &c, many_command("update", &coll, "updates", entry, options, h.remaining_ms())).await?;
                                let upserted: Vec<&Bson> = r.get_array("upserted").into_iter().flatten().filter_map(|u| u.as_document()?.get("_id")).collect();
                                let modified = count_of(&r, "nModified");
                                acc.matched_count += count_of(&r, "n") - upserted.len() as u64;
                                acc.modified_count += modified;
                                for id in upserted {
                                    acc.upserted_count += 1;
                                    acc.upserted_ids.push(bson_to_canonical_string(id)?);
                                }
                                modified
                            }
                            WriteOp::ReplaceOne { filter, replacement, options } => {
                                let r = c.replace_one(filter, replacement).with_options(options).await?;
                                acc.matched_count += r.matched_count;
                                acc.modified_count += r.modified_count;
                                if let Some(id) = r.upserted_id {
                                    acc.upserted_count += 1;
                                    acc.upserted_ids.push(bson_to_canonical_string(&id)?);
                                }
                                r.modified_count
                            }
                            WriteOp::DeleteOne(filter, options) => {
                                let r = c.delete_one(filter).with_options(options).await?;
                                acc.deleted_count += r.deleted_count;
                                r.deleted_count
                            }
                            WriteOp::DeleteMany(filter, options) => {
                                let entry = doc! { "q": filter, "limit": 0 };
                                let r = run_many(&h, &db, &c, many_command("delete", &coll, "deletes", entry, options, h.remaining_ms())).await?;
                                acc.deleted_count += count_of(&r, "n");
                                count_of(&r, "n")
                            }
                        };
                        Ok(Some(count))
                    })
                    .await;
                    // One audit line per write op, success or failure.
                    audit_write(&h, op_name, &ns, op_filter.as_ref(), &step.as_ref().map(|c| *c));
                    let step = step.map(|_| ());

                    if let Err(e) = step {
                        // Stop and the timeout end the batch even when it is unordered.
                        if ordered || h.interrupted() {
                            return Err(e);
                        }
                        // NOTE: on a mid-op driver failure, counts/ids for the partially-applied op are lost to the error path — acceptable for v1.
                        first_err.get_or_insert(e);
                    }
                }

                if let Some(e) = first_err {
                    return Err(e);
                }
                Ok::<String, crate::error::AppError>(acc.build_ack())
            })
        },
    )?;
    ctx.globals().set("__write", f)?;
    Ok(())
}

#[cfg(test)]
mod prelude_write_tests {
    use rquickjs::{Context, Runtime};

    const PRELUDE: &str = include_str!("../prelude.js");

    const STUBS: &str = r#"
globalThis.__lastWriteOps = null;
globalThis.__write = function(db, coll, ops){ __lastWriteOps = ops; return JSON.stringify({acknowledged:true,insertedCount:{$numberLong:"1"},matchedCount:{$numberLong:"0"},modifiedCount:{$numberLong:"0"},upsertedCount:{$numberLong:"0"},deletedCount:{$numberLong:"0"},insertedIds:[],upsertedIds:[]}); };
globalThis.__lastCmd = null;
globalThis.__runCommand = function(db, cmd){ __lastCmd = cmd; return JSON.stringify({ok:1, value:null}); };
globalThis.__cursorCommand = function(db, cmd){ __lastCmd = cmd; return JSON.stringify({handle:1, rows:[], exhausted:true}); };
globalThis.__print = function(){};
globalThis.__DBNAME = "testdb";
globalThis.__find = function(){ throw new Error("no read in write test"); };
globalThis.__aggregate = function(){ throw new Error("no read in write test"); };
globalThis.__count = function(){ throw new Error("no read in write test"); };
globalThis.__distinct = function(){ throw new Error("no read in write test"); };
globalThis.__listCollections = function(){ throw new Error("no read in write test"); };
globalThis.__cursorFetch = function(){ throw new Error("no read in write test"); };
globalThis.__cursorClose = function(){};
"#;

    fn eval_capture_write(user_js: &str) -> String {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(user_js).unwrap();
            let ops: rquickjs::String = ctx.eval("__lastWriteOps || \"\"").unwrap();
            ops.to_string().unwrap()
        })
    }

    fn eval_capture_run_command(user_js: &str) -> String {
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            ctx.eval::<(), _>(STUBS).unwrap();
            ctx.eval::<(), _>(PRELUDE).unwrap();
            ctx.eval::<(), _>(user_js).unwrap();
            let cmd: rquickjs::String = ctx.eval("__lastCmd || \"\"").unwrap();
            cmd.to_string().unwrap()
        })
    }

    #[test]
    fn write_op_payloads_carry_op_kind_and_flags() {
        // insertOne: single op, default-ordered, payload preserves the document.
        let ins = eval_capture_write(r#"db.c.insertOne({a:1})"#);
        assert!(ins.contains(r#""op":"insertOne""#));
        assert!(ins.contains(r#""ordered":true"#) || !ins.contains("ordered"));
        assert!(ins.contains(r#""a":1"#));
        // updateOne threads the upsert flag through.
        let upd = eval_capture_write(r#"db.c.updateOne({a:1},{$set:{b:2}},{upsert:true})"#);
        assert!(upd.contains(r#""op":"updateOne""#));
        assert!(upd.contains(r#""upsert":true"#));
    }

    #[test]
    fn bulk_builder_preserves_order_and_ordered_flag() {
        // ordered bulk: ops appear in insertion order, ordered:true.
        let ordered = eval_capture_write(
            r#"var b=db.c.initializeOrderedBulkOp();b.insert({a:1});b.find({a:1}).updateOne({$set:{a:2}});b.find({a:2}).remove();b.execute()"#,
        );
        assert!(ordered.contains(r#""ordered":true"#));
        let i_ins = ordered.find("insertOne").unwrap();
        let i_upd = ordered.find("updateOne").unwrap();
        let i_del = ordered.find("deleteMany").unwrap();
        assert!(i_ins < i_upd && i_upd < i_del);
        // unordered bulk flips the flag.
        let unordered = eval_capture_write(
            r#"var b=db.c.initializeUnorderedBulkOp();b.insert({a:1});b.execute()"#,
        );
        assert!(unordered.contains(r#""ordered":false"#));
    }

    /// DDL / index / findAndModify prelude helpers each build the documented command document.
    /// Table-driven: one row per helper, asserting the substrings that must appear in the command.
    #[test]
    fn prelude_helpers_build_expected_command_shapes() {
        let cases: &[(&str, &[&str])] = &[
            (
                r#"db.c.createIndex({a:1},{name:"a_1",unique:true})"#,
                &[r#""createIndexes":"c""#, r#""name":"a_1""#, r#""unique":true"#],
            ),
            (r#"db.c.dropIndex("a_1")"#, &[r#""dropIndexes":"c""#, r#""index":"a_1""#]),
            (r#"db.c.getIndexes()"#, &[r#""listIndexes":"c""#]),
            (r#"db.c.hideIndex("a_1")"#, &[r#""collMod":"c""#, r#""hidden":true"#]),
            (r#"db.c.reIndex()"#, &[r#""reIndex":"c""#]),
            (r#"db.c.drop()"#, &[r#""drop":"c""#]),
            (
                r#"db.c.renameCollection("c2", true)"#,
                &[r#""renameCollection":"testdb.c""#, r#""to":"testdb.c2""#, r#""dropTarget":true"#],
            ),
        ];
        for (script, expected) in cases {
            let cmd = eval_capture_run_command(script);
            for needle in *expected {
                assert!(cmd.contains(needle), "`{script}` command missing `{needle}`, got: {cmd}");
            }
        }
        // findOneAndDelete uses the find-and-modify command (casing tolerant) with remove:true.
        let fam = eval_capture_run_command(r#"db.c.findOneAndDelete({a:1})"#);
        assert!(fam.contains(r#""findAndModify""#) || fam.contains(r#""findandmodify""#));
        assert!(fam.contains(r#""remove":true"#));
        // createIndex key may serialize as either plain or ExtJSON int.
        let ci = eval_capture_run_command(r#"db.c.createIndex({a:1})"#);
        assert!(ci.contains(r#""key":{"a":1}"#) || ci.contains(r#""key":{"a":{"$numberInt":"1"}}"#));
    }
}

#[cfg(test)]
mod write_ops_tests {
    use super::*;

    #[test]
    fn ensure_writable_blocks_when_read_only() {
        assert!(ensure_writable(true).is_err());
        assert!(ensure_writable(false).is_ok());
    }

    #[test]
    fn parse_ordered_flag_and_op_kind() {
        // Default ordered:true, op materialized to the right WriteOp variant.
        let (ordered, ops) =
            parse_write_ops(r#"{"ops":[{"op":"deleteOne","filter":{"a":1}}]}"#).unwrap();
        assert!(ordered);
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0], WriteOp::DeleteOne(..)));
        // Explicit ordered:false honored.
        let (ordered, _) =
            parse_write_ops(r#"{"ordered":false,"ops":[{"op":"insertOne","document":{}}]}"#)
                .unwrap();
        assert!(!ordered);
    }

    #[test]
    fn write_options_and_update_pipelines_reach_the_driver() {
        let (_, ops) = parse_write_ops(
            r#"{"ops":[{"op":"updateOne","filter":{},"update":[{"$set":{"a":1}}],"options":{"upsert":true,"arrayFilters":[{"x":1}],"collation":{"locale":"en","strength":2},"hint":"a_1"}},
                {"op":"deleteMany","filter":{"a":1},"options":{"collation":{"locale":"en"}}}]}"#,
        )
        .unwrap();
        let WriteOp::UpdateOne { update, options, .. } = &ops[0] else { panic!("expected updateOne") };
        assert!(matches!(update, UpdateModifications::Pipeline(p) if p.len() == 1));
        assert_eq!(options.upsert, Some(true));
        assert_eq!(options.array_filters.as_ref().map(Vec::len), Some(1));
        assert!(options.collation.is_some() && options.hint.is_some());
        let WriteOp::DeleteMany(_, options) = &ops[1] else { panic!("expected deleteMany") };
        assert!(options.contains_key("collation"));
        assert!(parse_write_ops(r#"{"ops":[{"op":"deleteMany","filter":{},"options":{"collation":5}}]}"#).is_err());
    }

    #[test]
    fn a_write_of_many_documents_carries_a_time_limit() {
        let options = doc! { "upsert": true, "comment": "x", "writeConcern": { "w": 1 }, "hint": "a_1" };
        let cmd = many_command("update", "c", "updates", doc! { "q": {}, "u": { "$inc": { "n": 1 } }, "multi": true }, options, 5000);
        assert_eq!(
            cmd,
            doc! { "update": "c", "updates": [{ "q": {}, "u": { "$inc": { "n": 1 } }, "multi": true, "upsert": true, "hint": "a_1" }], "comment": "x", "writeConcern": { "w": 1 }, "maxTimeMS": 5000i64 }
        );
    }

    #[test]
    fn insert_options_reach_the_driver() {
        let (_, ops) = parse_write_ops(r#"{"ordered":false,"ops":[{"op":"insertMany","documents":[{"a":1}],"options":{"writeConcern":{"w":3},"bypassDocumentValidation":true}}]}"#).unwrap();
        let WriteOp::InsertMany(_, o) = &ops[0] else { panic!("expected insertMany") };
        assert!(o.write_concern.is_some() && o.bypass_document_validation == Some(true) && o.ordered == Some(false));
    }

    #[test]
    fn parse_rejects_malformed_payloads() {
        assert!(parse_write_ops(r#"{"ops":[{"op":"frobnicate"}]}"#).is_err()); // unknown op
        assert!(parse_write_ops(r#"{"ops":{}}"#).is_err()); // ops not an array
        // insertMany element that is not a document
        assert!(parse_write_ops(r#"{"ops":[{"op":"insertMany","documents":[{"a":1},2]}]}"#).is_err());
    }

    #[test]
    fn build_ack_serializes_counts_and_both_id_arrays() {
        let mut a = WriteAccum {
            inserted_count: 2,
            matched_count: 1,
            modified_count: 1,
            deleted_count: 3,
            upserted_count: 1,
            ..Default::default()
        };
        a.inserted_ids.push(r#"{"$oid":"507f1f77bcf86cd799439011"}"#.into());
        a.upserted_ids.push(r#"{"$oid":"aabbccddeeff001122334455"}"#.into());
        let json = a.build_ack();
        assert!(json.contains(r#""insertedCount":{"$numberLong":"2"}"#));
        assert!(json.contains(r#""deletedCount":{"$numberLong":"3"}"#));
        assert!(json.contains(r#""upsertedCount":{"$numberLong":"1"}"#));
        assert!(json.contains(r#""$oid":"507f1f77bcf86cd799439011""#));
        assert!(json.contains(r#""$oid":"aabbccddeeff001122334455""#));
        assert!(json.contains(r#""upsertedIds""#));
    }
}
