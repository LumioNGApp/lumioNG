//! Field redaction for MCP results: values of fields whose name matches one of the user's patterns
//! are replaced with `"[redacted]"` at every depth before a document leaves the app.
//!
//! A pattern matches a whole field name, case-insensitively; `*` stands for any run of characters
//! (`*password*` catches `userPassword` and `password_hash`). Plain `password` matches only `password`.

use mongodb::bson::{Bson, Document};

pub const REDACTED: &str = "[redacted]";

/// Patterns used when the frontend sends none; mirrors `DEFAULT_REDACT_FIELDS` in `domain/mcp.ts`.
/// Wildcards catch the usual variants (`accessToken`, `clientSecret`, `passwordHash`, `userPassword`);
/// `ssn` stays exact because `*ssn*` would hide `className`.
pub const DEFAULT_REDACT_FIELDS: [&str; 8] =
    ["*password*", "*passwd*", "*secret*", "*token*", "*apikey*", "*api_key*", "*cardnumber*", "ssn"];

pub fn default_patterns() -> Vec<String> {
    DEFAULT_REDACT_FIELDS.iter().map(|s| s.to_string()).collect()
}

/// Case-insensitive whole-string match where `*` matches any (possibly empty) run of characters.
fn glob_match(pattern: &str, text: &str) -> bool {
    // Field names and patterns are almost always ASCII: match the bytes without allocating.
    if pattern.is_ascii() && text.is_ascii() {
        return glob_match_by(pattern.as_bytes(), text.as_bytes(), |a, b| a.eq_ignore_ascii_case(b), b'*');
    }
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    glob_match_by(&p, &t, |a, b| a == b, '*')
}

fn glob_match_by<T: Copy + PartialEq>(p: &[T], t: &[T], eq: impl Fn(&T, &T) -> bool, star_sym: T) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == star_sym {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && eq(&p[pi], &t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == star_sym {
        pi += 1;
    }
    pi == p.len()
}

pub fn field_matches(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| !p.trim().is_empty() && glob_match(p.trim(), name))
}

fn redact_value(v: Bson, patterns: &[String]) -> Bson {
    match v {
        Bson::Document(d) => Bson::Document(redact_document(d, patterns)),
        Bson::Array(items) => Bson::Array(items.into_iter().map(|b| redact_value(b, patterns)).collect()),
        other => other,
    }
}

/// `d` with every matching field's value replaced, recursing through subdocuments and arrays.
pub fn redact_document(d: Document, patterns: &[String]) -> Document {
    if patterns.is_empty() {
        return d;
    }
    d.into_iter()
        .map(|(k, v)| {
            let v = if field_matches(&k, patterns) { Bson::String(REDACTED.into()) } else { redact_value(v, patterns) };
            (k, v)
        })
        .collect()
}

/// Server error text without the document values it may quote (a duplicate key, a failed conversion).
pub fn redact_error(text: &str) -> String {
    static VALUES: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"(?s)(dup key: |errInfo: |details: )\{.*\}|(?i)((?:parse|parsing|convert)\b[^'"]*)(?:'[^']*'|"[^"]*")"#).expect("valid pattern"));
    VALUES.replace_all(text, format!("$1$2{REDACTED}")).into_owned()
}

/// The first hidden field a query names or reads: such a filter would answer questions about its value.
pub fn first_redacted_in_query(d: &Document, patterns: &[String]) -> Option<String> {
    first_redacted_field(d, patterns).or_else(|| first_redacted_in_expression(d, patterns))
}

/// The first redacted field *named* in `d` (see [`first_redacted_in_query`]).
pub fn first_redacted_field(d: &Document, patterns: &[String]) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    d.iter().find_map(|(k, v)| {
        if !k.starts_with('$') && path_matches(k, patterns) {
            return Some(k.clone());
        }
        named_in(v, patterns)
    })
}

