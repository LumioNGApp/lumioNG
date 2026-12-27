//! The safety rules of scripts, document saves and SQL files against a real server (`lumio_test` only):
//! `cargo test -p lumio-core script::live -- --ignored`.
use super::engine;
use super::outcome::{ResultDisplay, ScriptOutcome};
use crate::core::{Channel, State};
use crate::state::{AppState, Session};
use mongodb::bson::{doc, oid::ObjectId, Binary, Bson, DateTime, Document};
use mongodb::{Client, Collection};
use std::sync::Arc;

const DB: &str = "lumio_test";

async fn client() -> Client {
    let uri = std::env::var("LUMIO_TEST_MONGO_URI").unwrap_or_else(|_| "mongodb://localhost:27017".into());
    Client::with_uri_str(&uri).await.unwrap()
}

async fn fresh(client: &Client, name: &str, docs: Vec<Document>) -> Collection<Document> {
    let c = client.database(DB).collection::<Document>(name);
    c.drop().await.unwrap();
    if !docs.is_empty() {
        c.insert_many(docs).await.unwrap();
    }
    c
}

async fn run_with(client: &Client, js: &str, read_only: bool, timeout_ms: u64) -> ScriptOutcome {
    let (client, js, handle) = (client.clone(), js.to_string(), tokio::runtime::Handle::current());
    tokio::task::spawn_blocking(move || engine::run(client, handle, DB.into(), js, timeout_ms, 10, read_only, Arc::default(), None, Default::default())).await.unwrap()
}

/// The script's value as Canonical ExtJSON.
async fn value(client: &Client, js: &str) -> String {
    let o = run_with(client, js, false, 30_000).await;
    assert_eq!(o.error, None, "{js}");
    match o.result {
        ResultDisplay::Value { json } | ResultDisplay::Ack { json } => json,
        other => panic!("{js}: {other:?}"),
    }
}

fn every_type() -> Document {
    doc! {
        "_id": ObjectId::new(), "i": 1i32, "l": 9_007_199_254_740_993i64, "small_l": 5i64, "d": 1.0f64, "nan": f64::NAN, "nz": -0.0f64,
        "dec": Bson::Decimal128("1.10".parse().unwrap()), "s": "x\u{1F600}", "t": DateTime::from_millis(1_700_000_000_123), "old": DateTime::from_millis(-1),
        "b": Binary { subtype: mongodb::bson::spec::BinarySubtype::Generic, bytes: vec![0, 255, 7] }, "n": Bson::Null, "f": true,
        "re": Bson::RegularExpression(mongodb::bson::Regex { pattern: "^a/b".into(), options: "i".into() }),
        "ts": Bson::Timestamp(mongodb::bson::Timestamp { time: 7, increment: 2 }), "min": Bson::MinKey, "max": Bson::MaxKey,
        "a": [1i32, 2i64, 3.0f64, { "x": 1i64 }], "o": { "z": 1i32, "a": 2i64 },
    }
}

