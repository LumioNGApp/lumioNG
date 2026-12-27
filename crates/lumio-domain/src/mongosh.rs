//! Equivalent mongosh command strings for the command log (read-only, display only).
//! Port of `mongosh.ts`. Arguments named `*_json` are already-serialized JSON text.

use serde_json::{Map, Value};

use crate::js::stringify;

fn c(coll: &str) -> String {
    format!("db.getCollection(\"{coll}\")")
}

fn sib(db: &str) -> String {
    format!("db.getSiblingDB(\"{db}\")")
}

/// Arguments of [`find_cmd`]; `None`/0 parts are omitted.
#[derive(Debug, Clone, Default)]
pub struct FindCmd<'a> {
    pub coll: &'a str,
    pub filter: Option<&'a str>,
    pub projection: Option<&'a str>,
    pub sort: Option<&'a str>,
    pub skip: Option<i64>,
    pub limit: Option<i64>,
}

pub fn find_cmd(p: &FindCmd<'_>) -> String {
    let mut s = format!("{}.find({}", c(p.coll), p.filter.unwrap_or("{}"));
    if let Some(pr) = p.projection.filter(|x| !x.is_empty()) {
        s += &format!(", {pr}");
    }
    s.push(')');
    if let Some(so) = p.sort.filter(|x| !x.is_empty()) {
        s += &format!(".sort({so})");
    }
    if let Some(n) = p.skip.filter(|&n| n > 0) {
        s += &format!(".skip({n})");
    }
    if let Some(n) = p.limit.filter(|&n| n > 0) {
        s += &format!(".limit({n})");
    }
    s
}

pub fn insert_cmd(coll: &str, doc_json: &str) -> String {
    format!("{}.insertOne({doc_json})", c(coll))
}
pub fn replace_cmd(coll: &str, id_json: &str, doc_json: &str) -> String {
    format!("{}.replaceOne({{ \"_id\": {id_json} }}, {doc_json})", c(coll))
}
pub fn update_one_cmd(coll: &str, filter_json: &str, update_json: &str) -> String {
    format!("{}.updateOne({filter_json}, {update_json})", c(coll))
}
pub fn create_index_cmd(coll: &str, keys: &Map<String, Value>, options: Option<&Map<String, Value>>) -> String {
    let opts = match options {
        Some(o) if !o.is_empty() => format!(", {}", stringify(&Value::Object(o.clone()))),
        _ => String::new(),
    };
    format!("{}.createIndex({}{opts})", c(coll), stringify(&Value::Object(keys.clone())))
}
pub fn create_user_cmd(db: &str, username: &str, roles_json: &str) -> String {
    format!("{}.createUser({{ user: \"{username}\", pwd: \"***\", roles: {roles_json} }})", sib(db))
}
pub fn update_user_roles_cmd(db: &str, username: &str, roles_json: &str) -> String {
    format!("{}.updateUser(\"{username}\", {{ roles: {roles_json} }})", sib(db))
}
pub fn change_user_password_cmd(db: &str, username: &str) -> String {
    format!("{}.updateUser(\"{username}\", {{ pwd: \"***\" }})", sib(db))
}
pub fn drop_user_cmd(db: &str, username: &str) -> String {
    format!("{}.dropUser(\"{username}\")", sib(db))
}
pub fn create_role_cmd(db: &str, role_name: &str, privileges_json: &str, roles_json: &str) -> String {
    format!("{}.createRole({{ role: \"{role_name}\", privileges: {privileges_json}, roles: {roles_json} }})", sib(db))
}
pub fn update_role_cmd(db: &str, role_name: &str, privileges_json: &str, roles_json: &str) -> String {
    format!("{}.updateRole(\"{role_name}\", {{ privileges: {privileges_json}, roles: {roles_json} }})", sib(db))
}
pub fn drop_role_cmd(db: &str, role_name: &str) -> String {
    format!("{}.dropRole(\"{role_name}\")", sib(db))
}

