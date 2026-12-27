//! Guards against scripts silently touching the wrong documents or losing BSON types.
use rquickjs::{CatchResultExt, Context, Runtime};

const PRELUDE: &str = include_str!("../prelude.js");

const STUBS: &str = r#"
globalThis.__CAP = 2;
globalThis.__sent = null;
globalThis.__opts = null;
globalThis.__ack = JSON.stringify({acknowledged:true,insertedIds:[],upsertedIds:[]});
globalThis.__write = function(db, coll, ops){ __sent = ops; return __ack; };
globalThis.__runCommand = function(db, cmd){ __sent = cmd; return JSON.stringify({ok:1, value:null}); };
globalThis.__adminCommand = globalThis.__runCommand;
globalThis.__find = function(db, coll, q, o){
  __sent = q; __opts = o;
  return JSON.stringify({handle:1, rows:[{n:{$numberInt:"1"}},{n:{$numberInt:"2"}}], exhausted:false, bytes:10});
};
globalThis.__aggregate = globalThis.__find;
globalThis.__cursorFetch = function(){
  return JSON.stringify({rows:[{n:{$numberInt:"3"}},{n:{$numberInt:"4"}}], exhausted:true, bytes:10});
};
globalThis.__cursorClose = function(){};
globalThis.__count = function(db, coll, q){ __sent = q; return JSON.stringify({$numberLong:"0"}); };
globalThis.__distinct = function(){ return "[]"; };
globalThis.__listCollections = function(){ return "[]"; };
globalThis.__print = function(){};
globalThis.__DBNAME = "testdb";
"#;

/// Runs `js` then returns `String(expr)`, or `Err(message)` when the script throws.
fn run(js: &str, expr: &str) -> Result<String, String> {
    let rt = Runtime::new().unwrap();
    let ctx = Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        ctx.eval::<(), _>(STUBS).unwrap();
        ctx.eval::<(), _>(PRELUDE).unwrap();
        ctx.eval::<(), _>(js).catch(&ctx).map_err(|e| e.to_string())?;
        ctx.eval::<String, _>(format!("String({expr})")).catch(&ctx).map_err(|e| e.to_string())
    })
}

fn sent(js: &str) -> String {
    run(js, "__sent").unwrap()
}

#[test]
fn undefined_filter_values_are_sent_as_null_not_dropped() {
    for js in [
        "db.c.deleteMany({a: undefined})",
        "db.c.updateMany({a: undefined}, {$set: {b: 1}})",
        "db.c.find({a: undefined}).toArray()",
        "db.c.countDocuments({a: undefined})",
        "db.c.findOneAndDelete({a: undefined})",
    ] {
        let s = sent(js);
        assert!(s.contains(r#""a":null"#), "{js} sent {s}");
    }
}

#[test]
fn writes_without_a_filter_throw_before_reaching_the_host() {
    for call in [
        "deleteMany()", "deleteOne()", "deleteMany(null)", "remove()",
        "updateOne(undefined, {$set: {a: 1}})", "updateMany(null, {$set: {a: 1}})",
        "replaceOne(undefined, {a: 1})", "findOneAndDelete()",
        "findOneAndUpdate(undefined, {$set: {a: 1}})", "findAndModify({remove: true})",
        "bulkWrite([{deleteMany: {}}])", "initializeOrderedBulkOp().find()",
    ] {
        let got = run(
            &format!("var err = ''; try {{ db.c.{call}; }} catch (e) {{ err = e.message; }}"),
            "(__sent === null) + '|' + err",
        )
        .unwrap();
        assert!(got.starts_with("true|") && got.contains("filter"), "{call}: {got}");
    }
    assert!(sent("db.c.deleteMany({})").contains(r#""filter":{}"#), "an explicit empty filter stays allowed");
}

#[test]
fn native_js_values_keep_their_bson_type() {
    let cases = [
        ("new Date(1000)", r#"{"$date":{"$numberLong":"1000"}}"#),
        ("/^ab/i", r#"{"$regularExpression":{"pattern":"^ab","options":"i"}}"#),
        ("NaN", r#"{"$numberDouble":"NaN"}"#),
        ("Infinity", r#"{"$numberDouble":"Infinity"}"#),
        ("-Infinity", r#"{"$numberDouble":"-Infinity"}"#),
        ("ObjectId('507f1f77bcf86cd799439011')", r#"{"$oid":"507f1f77bcf86cd799439011"}"#),
        ("[undefined, new Date(5)]", r#"[null,{"$date":{"$numberLong":"5"}}]"#),
    ];
    for (value, expected) in cases {
        let s = sent(&format!("db.c.insertOne({{v: {value}}})"));
        assert!(s.contains(&format!(r#""v":{expected}"#)), "{value} sent {s}");
    }
}

#[test]
fn script_loops_see_every_document_past_the_display_cap() {
    for js in [
        "var n = db.c.find().toArray().length",
        "var n = 0; for (const d of db.c.find()) n++",
        "var n = 0; db.c.find().forEach(function () { n++; })",
        "var n = db.c.find().map(function (d) { return d; }).length",
    ] {
        assert_eq!(run(js, "n").unwrap(), "4", "{js}");
    }
}

#[test]
fn a_displayed_cursor_still_stops_at_the_cap() {
    let js = "var r = __finalize(db.c.find({}, {_id: 0}))";
    assert_eq!(run(js, "r.rows.length + '|' + r.capped").unwrap(), "2|true");
}

#[test]
fn numbers_read_from_documents_support_arithmetic() {
    assert_eq!(run("var d = db.c.findOne()", "d.n + 1").unwrap(), "2");
    assert_eq!(run("var d = db.c.findOne()", "d.n === 1").unwrap(), "true");
}

#[test]
fn values_read_then_written_back_keep_their_bson_type() {
    let js = r#"
      globalThis.__find = function(){ return JSON.stringify({handle:1, exhausted:true, bytes:1, rows:[{
        i:{$numberInt:"1"}, l:{$numberLong:"9007199254740993"}, d:{$numberDouble:"1.0"},
        t:{$date:{$numberLong:"1000"}}, o:{$oid:"507f1f77bcf86cd799439011"}, m:{$numberDecimal:"1.10"}}]}); };
      db.c.insertOne(db.c.findOne());"#;
    let s = sent(js);
    for part in [
        r#""l":{"$numberLong":"9007199254740993"}"#,
        r#""d":{"$numberDouble":"1.0"}"#,
        r#""t":{"$date":{"$numberLong":"1000"}}"#,
        r#""o":{"$oid":"507f1f77bcf86cd799439011"}"#,
        r#""m":{"$numberDecimal":"1.10"}"#,
    ] {
        assert!(s.contains(part), "missing {part} in {s}");
    }
}

#[test]
fn dates_read_from_documents_have_date_methods() {
    let js = r#"globalThis.__find = function(){ return JSON.stringify({handle:1, exhausted:true, bytes:1, rows:[{t:{$date:{$numberLong:"1000"}}}]}); };
      var d = db.c.findOne();"#;
    assert_eq!(run(js, "d.t.getTime()").unwrap(), "1000");
}

#[test]
fn aggregate_options_reach_the_host() {
    let o = run("db.c.aggregate([], {allowDiskUse: true, maxTimeMS: 5}).toArray()", "__opts").unwrap();
    assert!(o.contains(r#""allowDiskUse":true"#) && o.contains(r#""maxTimeMS":5"#), "{o}");
}
