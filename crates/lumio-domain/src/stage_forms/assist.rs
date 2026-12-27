//! Builder assistance: stage picker categories, "what next" suggestions, templates and warnings.
//! Ports of `catalog.ts`, `nextSteps.ts`, `templates.ts`, `warnings.ts`.

use serde_json::{json, Map, Value};

use crate::js::{js_number_value, js_to_number};
use crate::pipeline_stages::StageEntry;

/// A stage without builder identity: operator name + body.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    pub name: String,
    pub body: Value,
}

fn st(name: &str, body: Value) -> Stage {
    Stage { name: name.into(), body }
}

/// The stage picker's grouping (key = i18n suffix), in the order people reach for them.
pub const STAGE_CATEGORIES: &[(&str, &[&str])] = &[
    ("filter", &["$match", "$sort", "$limit", "$skip", "$sample", "$geoNear", "$redact"]),
    ("reshape", &["$project", "$addFields", "$set", "$unset", "$replaceRoot", "$replaceWith", "$unwind", "$fill", "$densify"]),
    ("group", &["$group", "$sortByCount", "$count", "$bucket", "$bucketAuto", "$setWindowFields", "$facet"]),
    ("join", &["$lookup", "$graphLookup", "$unionWith"]),
    ("output", &["$out", "$merge"]),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub label: String,
    pub stage: Stage,
}

fn group_step() -> Step {
    Step { label: "Group ($group)".into(), stage: st("$group", json!({ "_id": null, "count": { "$sum": 1 } })) }
}
fn limit10() -> Step {
    Step { label: "Limit 10".into(), stage: st("$limit", json!(10)) }
}

fn unwind_path(body: &Value) -> Option<String> {
    let p = match body {
        Value::String(s) => s.as_str(),
        Value::Object(o) => o.get("path")?.as_str()?,
        _ => return None,
    };
    (p.chars().count() > 1 && p.starts_with('$')).then(|| p[1..].to_string())
}

