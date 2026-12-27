use crate::error::AppError;
use crate::registry::write_atomic;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// One node of the saved-query library; on disk, `manifest.json` holds metadata and each Query's statement lives in its own `<id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum QueryNode {
    #[serde(rename_all = "camelCase")]
    Folder {
        id: u32,
        parent_id: Option<u32>,
        name: String,
    },
    #[serde(rename_all = "camelCase")]
    Query {
        id: u32,
        parent_id: Option<u32>,
        name: String,
        statement: String,
        #[serde(default)]
        db: Option<String>,
        #[serde(default)]
        updated_at: i64,
    },
}

impl QueryNode {
    fn id(&self) -> u32 {
        match self {
            QueryNode::Folder { id, .. } | QueryNode::Query { id, .. } => *id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ManifestEntry {
    #[serde(rename_all = "camelCase")]
    Folder {
        id: u32,
        parent_id: Option<u32>,
        name: String,
    },
    #[serde(rename_all = "camelCase")]
    Query {
        id: u32,
        parent_id: Option<u32>,
        name: String,
        #[serde(default)]
        updated_at: i64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct QueryContent {
    statement: String,
    #[serde(default)]
    db: Option<String>,
}

fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.json")
}

fn query_file_path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id}.json"))
}

/// One-time migration from the old single-file `query_library.json` into manifest+per-file; legacy file renamed to `.bak`, not deleted.
pub fn migrate_legacy(legacy_path: &Path, dir: &Path) -> Result<(), AppError> {
    if manifest_path(dir).exists() || !legacy_path.exists() {
        return Ok(());
    }
    let s = std::fs::read_to_string(legacy_path).map_err(AppError::io)?;
    let nodes: Vec<QueryNode> =
        serde_json::from_str(&s).map_err(|e| AppError::Parse(e.to_string()))?;
    save(dir, &nodes)?;
    let backup = legacy_path.with_file_name("query_library.json.bak");
    std::fs::rename(legacy_path, backup).map_err(AppError::io)?;
    Ok(())
}

/// `None` when the content is missing or damaged: one bad query must not hide the others.
fn read_query_content(dir: &Path, id: u32) -> Result<Option<QueryContent>, AppError> {
    match std::fs::read_to_string(query_file_path(dir, id)) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(content) => Ok(Some(content)),
            Err(e) => {
                // Kept under another name: a save would otherwise drop or replace it.
                tracing::warn!("saved query {id} is damaged ({e}); set aside");
                let path = query_file_path(dir, id);
                std::fs::rename(&path, path.with_extension(format!("corrupt-{}", crate::util::now_ms()))).map_err(AppError::io)?;
                Ok(None)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!("saved query {id} has no file");
            Ok(None)
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => Err(AppError::Parse(format!("{id}.json: {e}"))),
        Err(e) => Err(AppError::io(e)),
    }
}

fn read_manifest(dir: &Path) -> Result<Vec<ManifestEntry>, AppError> {
    match std::fs::read_to_string(manifest_path(dir)) {
        Ok(s) => serde_json::from_str(&s).map_err(|e| AppError::Parse(e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(AppError::io(e)),
    }
}

/// Missing manifest → Ok(vec![]) (fresh install); malformed manifest → Parse error; other read
/// errors → Io error. A query whose own file is missing or damaged is left out.
pub fn load(dir: &Path) -> Result<Vec<QueryNode>, AppError> {
    let mut out = Vec::new();
    for entry in read_manifest(dir)? {
        match entry {
            ManifestEntry::Folder { id, parent_id, name } => out.push(QueryNode::Folder { id, parent_id, name }),
            ManifestEntry::Query { id, parent_id, name, updated_at } => {
                if let Some(QueryContent { statement, db }) = read_query_content(dir, id)? {
                    out.push(QueryNode::Query { id, parent_id, name, statement, db, updated_at });
                }
            }
        }
    }
    Ok(out)
}

/// Three-way merge by id: what changed since `base` in `mine` wins, the rest is taken from `theirs`
/// (another window may have saved meanwhile). An edited node survives being deleted on the other side.
pub fn merge(base: &[QueryNode], mine: &[QueryNode], theirs: &[QueryNode]) -> Vec<QueryNode> {
    let find = |list: &'_ [QueryNode], id: u32| list.iter().find(|n| n.id() == id).cloned();
    let mut out = Vec::new();
    for n in mine {
        let (was, other) = (find(base, n.id()), find(theirs, n.id()));
        if was.as_ref() == Some(n) {
            out.extend(other);
        } else {
            out.push(n.clone());
        }
    }
    for n in theirs {
        let was = find(base, n.id());
        if find(mine, n.id()).is_none() && was.as_ref() != Some(n) {
            out.push(n.clone());
        }
    }
    // A node whose folder is gone moves to the root.
    let folders: HashSet<u32> = out.iter().filter(|n| matches!(n, QueryNode::Folder { .. })).map(QueryNode::id).collect();
    for n in &mut out {
        let (QueryNode::Folder { parent_id, .. } | QueryNode::Query { parent_id, .. }) = n;
        if parent_id.is_some_and(|p| !folders.contains(&p)) {
            *parent_id = None;
        }
    }
    out
}

/// Saves `mine` (edited from `base`) over whatever is stored now, and returns what was stored.
pub fn save_merged(dir: &Path, base: &[QueryNode], mine: &[QueryNode]) -> Result<Vec<QueryNode>, AppError> {
    std::fs::create_dir_all(dir).map_err(AppError::io)?;
    // Another running copy of the app saves to the same folder.
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("library.lock")).ok();
    let _held = lock.as_ref().and_then(|f| f.lock().ok());
    let nodes = merge(base, mine, &load(dir)?);
    save(dir, &nodes)?;
    Ok(nodes)
}

/// The statement of the saved query called exactly `name` (case-sensitive; first match wins), for `load("name")`.
pub fn find_statement(dir: &Path, name: &str) -> Result<Option<String>, AppError> {
    Ok(load(dir)?.into_iter().find_map(|n| match n {
        QueryNode::Query { name: n, statement, .. } if n == name => Some(statement),
        _ => None,
    }))
}

/// Writes one `<id>.json` per query node, then `manifest.json`, then removes the files of queries the
/// old manifest listed and the new one does not: stopped at any point, no listed query lacks its file.
pub fn save(dir: &Path, nodes: &[QueryNode]) -> Result<(), AppError> {
    std::fs::create_dir_all(dir).map_err(AppError::io)?;
    let before = read_manifest(dir).unwrap_or_default();
    for n in nodes {
        if let QueryNode::Query { id, statement, db, .. } = n {
            let content = QueryContent { statement: statement.clone(), db: db.clone() };
            let json =
                serde_json::to_string_pretty(&content).map_err(|e| AppError::Serialize(e.to_string()))?;
            let path = query_file_path(dir, *id);
            if !std::fs::read(&path).is_ok_and(|old| old == json.as_bytes()) {
                write_atomic(&path, json.as_bytes())?;
            }
        }
    }

    let manifest: Vec<ManifestEntry> = nodes
        .iter()
        .map(|n| match n {
            QueryNode::Folder { id, parent_id, name } => {
                ManifestEntry::Folder { id: *id, parent_id: *parent_id, name: name.clone() }
            }
            QueryNode::Query { id, parent_id, name, updated_at, .. } => {
                ManifestEntry::Query { id: *id, parent_id: *parent_id, name: name.clone(), updated_at: *updated_at }
            }
        })
        .collect();
    let manifest_json =
        serde_json::to_string_pretty(&manifest).map_err(|e| AppError::Serialize(e.to_string()))?;
    write_atomic(&manifest_path(dir), manifest_json.as_bytes())?;

    let live: HashSet<u32> = nodes.iter().map(QueryNode::id).collect();
    for entry in before {
        if let ManifestEntry::Query { id, .. } = entry {
            if !live.contains(&id) {
                let _ = std::fs::remove_file(query_file_path(dir, id));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: u32, parent_id: Option<u32>, name: &str) -> QueryNode {
        QueryNode::Folder { id, parent_id, name: name.into() }
    }

    fn query(id: u32, parent_id: Option<u32>, name: &str) -> QueryNode {
        QueryNode::Query {
            id,
            parent_id,
            name: name.into(),
            statement: "db.users.find()".into(),
            db: Some("app".into()),
            updated_at: 1_730_000_000_000,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn find_statement_matches_the_exact_name_of_a_query() {
        let dir = temp_dir("lumiong_test_qlib_find");
        save(&dir, &[folder(1, None, "Reports"), query(2, Some(1), "Active users")]).unwrap();
        assert_eq!(find_statement(&dir, "Active users").unwrap().as_deref(), Some("db.users.find()"));
        assert_eq!(find_statement(&dir, "active users").unwrap(), None);
        assert_eq!(find_statement(&dir, "Reports").unwrap(), None, "folders are not snippets");
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("lumiong_test_qlib_roundtrip");
        let nodes = vec![folder(1, None, "Reports"), query(2, Some(1), "Active users")];
        save(&dir, &nodes).unwrap();
        assert_eq!(load(&dir).unwrap(), nodes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_writes_manifest_and_one_file_per_query() {
        let dir = temp_dir("lumiong_test_qlib_files");
        let nodes = vec![folder(1, None, "Reports"), query(2, Some(1), "Active users"), query(3, Some(1), "Inactive")];
        save(&dir, &nodes).unwrap();
        assert!(dir.join("manifest.json").exists());
        assert!(dir.join("2.json").exists());
        assert!(dir.join("3.json").exists());
        // Folder nodes never get a content file.
        assert!(!dir.join("1.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_never_stores_the_statement_text() {
        let dir = temp_dir("lumiong_test_qlib_manifest_shape");
        save(&dir, &[query(2, None, "q")]).unwrap();
        let manifest = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert!(!manifest.contains("db.users.find()"));
        let content = std::fs::read_to_string(dir.join("2.json")).unwrap();
        assert!(content.contains("db.users.find()"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_a_query_removes_its_orphaned_file() {
        let dir = temp_dir("lumiong_test_qlib_orphan");
        save(&dir, &[query(2, None, "a"), query(3, None, "b")]).unwrap();
        assert!(dir.join("3.json").exists());
        save(&dir, &[query(2, None, "a")]).unwrap();
        assert!(!dir.join("3.json").exists());
        assert!(dir.join("2.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_manifest_is_empty() {
        let dir = temp_dir("lumiong_test_qlib_missing");
        assert_eq!(load(&dir).unwrap(), Vec::<QueryNode>::new());
    }

    #[test]
    fn load_malformed_manifest_is_parse_error() {
        let dir = temp_dir("lumiong_test_qlib_malformed");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(manifest_path(&dir), "{not json").unwrap();
        assert!(matches!(load(&dir), Err(AppError::Parse(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_query_file_is_set_aside_and_the_others_still_load() {
        let dir = temp_dir("lumiong_test_qlib_bad_content");
        save(&dir, &[query(2, None, "a"), query(3, None, "b"), query(4, None, "c")]).unwrap();
        std::fs::remove_file(dir.join("2.json")).unwrap();
        std::fs::write(dir.join("3.json"), "{\"statement\": \"db.lost").unwrap();
        assert_eq!(load(&dir).unwrap(), vec![query(4, None, "c")]);
        let kept = std::fs::read_dir(&dir).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("3.corrupt-")).unwrap();
        assert!(std::fs::read_to_string(kept.path()).unwrap().contains("db.lost"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_windows_keep_each_others_changes() {
        let dir = temp_dir("lumiong_test_qlib_two_windows");
        let base = vec![query(2, None, "a"), query(3, None, "b"), query(4, None, "c")];
        save(&dir, &base).unwrap();
        // One window adds 10 and deletes 3; the other, still on the old list, renames 2 and adds 20.
        save_merged(&dir, &base, &[query(2, None, "a"), query(4, None, "c"), query(10, None, "new")]).unwrap();
        let mine = vec![query(2, None, "renamed"), query(3, None, "b"), query(4, None, "c"), query(20, None, "mine")];
        let saved = save_merged(&dir, &base, &mine).unwrap();
        assert_eq!(saved, vec![query(2, None, "renamed"), query(4, None, "c"), query(20, None, "mine"), query(10, None, "new")]);
        assert_eq!(load(&dir).unwrap(), saved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_node_added_to_a_folder_deleted_elsewhere_moves_to_the_root() {
        let base = [folder(1, None, "f")];
        assert_eq!(merge(&base, &[folder(1, None, "f"), query(5, Some(1), "q")], &[]), vec![query(5, None, "q")]);
    }

    #[test]
    fn migrate_legacy_splits_the_old_single_file_and_backs_it_up() {
        let dir = temp_dir("lumiong_test_qlib_migrate");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("query_library.json");
        let legacy_nodes = vec![folder(1, None, "Reports"), query(2, Some(1), "Active users")];
        std::fs::write(&legacy_path, serde_json::to_string(&legacy_nodes).unwrap()).unwrap();
        let new_dir = dir.join("saved_queries");

        migrate_legacy(&legacy_path, &new_dir).unwrap();

        assert!(!legacy_path.exists());
        assert!(dir.join("query_library.json.bak").exists());
        assert_eq!(load(&new_dir).unwrap(), legacy_nodes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_legacy_is_a_noop_once_the_manifest_already_exists() {
        let dir = temp_dir("lumiong_test_qlib_migrate_noop");
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_path = dir.join("query_library.json");
        std::fs::write(&legacy_path, serde_json::to_string(&vec![folder(9, None, "stale")]).unwrap()).unwrap();
        let new_dir = dir.join("saved_queries");
        save(&new_dir, &[folder(1, None, "current")]).unwrap();

        migrate_legacy(&legacy_path, &new_dir).unwrap();

        // Legacy file untouched, current manifest untouched — migration never ran.
        assert!(legacy_path.exists());
        assert_eq!(load(&new_dir).unwrap(), vec![folder(1, None, "current")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_legacy_is_a_noop_when_there_is_no_legacy_file() {
        let dir = temp_dir("lumiong_test_qlib_migrate_nothing");
        let legacy_path = dir.join("query_library.json");
        let new_dir = dir.join("saved_queries");
        migrate_legacy(&legacy_path, &new_dir).unwrap();
        assert_eq!(load(&new_dir).unwrap(), Vec::<QueryNode>::new());
    }

    #[test]
    fn serializes_camel_case_with_kind_tag() {
        let json = serde_json::to_string(&query(2, Some(1), "q")).unwrap();
        assert!(json.contains(r#""kind":"query""#));
        assert!(json.contains(r#""parentId":1"#));
        assert!(json.contains(r#""updatedAt":1730000000000"#));
        let json = serde_json::to_string(&folder(1, None, "f")).unwrap();
        assert!(json.contains(r#""kind":"folder""#));
        assert!(json.contains(r#""parentId":null"#));
    }

    #[test]
    fn legacy_query_without_db_and_updated_at_defaults() {
        let raw = r#"[{"kind":"query","id":1,"parentId":null,"name":"old","statement":"db.a.find()"}]"#;
        let nodes: Vec<QueryNode> = serde_json::from_str(raw).unwrap();
        let QueryNode::Query { db, updated_at, .. } = &nodes[0] else { panic!("expected query") };
        assert_eq!(*db, None);
        assert_eq!(*updated_at, 0);
    }
}