fn named_in(v: &Bson, patterns: &[String]) -> Option<String> {
    match v {
        Bson::Document(sub) => first_redacted_field(sub, patterns),
        Bson::Array(items) => items.iter().find_map(|b| named_in(b, patterns)),
        _ => None,
    }
}

fn path_matches(path: &str, patterns: &[String]) -> bool {
    path.split('.').any(|seg| field_matches(seg, patterns))
}

/// Like [`first_redacted_in_query`] for every stage of an aggregation pipeline.
pub fn first_redacted_in_pipeline(stages: &[Document], patterns: &[String]) -> Option<String> {
    stages.iter().find_map(|st| first_redacted_in_query(st, patterns))
}

/// What the expressions in `d` read of a hidden field, or an operator that can reach any field without
/// naming it (server-side JavaScript, `$objectToArray`, a computed `$getField`).
pub fn first_redacted_in_expression(d: &Document, patterns: &[String]) -> Option<String> {
    if patterns.is_empty() {
        return None;
    }
    reads_of(&Bson::Document(d.clone()), patterns)
}

/// Operators whose argument may read any field by a name the check cannot see.
const OPAQUE_OPERATORS: [&str; 4] = ["$where", "$function", "$accumulator", "$objectToArray"];
/// Stage options holding a field name without the `$`.
const FIELD_NAME_OPTIONS: [&str; 5] = ["localField", "foreignField", "connectFromField", "connectToField", "path"];

/// A hidden field an Atlas `$search` / `$vectorSearch` stage looks into; a wildcard path or a free-form
/// query string can reach any field.
fn searched(v: &Bson, patterns: &[String]) -> Option<String> {
    let named = |x: &Bson| x.as_str().filter(|n| path_matches(n, patterns)).map(str::to_string);
    match v {
        Bson::Document(d) => d.iter().find_map(|(k, x)| match k.as_str() {
            "queryString" | "wildcard" if k == "queryString" || x.as_str().is_some() => Some(k.clone()),
            "path" | "defaultPath" | "value" => named(x)
                .or_else(|| x.as_array().and_then(|a| a.iter().find_map(named)))
                .or_else(|| searched(x, patterns)),
            _ if path_matches(k, patterns) => Some(k.clone()),
            _ => searched(x, patterns),
        }),
        Bson::Array(a) => a.iter().find_map(|x| searched(x, patterns)),
        _ => None,
    }
}