/// Suggested "what next" chips from the pipeline's last stage (`None` = empty pipeline).
pub fn next_steps(last: Option<(&str, &Value)>) -> Vec<Step> {
    let Some((name, body)) = last else {
        return vec![Step { label: "Filter ($match)".into(), stage: st("$match", json!({})) }, group_step()];
    };
    match name {
        "$match" => vec![group_step(), Step { label: "Sort".into(), stage: st("$sort", json!({ "_id": 1 })) }],
        "$group" => {
            let first = body.as_object().and_then(|o| o.keys().find(|k| *k != "_id")).map_or("_id", String::as_str);
            let mut sort = Map::new();
            sort.insert(first.to_string(), json!(-1));
            vec![Step { label: format!("Sort by {first} ↓"), stage: st("$sort", Value::Object(sort)) }, limit10()]
        }
        "$lookup" => match body.get("as").and_then(Value::as_str).filter(|a| !a.is_empty() && body.is_object()) {
            Some(as_) => vec![Step { label: format!("Unwind {as_}"), stage: st("$unwind", Value::from(format!("${as_}"))) }],
            None => vec![limit10()],
        },
        "$unwind" => match unwind_path(body) {
            None => vec![limit10()],
            Some(p) => vec![Step {
                label: format!("Group by {p}"),
                stage: st("$group", json!({ "_id": format!("${p}"), "count": { "$sum": 1 } })),
            }],
        },
        "$limit" | "$count" | "$out" | "$merge" => Vec::new(),
        _ => vec![limit10()],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateId {
    CountBy,
    TopN,
    SumPerMonth,
    Join,
    Duplicates,
    Latest,
    Distinct,
    CountPerDay,
}

/// Expands a template (answers to its 1-2 questions, by name) into concrete stages. Missing
/// answers are empty strings; `n` is read with JS `Number()` (missing → NaN → `null`). `topN`'s
/// optional `by` is accepted but unused: ranking is always by the group count.
pub fn expand_template(id: TemplateId, args: &[(&str, &str)]) -> Vec<Stage> {
    let s = |k: &str| args.iter().find(|(n, _)| *n == k).map_or("", |(_, v)| *v).to_string();
    let n = || js_number_value(args.iter().find(|(k, _)| *k == "n").map_or(f64::NAN, |(_, v)| js_to_number(v)));
    let d = |k: &str| format!("${}", s(k));
    match id {
        TemplateId::CountBy => vec![
            st("$group", json!({ "_id": d("field"), "count": { "$sum": 1 } })),
            st("$sort", json!({ "count": -1 })),
        ],
        TemplateId::TopN => vec![
            st("$group", json!({ "_id": d("field"), "count": { "$sum": 1 } })),
            st("$sort", json!({ "count": -1 })),
            st("$limit", n()),
        ],
        TemplateId::SumPerMonth => vec![
            st(
                "$group",
                json!({ "_id": { "$dateToString": { "format": "%Y-%m", "date": d("dateField") } }, "total": { "$sum": d("valueField") } }),
            ),
            st("$sort", json!({ "_id": 1 })),
        ],
        TemplateId::Join => vec![
            st("$lookup", json!({ "from": s("from"), "localField": s("localField"), "foreignField": s("foreignField"), "as": s("as") })),
            st("$unwind", json!({ "path": d("as"), "preserveNullAndEmptyArrays": true })),
        ],
        TemplateId::Duplicates => vec![
            st("$group", json!({ "_id": d("field"), "count": { "$sum": 1 }, "ids": { "$push": "$_id" } })),
            st("$match", json!({ "count": { "$gt": 1 } })),
            st("$sort", json!({ "count": -1 })),
        ],
        TemplateId::Latest => {
            let mut sort = Map::new();
            sort.insert(s("dateField"), json!(-1));
            vec![st("$sort", Value::Object(sort)), st("$limit", n())]
        }
        TemplateId::Distinct => vec![st("$group", json!({ "_id": d("field") })), st("$sort", json!({ "_id": 1 }))],
        TemplateId::CountPerDay => vec![
            st(
                "$group",
                json!({ "_id": { "$dateToString": { "format": "%Y-%m-%d", "date": d("dateField") } }, "count": { "$sum": 1 } }),
            ),
            st("$sort", json!({ "_id": 1 })),
        ],
    }
}

/// Stages worth filtering before, that a filter may be able to move in front of.
const RESHAPE: &[&str] = &["$project", "$unwind", "$addFields", "$set", "$lookup"];

/// Fields a `$match` body tests; `None` when it holds anything that cannot be told (`$expr`, `$text`…).
fn match_fields(body: &Value, out: &mut Vec<String>) -> Option<()> {
    for (k, v) in body.as_object()? {
        match k.as_str() {
            "$and" | "$or" | "$nor" => {
                for part in v.as_array()? {
                    match_fields(part, out)?;
                }
            }
            k if k.starts_with('$') => return None,
            k => out.push(k.to_string()),
        }
    }
    Some(())
}

/// `a` and `b` are the same path, or one contains the other (array positions do not matter).
fn overlap(a: &str, b: &str) -> bool {
    let named = |p: &str| p.split('.').filter(|s| !s.bytes().all(|b| b.is_ascii_digit())).collect::<Vec<_>>().join(".");
    let (a, b) = (&named(a), &named(b));
    let under = |x: &str, y: &str| x.strip_prefix(y).is_some_and(|r| r.is_empty() || r.starts_with('.'));
    under(a, b) || under(b, a)
}

/// Whether a filter on `fields` selects the same documents before `s` as after it.
fn commutes(fields: &[String], s: &StageEntry) -> bool {
    let free = |changed: &str| !changed.is_empty() && !fields.iter().any(|f| overlap(f, changed));
    match s.name.as_str() {
        "$match" | "$sort" => true,
        "$addFields" | "$set" => s.body.as_object().is_some_and(|o| o.keys().all(|k| free(k))),
        "$unset" => match &s.body {
            Value::String(f) => free(f),
            Value::Array(a) => a.iter().all(|f| f.as_str().is_some_and(free)),
            _ => false,
        },
        "$lookup" => s.body.get("as").and_then(Value::as_str).is_some_and(free),
        "$unwind" => {
            let index_free = s.body.get("includeArrayIndex").is_none_or(|i| i.as_str().is_some_and(free));
            index_free && unwind_path(&s.body).is_some_and(|p| free(&p))
        }
        "$project" => {
            let Some(o) = s.body.as_object() else { return false };
            let on = |v: &Value| v.as_bool().or_else(|| v.as_f64().map(|n| n != 0.0));
            let id_off = o.get("_id").is_some_and(|v| on(v) == Some(false));
            let rest: Vec<(&String, &Value)> = o.iter().filter(|(k, _)| *k != "_id").collect();
            if (!rest.is_empty() || id_off) && rest.iter().all(|(_, v)| on(v) == Some(false)) {
                return o.iter().all(|(k, v)| on(v) == Some(true) || free(k));
            }
            // Kept as is: listed with 1 (or under a listed field), and never computed.
            fields.iter().all(|f| {
                let kept = |k: &str| f.strip_prefix(k).is_some_and(|r| r.is_empty() || r.starts_with('.'));
                (kept("_id") && !id_off && o.get("_id").is_none_or(|v| on(v) == Some(true))) || rest.iter().any(|(k, v)| kept(k) && on(v) == Some(true))
            })
        }
        _ => false,
    }
}

/// The first enabled `$match` that gives the same result in front of an earlier reshaping stage:
/// `(its index, the earliest index it can move to)`.
pub fn movable_match(stages: &[StageEntry]) -> Option<(usize, usize)> {
    stages.iter().enumerate().filter(|(_, s)| s.enabled && s.name == "$match").find_map(|(m, s)| {
        let mut fields = Vec::new();
        match_fields(&s.body, &mut fields)?;
        if fields.is_empty() {
            return None;
        }
        let mut to = None;
        for (i, before) in stages[..m].iter().enumerate().rev().filter(|(_, b)| b.enabled) {
            if !commutes(&fields, before) {
                break;
            }
            if RESHAPE.contains(&before.name.as_str()) {
                to = Some(i);
            }
        }
        to.map(|to| (m, to))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageWarning {
    /// Index into the given stage list.
    pub index: usize,
    /// i18n key suffix: `sort_after_limit`, `match_after_reshape`, `lookup_unindexed`,
    /// `writes_disable_preview`.
    pub key: &'static str,
}

/// Non-blocking warnings; disabled stages are ignored. `indexed_fields(coll)` = the fields with an
/// index in that collection, `None` when unknown.
pub fn stage_warnings(stages: &[StageEntry], indexed_fields: &dyn Fn(&str) -> Option<Vec<String>>) -> Vec<StageWarning> {
    let mut out = Vec::new();
    let movable = movable_match(stages).map(|(m, _)| m);
    let mut limited = false;
    for (index, s) in stages.iter().enumerate() {
        if !s.enabled {
            continue;
        }
        let n = s.name.as_str();
        // A $sort after a $limit only orders the survivors of the cut — rarely what's meant.
        if n == "$sort" && limited {
            out.push(StageWarning { index, key: "sort_after_limit" });
        }
        if n == "$limit" {
            limited = true;
        }
        if matches!(n, "$group" | "$sortByCount" | "$count") {
            limited = false;
        }
        if movable == Some(index) {
            out.push(StageWarning { index, key: "match_after_reshape" });
        }
        if n == "$lookup" {
            if let Some(o) = s.body.as_object() {
                if let (Some(from), Some(ff)) = (o.get("from").and_then(Value::as_str), o.get("foreignField").and_then(Value::as_str)) {
                    if ff != "_id" && indexed_fields(from).is_some_and(|idx| !idx.iter().any(|f| f == ff)) {
                        out.push(StageWarning { index, key: "lookup_unindexed" });
                    }
                }
            }
        }
        if n == "$out" || n == "$merge" {
            out.push(StageWarning { index, key: "writes_disable_preview" });
        }
    }
    out
}

#[cfg(test)]
mod overlap_tests {
    use super::overlap;

    #[test]
    fn array_positions_do_not_separate_paths() {
        assert!(overlap("items.0.price", "items.price"));
        assert!(overlap("items", "items.0"));
        assert!(!overlap("items.0.price", "items.qty"));
    }
}
