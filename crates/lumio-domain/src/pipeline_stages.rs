//! Converts between a Query tab's aggregate script and the Pipeline Tree editor's stage list.
//! Parsing is all-or-nothing: anything the mongosh-literal parser can't handle, or that isn't a
//! single bare `aggregate([...])` call, fails — callers fall back to script-only editing.
//! Port of `pipelineStages.ts`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::js::{is_js_whitespace, stringify, stringify_pretty};
use crate::mongo_ops::PIPELINE_STAGES;
use crate::mongosh_literal::parse_fixed_value;
use crate::query_statement::method_head_at_byte;

#[derive(Debug, Clone, PartialEq)]
pub struct StageEntry {
    /// Stable across edits/reorders (list key, preview cache key).
    pub id: String,
    /// Operator name including the `$`, e.g. `$match`.
    pub name: String,
    pub body: Value,
    /// false = kept in the builder but left out of the script.
    pub enabled: bool,
}

static NEXT_STAGE_ID: AtomicU64 = AtomicU64::new(0);

/// A fresh, process-unique stage id.
pub fn new_stage_id() -> String {
    format!("stage-{}", NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed))
}

/// `{ "$match": {...} }` → (name, body); `None` unless a single-key object naming a known stage.
fn pipeline_element_to_entry(raw: &Value) -> Option<(String, Value)> {
    let o = raw.as_object()?;
    if o.len() != 1 {
        return None;
    }
    let (k, v) = o.iter().next()?;
    PIPELINE_STAGES.iter().any(|s| s.label == k).then(|| (k.clone(), v.clone()))
}

/// What the `aggregate` call runs on, written back as it was.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PipelineTarget {
    /// `getSiblingDB("…")`; `None` = the tab's database.
    pub db: Option<String>,
    pub coll: String,
    /// The second argument as written, e.g. `{ allowDiskUse: true }`.
    pub options: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPipeline {
    pub target: PipelineTarget,
    pub stages: Vec<StageEntry>,
}

/// A disabled stage in the script: this prefix, then the stage as one line of JSON.
const OFF: &str = "// off: ";