fn canonical(d: &Document) -> String {
    Bson::Document(d.clone()).into_canonical_extjson().to_string()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn a_document_read_and_written_back_is_unchanged() {
    let cl = client().await;
    let before = every_type();
    let c = fresh(&cl, "live_types", vec![before.clone()]).await;
    let out = fresh(&cl, "live_types_copy", vec![]).await;
    for js in [
        "db.live_types_copy.insertOne(db.live_types.findOne())",
        "db.live_types.find().forEach(d => db.live_types_copy.insertOne(d))",
        "db.live_types.aggregate([{$match: {}}]).toArray().forEach(d => db.live_types_copy.insertOne(d))",
    ] {
        out.delete_many(doc! {}).await.unwrap();
        value(&cl, &format!("{js}; 1")).await;
        assert_eq!(canonical(&out.find_one(doc! {}).await.unwrap().unwrap()), canonical(&before), "{js}");
    }
    value(&cl, "var d = db.live_types.findOne(); d.added = 1; db.live_types.replaceOne({_id: d._id}, d); 1").await;
    let mut want = before;
    want.insert("added", 1i32);
    assert_eq!(canonical(&c.find_one(doc! {}).await.unwrap().unwrap()), canonical(&want));
    c.drop().await.unwrap();
    out.drop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn script_reads_are_complete_and_native() {
    let cl = client().await;
    let c = fresh(&cl, "live_reads", (0..250i32).map(|i| doc! { "_id": i, "q": i64::from(i % 5), "p": 0.5, "t": DateTime::from_millis(i64::from(i) * 1000), "name": if i % 2 == 0 { "A" } else { "a" } }).collect()).await;
    for (js, want) in [
        ("db.live_reads.find().toArray().length", "250"),
        ("var n = 0; for (const d of db.live_reads.find()) n++; n", "250"),
        ("db.live_reads.find().sort({_id: -1}).skip(3).limit(20).toArray()[0]._id", "246"),
        ("db.live_reads.find({q: {$gt: 3}}).toArray().filter(d => d.q > 3 && d.q < 5).length", "50"),
        ("db.live_reads.find().toArray().reduce((s, d) => s + d.p, 0)", "125"),
        ("db.live_reads.distinct('q').reduce((s, v) => s + v, 0)", "10"),
        ("db.live_reads.countDocuments({q: 1})", "50"),
        ("db.live_reads.findOne({_id: 2}).t.getTime()", "2000"),
        ("db.live_reads.find({t: {$lt: new Date(5000)}}).toArray().length", "5"),
        ("db.live_reads.aggregate([{$match: {name: 'a'}}], {collation: {locale: 'en', strength: 2}}).toArray().length", "250"),
        ("db.live_reads.aggregate([{$group: {_id: '$q'}}], {allowDiskUse: true}).toArray().length", "5"),
        ("db.live_reads.find({name: /^A/i}).toArray().length", "250"),
        ("db.live_reads.find({missing: undefined}).toArray().length", "250"),
    ] {
        let v: serde_json::Value = serde_json::from_str(&value(&cl, js).await).unwrap();
        let n = v.as_f64().map(|n| n.to_string()).or_else(|| ["$numberInt", "$numberLong", "$numberDouble"].iter().find_map(|k| v[k].as_str().map(|s| s.trim_end_matches(".0").to_string())));
        assert_eq!(n.as_deref(), Some(want), "{js}: {v}");
    }
    c.drop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn nothing_is_written_by_mistake_or_on_a_read_only_session() {
    let cl = client().await;
    let c = fresh(&cl, "live_guard", (0..5i32).map(|i| doc! { "_id": i, "k": i }).collect()).await;
    let out = fresh(&cl, "live_guard_out", vec![]).await;
    for js in [
        "db.live_guard.deleteMany({k: undefined})",
        "var u; db.live_guard.deleteMany(u)",
        "db.live_guard.deleteMany()",
        "db.live_guard.updateMany(undefined, {$set: {k: 9}})",
        "db.live_guard.updateMany({k: undefined}, {$set: {k: 9}})",
    ] {
        run_with(&cl, js, false, 30_000).await;
        assert_eq!(c.count_documents(doc! { "k": { "$lt": 5 } }).await.unwrap(), 5, "{js}");
    }
    for js in [
        "db.live_guard.deleteOne({_id: 1})",
        "db.live_guard.aggregate([{$out: 'live_guard_out'}]).toArray()",
        "db.live_guard.aggregate([{$merge: {into: 'live_guard_out'}}]).toArray()",
        "db.runCommand({aggregate: 'live_guard', pipeline: [{$out: 'live_guard_out'}], cursor: {}})",
        "db.runCommand({delete: 'live_guard', deletes: [{q: {}, limit: 0}]})",
        "db.runCommand({findAndModify: 'live_guard', query: {_id: 1}, remove: true})",
        "db.adminCommand({renameCollection: 'lumio_test.live_guard', to: 'lumio_test.live_guard_out'})",
        "db.live_guard.drop()",
        "db.live_guard.createIndex({k: 1})",
        "db.dropDatabase()",
    ] {
        let o = run_with(&cl, js, true, 30_000).await;
        assert!(o.error.is_some(), "{js} must be refused");
    }
    assert_eq!((c.count_documents(doc! {}).await.unwrap(), out.count_documents(doc! {}).await.unwrap()), (5, 0));
    assert_eq!(c.list_index_names().await.unwrap(), ["_id_"]);
    c.drop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn a_script_past_its_time_stops_waiting_and_on_the_server() {
    let cl = client().await;
    let c = fresh(&cl, "live_slow", (0..50i32).map(|i| doc! { "_id": i }).collect()).await;
    let started = std::time::Instant::now();
    let o = run_with(&cl, "db.live_slow.find({$where: 'sleep(200) || true'}).toArray().length", false, 1_000).await;
    assert!(o.error.is_some() && started.elapsed().as_secs() < 5, "{:?} {:?}", o.error, started.elapsed());
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let ops = cl.database("admin").run_command(doc! { "currentOp": 1, "ns": "lumio_test.live_slow" }).await.unwrap();
    assert!(ops.get_array("inprog").unwrap().is_empty(), "{ops}");
    c.drop().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn a_save_is_refused_when_the_document_changed_meanwhile() {
    use crate::services::mutation::replace_document;
    let cl = client().await;
    let first = every_type();
    let c = fresh(&cl, "live_replace", vec![first.clone()]).await;
    let state = AppState::default();
    state.insert_session("s".into(), Session::new(cl.clone(), false, String::new(), String::new())).await;
    let id = first.get("_id").unwrap().clone().into_canonical_extjson().to_string();
    let edited = |d: &Document, v: i32| {
        let mut d = d.clone();
        d.insert("edited", v);
        canonical(&d)
    };
    let save = |doc: String, expected: Option<String>| replace_document("s".into(), DB.into(), "live_replace".into(), id.clone(), doc, expected, None, State::from(&state));
    save(edited(&first, 1), Some(canonical(&first))).await.expect("unchanged document saves");
    let e = save(edited(&first, 2), Some(canonical(&first))).await.unwrap_err();
    assert!(e.to_string().to_lowercase().contains("changed"), "{e}");
    assert_eq!(c.find_one(doc! {}).await.unwrap().unwrap().get_i32("edited"), Ok(1), "the other change survives");
    save(edited(&first, 3), None).await.expect("a confirmed overwrite");
    c.drop().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a MongoDB at LUMIO_TEST_MONGO_URI (default mongodb://localhost:27017)"]
async fn an_exported_sql_file_imports_back() {
    use crate::services::import_export::{export_sql_progress, ExportSource, InsertMode};
    use crate::sql_export::SqlDialect;
    let cl = client().await;
    let c = fresh(&cl, "live_sql", vec![
        doc! { "_id": 1i32, "name": "O'Neil \\ \"q\"", "note": "line1\nline2; -- x", "n": 2.5, "ok": true, "none": Bson::Null },
        doc! { "_id": 2i32, "name": "tiếng Việt", "note": "", "n": -7.0, "ok": false, "none": Bson::Null },
    ]).await;
    let state = AppState::default();
    state.insert_session("s".into(), Session::new(cl.clone(), false, String::new(), String::new())).await;
    for (dialect, name) in [(SqlDialect::Ansi, "ansi"), (SqlDialect::MySql, "mysql")] {
        let path = std::env::temp_dir().join(format!("lumio_live_{}_{name}.sql", std::process::id())).to_string_lossy().into_owned();
        export_sql_progress("s".into(), DB.into(), "live_sql".into(), ExportSource::find(None, Some(r#"{"_id":1}"#.into()), None), path.clone(), dialect, Channel::new(|_| {}), State::from(&state)).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let back = fresh(&cl, "live_sql_back", vec![]).await;
        let r = crate::services::sql::sql_import_commit("s".into(), DB.into(), path.clone(), vec!["live_sql".into()], Some("live_sql_back".into()), InsertMode::StopOnFirstError, Channel::new(|_| {}), State::from(&state)).await.unwrap();
        assert_eq!(r.tables.iter().map(|t| t.inserted).sum::<u64>(), 2, "{name}: {text}");
        for want in ["O'Neil \\ \"q\"", "tiếng Việt"] {
            assert!(back.find_one(doc! { "name": want }).await.unwrap().is_some(), "{name}: {want} in {text}");
        }
        assert!(back.find_one(doc! { "note": "line1\nline2; -- x" }).await.unwrap().is_some(), "{name}: {text}");
        back.drop().await.unwrap();
        let _ = std::fs::remove_file(&path);
    }
    c.drop().await.unwrap();
}