/// `coll` `None` watches the database; `db` false (with `coll` `None`) the whole deployment.
pub fn watch_cmd(db: bool, coll: Option<&str>, pipeline: Option<&str>) -> String {
    let target = match coll.filter(|c| !c.is_empty()) {
        Some(cl) => c(cl),
        None if db => "db".into(),
        None => "db.getMongo()".into(),
    };
    format!("{target}.watch({}, {{ \"fullDocument\": \"updateLookup\" }})", pipeline.unwrap_or("[]"))
}

pub fn set_profiling_level_cmd(level: i64, slowms: i64) -> String {
    format!("db.setProfilingLevel({level}, {{ \"slowms\": {slowms} }})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_one() {
        assert_eq!(
            update_one_cmd("c", r#"{ "a": 1 }"#, r#"{ "$set": { "b": 2 } }"#),
            r#"db.getCollection("c").updateOne({ "a": 1 }, { "$set": { "b": 2 } })"#
        );
    }
    #[test]
    fn create_user_masks_the_password() {
        let cmd = create_user_cmd("admin", "alice", r#"[{"role":"read","db":"shop"}]"#);
        assert_eq!(cmd, r#"db.getSiblingDB("admin").createUser({ user: "alice", pwd: "***", roles: [{"role":"read","db":"shop"}] })"#);
        assert!(!cmd.contains("pwd: \"secret"));
    }
    #[test]
    fn update_user_roles() {
        assert_eq!(update_user_roles_cmd("admin", "alice", "[]"), r#"db.getSiblingDB("admin").updateUser("alice", { roles: [] })"#);
    }
    #[test]
    fn change_user_password_masks_the_password() {
        assert_eq!(change_user_password_cmd("admin", "alice"), r#"db.getSiblingDB("admin").updateUser("alice", { pwd: "***" })"#);
    }
    #[test]
    fn drop_user() {
        assert_eq!(drop_user_cmd("admin", "alice"), r#"db.getSiblingDB("admin").dropUser("alice")"#);
    }
    #[test]
    fn create_role() {
        assert_eq!(
            create_role_cmd("admin", "reportViewer", "[]", "[]"),
            r#"db.getSiblingDB("admin").createRole({ role: "reportViewer", privileges: [], roles: [] })"#
        );
    }
    #[test]
    fn update_role() {
        assert_eq!(
            update_role_cmd("admin", "reportViewer", "[]", "[]"),
            r#"db.getSiblingDB("admin").updateRole("reportViewer", { privileges: [], roles: [] })"#
        );
    }
    #[test]
    fn drop_role() {
        assert_eq!(drop_role_cmd("admin", "reportViewer"), r#"db.getSiblingDB("admin").dropRole("reportViewer")"#);
    }
    #[test]
    fn watch_targets_a_collection_a_database_or_the_deployment() {
        assert_eq!(watch_cmd(true, Some("orders"), None), r#"db.getCollection("orders").watch([], { "fullDocument": "updateLookup" })"#);
        assert_eq!(watch_cmd(true, None, Some("[{}]")), r#"db.watch([{}], { "fullDocument": "updateLookup" })"#);
        assert_eq!(watch_cmd(false, None, None), r#"db.getMongo().watch([], { "fullDocument": "updateLookup" })"#);
    }
    #[test]
    fn set_profiling_level_renders_the_shell_helper() {
        assert_eq!(set_profiling_level_cmd(2, 100), r#"db.setProfilingLevel(2, { "slowms": 100 })"#);
    }

    // Rust-only: helpers the TS file did not test.
    #[test]
    fn find_omits_empty_parts() {
        let p = FindCmd { coll: "c", sort: Some(r#"{"a":1}"#), skip: Some(0), limit: Some(5), ..Default::default() };
        assert_eq!(find_cmd(&p), r#"db.getCollection("c").find({}).sort({"a":1}).limit(5)"#);
    }
    #[test]
    fn create_index_stringifies_keys_and_non_empty_options() {
        let keys = json!({"a": 1, "b": -1});
        let opts = json!({"unique": true});
        assert_eq!(create_index_cmd("c", keys.as_object().unwrap(), None), r#"db.getCollection("c").createIndex({"a":1,"b":-1})"#);
        assert_eq!(
            create_index_cmd("c", keys.as_object().unwrap(), opts.as_object()),
            r#"db.getCollection("c").createIndex({"a":1,"b":-1}, {"unique":true})"#
        );
    }
}