static SIBLING_DB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"getSiblingDB\(\s*["']([^"']*)["']"#).expect("valid regex"));

fn skip_ws(text: &str, at: usize) -> usize {
    text.len() - text[at..].trim_start_matches(is_js_whitespace).len()
}

/// The stage array starting at byte `at` and the offset after its `]`.
fn parse_stage_list(text: &str, at: usize) -> Option<(Vec<StageEntry>, usize)> {
    let mut i = skip_ws(text, at);
    text[i..].strip_prefix('[')?;
    i += 1;
    let mut stages = Vec::new();
    let mut need_comma = false;
    loop {
        i = skip_ws(text, i);
        let rest = &text[i..];
        if rest.starts_with(']') {
            return Some((stages, i + 1));
        }
        if let Some(off) = rest.strip_prefix(OFF) {
            let line = off.lines().next().unwrap_or("");
            let (name, body) = pipeline_element_to_entry(&serde_json::from_str(line.trim()).ok()?)?;
            stages.push(StageEntry { id: new_stage_id(), name, body, enabled: false });
            i += OFF.len() + line.len();
        } else if need_comma {
            rest.strip_prefix(',')?;
            i += 1;
            need_comma = false;
        } else {
            let p = parse_fixed_value(text, i)?;
            let (name, body) = pipeline_element_to_entry(&p.value)?;
            stages.push(StageEntry { id: new_stage_id(), name, body, enabled: true });
            i = p.end;
            need_comma = true;
        }
    }
}

/// Target and stages from a script that is only a single `db…aggregate([...])` call whose
/// pipeline the mongosh-literal parser accepts; `None` otherwise.
pub fn parse_pipeline_from_script(script: &str) -> Option<ParsedPipeline> {
    if crate::js::trim(script).is_empty() {
        return None;
    }
    let head = method_head_at_byte(script, script.len())?;
    if head.method != "aggregate" || !crate::js::trim(&script[..head.start]).is_empty() {
        return None; // anything before the call — reject rather than silently ignore it
    }
    let chain = &script[head.start..head.arg_open];
    if chain.contains('\\') {
        return None; // an escaped name: not worth guessing
    }
    let (stages, end) = parse_stage_list(script, head.arg_open + 1)?;
    let mut at = skip_ws(script, end);
    let mut options = None;
    if script[at..].starts_with(',') {
        let from = skip_ws(script, at + 1);
        let p = parse_fixed_value(script, from)?;
        p.value.as_object()?;
        options = Some(script[from..p.end].to_string());
        at = skip_ws(script, p.end);
    }
    let rest = script[at..].strip_prefix(')')?;
    if !rest.trim_start_matches(|c| is_js_whitespace(c) || c == ';').is_empty() {
        return None;
    }
    let db = SIBLING_DB.captures_iter(chain).last().map(|c| c[1].to_string());
    Some(ParsedPipeline { target: PipelineTarget { db, coll: head.coll, options }, stages })
}

fn stage_value(s: &StageEntry) -> Value {
    let mut m = Map::new();
    m.insert(s.name.clone(), s.body.clone());
    Value::Object(m)
}

fn enabled_pipeline(stages: &[StageEntry]) -> Value {
    Value::Array(stages.iter().filter(|s| s.enabled).map(stage_value).collect())
}

/// Runnable script text from a stage list — the inverse of [`parse_pipeline_from_script`].
pub fn stages_to_script(target: &PipelineTarget, stages: &[StageEntry]) -> String {
    let quoted = |s: &str| stringify(&Value::from(s));
    let last_enabled = stages.iter().rposition(|s| s.enabled);
    let lines: Vec<String> = stages
        .iter()
        .enumerate()
        .map(|(i, s)| match s.enabled {
            false => format!("  {OFF}{}\n", stringify(&stage_value(s))),
            true => {
                let body = stringify_pretty(&stage_value(s)).replace('\n', "\n  ");
                format!("  {body}{}\n", if last_enabled == Some(i) { "" } else { "," })
            }
        })
        .collect();
    let list = if lines.is_empty() { "[]".to_string() } else { format!("[\n{}]", lines.concat()) };
    let db = target.db.as_ref().map(|d| format!(".getSiblingDB({})", quoted(d))).unwrap_or_default();
    let options = target.options.as_ref().map(|o| format!(", {o}")).unwrap_or_default();
    format!("db{db}.getCollection({}).aggregate(\n{list}{options}\n)", quoted(&target.coll))
}

/// Default body when the user picks a stage operator from "Add stage": valid where it can be, and in
/// a shape the stage's form can show.
pub fn default_stage_body(name: &str) -> Value {
    match name {
        "$limit" | "$skip" => Value::from(10),
        "$count" => "total".into(),
        "$unwind" | "$sortByCount" | "$replaceWith" => "$field".into(),
        "$sample" => json!({ "size": 10 }),
        "$out" => "REPLACE_WITH_COLLECTION_NAME".into(),
        "$merge" => json!({ "into": "REPLACE_WITH_COLLECTION_NAME" }),
        "$replaceRoot" => json!({ "newRoot": "$field" }),
        "$unset" => "field".into(),
        "$group" => json!({ "_id": null, "count": { "$sum": 1 } }),
        "$sort" => json!({ "_id": 1 }),
        "$project" => json!({ "_id": 1 }),
        "$addFields" | "$set" => json!({ "newField": null }),
        "$lookup" => json!({ "from": "", "localField": "", "foreignField": "", "as": "" }),
        "$unionWith" => json!({ "coll": "", "pipeline": [] }),
        "$graphLookup" => json!({ "from": "", "startWith": "$field", "connectFromField": "", "connectToField": "", "as": "" }),
        "$bucket" => json!({ "groupBy": "$field", "boundaries": [0, 100, 1000], "default": "other" }),
        "$bucketAuto" => json!({ "groupBy": "$field", "buckets": 5 }),
        "$facet" => json!({ "all": [] }),
        _ => Value::Object(Map::new()),
    }
}

/// A body with a name still to fill in (a new `$lookup`, `$unionWith`…): the server would refuse it.
pub fn is_incomplete_stage(name: &str, body: &Value) -> bool {
    let blank = |k: &str| body.get(k).and_then(Value::as_str) == Some("");
    matches!(name, "$lookup" | "$graphLookup" | "$unionWith") && ["from", "localField", "foreignField", "as", "coll", "connectFromField", "connectToField"].iter().any(|k| blank(k))
}

/// The enabled stages as a pretty-printed pipeline array ("Copy pipeline").
pub fn pipeline_to_json(stages: &[StageEntry]) -> String {
    stringify_pretty(&enabled_pipeline(stages))
}

/// Whether `body` is still exactly the freshly-added default for stage `name` (so changing the
/// operator needs no confirm). Compared as serialized JSON, key order included, like 0.6.0.
pub fn is_default_stage_body(name: &str, body: &Value) -> bool {
    stringify(body) == stringify(&default_stage_body(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(coll: &str) -> PipelineTarget {
        PipelineTarget { coll: coll.into(), ..Default::default() }
    }
    fn parse(s: &str) -> Option<ParsedPipeline> {
        parse_pipeline_from_script(s)
    }
    fn pairs(p: &ParsedPipeline) -> Vec<(String, Value)> {
        p.stages.iter().map(|s| (s.name.clone(), s.body.clone())).collect()
    }
    fn entry(id: &str, name: &str, body: Value) -> StageEntry {
        StageEntry { id: id.into(), name: name.into(), body, enabled: true }
    }

    #[test]
    fn parses_a_pure_aggregate_call() {
        let r = parse("db.getCollection(\"orders\").aggregate([\n  { \"$match\": { \"status\": \"shipped\" } },\n  { \"$limit\": 10 }\n])")
            .unwrap();
        assert_eq!(r.target.coll, "orders");
        assert_eq!(pairs(&r), [("$match".into(), json!({"status": "shipped"})), ("$limit".into(), json!(10))]);
        assert_ne!(r.stages[0].id, r.stages[1].id);
    }
    #[test]
    fn parses_constructor_call_literals() {
        let r = parse(r#"db.c.aggregate([{ "$match": { "_id": ObjectId("507f191e810c19729de860ea") } }])"#).unwrap();
        assert_eq!(r.stages[0].body, json!({"_id": {"$oid": "507f191e810c19729de860ea"}}));
    }
    #[test]
    fn parses_a_get_sibling_db_chain() {
        let r = parse(r#"db.getSiblingDB("other").getCollection("orders").aggregate([{ "$match": { "a": 1 } }])"#).unwrap();
        assert_eq!(r.target.coll, "orders");
        assert_eq!(pairs(&r), [("$match".into(), json!({"a": 1}))]);
        assert_eq!(r.target.db.as_deref(), Some("other"));
        let back = stages_to_script(&r.target, &r.stages);
        assert!(back.starts_with("db.getSiblingDB(\"other\").getCollection(\"orders\").aggregate("), "{back}");
    }
    #[test]
    fn options_and_disabled_stages_survive_the_round_trip() {
        let r = parse("db.o.aggregate([{ $match: { a: 1 } }, { $limit: 5 }], { allowDiskUse: true });").unwrap();
        assert_eq!(r.target.options.as_deref(), Some("{ allowDiskUse: true }"));
        for off in [[true, false], [false, true], [true, true]] {
            let mut stages = r.stages.clone();
            stages.iter_mut().zip(off).for_each(|(s, off)| s.enabled = !off);
            let text = stages_to_script(&r.target, &stages);
            let back = parse(&text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(back.target, r.target);
            assert_eq!(pairs(&back), pairs(&r));
            assert_eq!(back.stages.iter().map(|s| !s.enabled).collect::<Vec<_>>(), off, "{text}");
        }
        assert_eq!(parse("db.o.aggregate([{ $limit: 5 }], 3)"), None);
        assert_eq!(parse("db.o.aggregate([{ $limit: 5 } { $skip: 1 }])"), None);
        assert_eq!(parse("db.o.aggregate([ // why\n{ $limit: 5 }])"), None, "a comment would be lost");
        assert_eq!(parse(&stages_to_script(&on("o"), &[])).unwrap().stages, []);
    }
    #[test]
    fn blank_names_are_incomplete() {
        assert!(is_incomplete_stage("$lookup", &default_stage_body("$lookup")));
        assert!(!is_incomplete_stage("$lookup", &json!({"from": "a", "localField": "b", "foreignField": "c", "as": "d"})));
        assert!(!is_incomplete_stage("$match", &json!({"from": ""})));
    }
    #[test]
    fn fails_for_a_non_aggregate_script() {
        assert_eq!(parse(r#"db.c.find({ "a": 1 })"#), None);
    }
    #[test]
    fn fails_with_more_than_the_single_call() {
        assert_eq!(parse("const x = 1;\ndb.c.aggregate([{ \"$match\": {} }])"), None);
    }
    #[test]
    fn fails_when_an_element_is_not_a_single_known_stage() {
        assert_eq!(parse(r#"db.c.aggregate([{ "$match": {}, "$limit": 1 }])"#), None);
        assert_eq!(parse(r#"db.c.aggregate([{ "$notAStage": {} }])"#), None);
    }
    #[test]
    fn fails_on_an_empty_script() {
        assert_eq!(parse(""), None);
    }

    #[test]
    fn regenerates_runnable_script_text() {
        let stages = [entry("s1", "$match", json!({"status": "shipped"})), entry("s2", "$limit", json!(10))];
        let expected = format!(
            "db.getCollection(\"orders\").aggregate(\n{}\n)",
            serde_json::to_string_pretty(&json!([{"$match": {"status": "shipped"}}, {"$limit": 10}])).unwrap()
        );
        assert_eq!(stages_to_script(&on("orders"), &stages), expected);
    }
    #[test]
    fn round_trips_through_parse() {
        let script = stages_to_script(&on("orders"), &[entry("s1", "$sort", json!({"createdAt": -1}))]);
        assert_eq!(pairs(&parse(&script).unwrap()), [("$sort".into(), json!({"createdAt": -1}))]);
    }

    #[test]
    fn seeds_scalar_defaults() {
        assert_eq!(default_stage_body("$limit"), json!(10));
        assert_eq!(default_stage_body("$count"), json!("total"));
    }
    #[test]
    fn seeds_an_empty_object_for_object_stages() {
        assert_eq!(default_stage_body("$match"), json!({}));
    }
    #[test]
    fn seeds_an_unambiguous_placeholder_for_out() {
        assert_eq!(default_stage_body("$out"), json!("REPLACE_WITH_COLLECTION_NAME"));
    }

    #[test]
    fn default_body_is_detected() {
        assert!(is_default_stage_body("$match", &json!({})));
        assert!(is_default_stage_body("$limit", &json!(10)));
        assert!(is_default_stage_body("$sample", &json!({"size": 10})));
    }
    #[test]
    fn edited_body_is_not_default() {
        assert!(!is_default_stage_body("$match", &json!({"status": "shipped"})));
        assert!(!is_default_stage_body("$limit", &json!(25)));
    }

    // Rust-only: disabled stages are left out of the script and the copied pipeline.
    #[test]
    fn disabled_stages_are_skipped() {
        let mut s = entry("s2", "$limit", json!(1));
        s.enabled = false;
        let stages = [entry("s1", "$match", json!({})), s];
        assert_eq!(serde_json::from_str::<Value>(&pipeline_to_json(&stages)).unwrap(), json!([{"$match": {}}]));
    }
}

#[cfg(test)]
mod now_tests {
    use super::*;

    #[test]
    fn a_pipeline_with_the_current_time_stays_a_script() {
        assert!(parse_pipeline_from_script("db.o.aggregate([{ $match: { exp: { $lt: ISODate() } } }])").is_none());
        assert!(parse_pipeline_from_script("db.o.aggregate([{ $match: { exp: { $lt: ISODate('2024-01-01T00:00:00Z') } } }])").is_some());
    }
}