fn reads_of(v: &Bson, patterns: &[String]) -> Option<String> {
    match v {
        Bson::String(s) => {
            let path = s.strip_prefix('$')?;
            path_matches(path.trim_start_matches('$'), patterns).then(|| s.clone())
        }
        Bson::Document(d) => d.iter().find_map(|(k, x)| {
            if OPAQUE_OPERATORS.contains(&k.as_str()) {
                return Some(k.clone());
            }
            if matches!(k.as_str(), "$search" | "$searchMeta" | "$vectorSearch") {
                return searched(x, patterns);
            }
            if k == "$getField" {
                let name = x.as_document().map_or(Some(x), |f| f.get("field"));
                let name = name.map(|n| n.as_document().and_then(|l| l.get("$literal")).unwrap_or(n));
                match name.and_then(Bson::as_str).filter(|n| !n.starts_with('$')) {
                    Some(n) if !path_matches(n, patterns) => {}
                    Some(n) => return Some(n.to_string()),
                    None => return Some(k.clone()),
                }
            }
            if FIELD_NAME_OPTIONS.contains(&k.as_str()) {
                if let Some(n) = x.as_str().filter(|n| path_matches(n.trim_start_matches('$'), patterns)) {
                    return Some(n.to_string());
                }
            }
            reads_of(x, patterns)
        }),
        Bson::Array(a) => a.iter().find_map(|x| reads_of(x, patterns)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_text_keeps_no_document_values() {
        let e = redact_error("E11000 duplicate key error collection: d.c index: email_1 dup key: { email: \"a@b.c\" }");
        assert!(e.contains("index: email_1") && !e.contains("a@b.c"), "{e}");
        assert!(!redact_error("Failed to parse number 'secret1' in $convert with no onError value").contains("secret1"));
        assert_eq!(redact_error("unknown operator: $foo"), "unknown operator: $foo");
    }
    use mongodb::bson::doc;

    #[test]
    fn default_patterns_catch_common_secret_field_names() {
        let defaults = default_patterns();
        for name in ["accessToken", "refresh_token", "clientSecret", "passwordHash", "userPassword", "apiKey", "API_KEY", "cardNumber", "ssn", "passwd"] {
            let out = redact_document(doc! { name: "v", "className": "keep" }, &defaults);
            assert_eq!(out.get_str(name).unwrap(), REDACTED, "{name}");
            assert_eq!(out.get_str("className").unwrap(), "keep");
        }
    }

    #[test]
    fn pipeline_stages_and_field_references_are_checked() {
        let p = pats(&["*password*", "ssn"]);
        assert!(first_redacted_in_pipeline(&[doc! { "$match": { "userPassword": { "$gt": "a" } } }], &p).is_some());
        assert!(first_redacted_in_pipeline(&[doc! { "$group": { "_id": "$password", "n": { "$sum": 1 } } }], &p).is_some());
        assert!(first_redacted_in_pipeline(&[doc! { "$project": { "x": "$profile.ssn" } }], &p).is_some());
        assert!(first_redacted_in_pipeline(&[doc! { "$match": { "a": 1 } }, doc! { "$group": { "_id": "$city" } }], &p).is_none());
        assert!(first_redacted_in_pipeline(&[doc! { "$match": { "password": 1 } }], &[]).is_none());
    }

    #[test]
    fn indirect_reads_of_a_hidden_field_are_found() {
        let p = pats(&["*password*", "ssn"]);
        let q = |d: Document| first_redacted_in_query(&d, &p);
        assert!(q(doc! { "$expr": { "$eq": ["$password", "x"] } }).is_some());
        assert!(q(doc! { "$expr": { "$gt": ["$$ROOT.auth.userPassword", "a"] } }).is_some());
        assert!(q(doc! { "$expr": { "$gt": [{ "$getField": "password" }, "a"] } }).is_some());
        assert!(q(doc! { "$expr": { "$gt": [{ "$getField": { "field": { "$literal": "ssn" }, "input": "$$CURRENT" } }, "a"] } }).is_some());
        assert!(q(doc! { "$expr": { "$gt": [{ "$getField": { "field": { "$concat": ["pass", "word"] } } }, "a"] } }).is_some(), "a computed name can be any field");
        assert!(q(doc! { "$where": "this.password > 'a'" }).is_some());
        assert!(q(doc! { "$and": [[{ "password": 1 }]] }).is_some());
        assert!(q(doc! { "$expr": { "$gt": ["$qty", { "$getField": "price" }] }, "city": "Hue" }).is_none());
        // A projection may name a hidden field (masked in the result) but not copy it.
        assert!(first_redacted_in_expression(&doc! { "password": 1, "name": 1 }, &p).is_none());
        assert!(first_redacted_in_expression(&doc! { "x": "$password" }, &p).is_some());
        let lookup = |f: &str| first_redacted_in_pipeline(&[doc! { "$lookup": { "from": "users", "localField": "k", "foreignField": f, "as": "u" } }], &p);
        assert!(lookup("password").is_some());
        assert!(lookup("_id").is_none());
        assert!(first_redacted_in_pipeline(&[doc! { "$project": { "kv": { "$objectToArray": "$$ROOT" } } }], &p).is_some());
        assert!(first_redacted_in_query(&doc! { "$where": "1" }, &[]).is_none());
    }

    #[test]
    fn atlas_search_cannot_test_a_hidden_field() {
        let p = pats(&["*password*", "ssn"]);
        let s = |d: Document| first_redacted_in_pipeline(&[doc! { "$search": d }], &p);
        assert!(s(doc! { "text": { "query": "a", "path": "password" } }).is_some());
        assert!(s(doc! { "text": { "query": "a", "path": ["name", "password"] } }).is_some());
        assert!(s(doc! { "text": { "query": "a", "path": { "wildcard": "pass*" } } }).is_some());
        assert!(s(doc! { "text": { "query": "a", "path": [{ "value": "ssn", "multi": "x" }] } }).is_some());
        assert!(s(doc! { "queryString": { "defaultPath": "name", "query": "password:a*" } }).is_some());
        assert!(s(doc! { "compound": { "must": [{ "text": { "query": "a", "path": "auth.userPassword" } }] } }).is_some());
        assert!(s(doc! { "text": { "query": "password", "path": ["name", "city"] } }).is_none());
        assert!(s(doc! { "wildcard": { "query": "a*", "path": "name" } }).is_none());
    }

    fn pats(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn redacts_nested_matching_fields() {
        let d = doc! {
            "name": "Ann",
            "Password": "hunter2",
            "profile": { "ApiKey": "k-1", "city": "Hue", "deep": { "SSN": "123", "keep": 1 } },
            "accounts": [ { "token": "t", "id": 7 }, { "id": 8 }, "plain" ],
        };
        let out = redact_document(d, &pats(&["password", "apiKey", "ssn", "token"]));
        assert_eq!(out.get_str("name").unwrap(), "Ann");
        assert_eq!(out.get_str("Password").unwrap(), REDACTED);
        let profile = out.get_document("profile").unwrap();
        assert_eq!(profile.get_str("ApiKey").unwrap(), REDACTED);
        assert_eq!(profile.get_str("city").unwrap(), "Hue");
        let deep = profile.get_document("deep").unwrap();
        assert_eq!((deep.get_str("SSN").unwrap(), deep.get_i32("keep").unwrap()), (REDACTED, 1));
        let accounts = out.get_array("accounts").unwrap();
        assert_eq!(accounts[0].as_document().unwrap().get_str("token").unwrap(), REDACTED);
        assert_eq!(accounts[0].as_document().unwrap().get_i32("id").unwrap(), 7);
        assert_eq!(accounts[2].as_str(), Some("plain"));
        // a matching field holding a whole subdocument is replaced as a unit
        let out = redact_document(doc! { "secret": { "a": 1 } }, &pats(&["secret"]));
        assert_eq!(out, doc! { "secret": REDACTED });
    }

    #[test]
    fn patterns_match_whole_names_with_wildcards() {
        assert!(field_matches("PASSWORD", &pats(&["password"])));
        assert!(!field_matches("userPassword", &pats(&["password"])));
        assert!(field_matches("userPassword", &pats(&["*password*"])));
        assert!(field_matches("password_hash", &pats(&["password*"])));
        assert!(!field_matches("className", &pats(&["ssn"])));
        assert!(!field_matches("anything", &pats(&[""])));
        assert!(!field_matches("anything", &[]));
    }

    #[test]
    fn empty_pattern_list_changes_nothing() {
        let d = doc! { "password": "x" };
        assert_eq!(redact_document(d.clone(), &[]), d);
    }

    #[test]
    fn filters_on_redacted_fields_are_found() {
        let p = pats(&["password", "token"]);
        assert_eq!(first_redacted_field(&doc! { "password": { "$regex": "^a" } }, &p).as_deref(), Some("password"));
        assert_eq!(first_redacted_field(&doc! { "$or": [ { "a": 1 }, { "auth.Token": "x" } ] }, &p).as_deref(), Some("auth.Token"));
        assert_eq!(first_redacted_field(&doc! { "name": "x", "age": { "$gt": 3 } }, &p), None);
        assert_eq!(first_redacted_field(&doc! { "password": 1 }, &[]), None);
    }
}
