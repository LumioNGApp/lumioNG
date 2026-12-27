//! Staged (uncommitted) cell edits. Port of `pendingEdits.ts`.
use std::collections::HashSet;

use serde_json::Value;

use crate::js::stringify;

/// A cell edit waiting for Commit: `before` is the value when first staged (`None` = the field
/// was missing), `after` the latest one.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingEdit {
    /// Canonical ExtJSON of the document's `_id`.
    pub id_json: String,
    pub path: String,
    pub before: Option<Value>,
    pub after: Value,
}

/// Key of one cell (`id` + NUL + `path`), for highlight sets.
pub fn pending_key(id: &str, path: &str) -> String {
    format!("{id}\u{0}{path}")
}

/// `JSON.stringify(a) === JSON.stringify(b)` (key order matters, `undefined` only equals itself).
fn same(a: Option<&Value>, b: Option<&Value>) -> bool {
    a.map(stringify) == b.map(stringify)
}

/// Add or update the edit for one cell. Re-editing keeps the first `before` and moves the cell to
/// the end (commit order = order of last edits); returning to `before` un-stages it.
pub fn stage_edit(list: &[PendingEdit], edit: PendingEdit) -> Vec<PendingEdit> {
    let prev = list.iter().position(|p| p.id_json == edit.id_json && p.path == edit.path);
    let mut rest: Vec<PendingEdit> = list.to_vec();
    let before = match prev {
        Some(i) => rest.remove(i).before,
        None => edit.before,
    };
    let merged = PendingEdit { before, ..edit };
    if !same(merged.before.as_ref(), Some(&merged.after)) {
        rest.push(merged);
    }
    rest
}

/// Set of `pending_key`s of the staged cells.
pub fn pending_keys(list: &[PendingEdit]) -> HashSet<String> {
    list.iter().map(|p| pending_key(&p.id_json, &p.path)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn e(id: &str, path: &str, before: Value, after: Value) -> PendingEdit {
        PendingEdit { id_json: id.into(), path: path.into(), before: Some(before), after }
    }

    #[test]
    fn appends_new_edit() {
        assert_eq!(stage_edit(&[], e("1", "a", json!(1), json!(2))), [e("1", "a", json!(1), json!(2))]);
    }
    #[test]
    fn re_edit_keeps_original_and_moves_to_end() {
        let list = [e("1", "a", json!(1), json!(2)), e("2", "b", json!("x"), json!("y"))];
        assert_eq!(
            stage_edit(&list, e("1", "a", json!(2), json!(3))),
            [e("2", "b", json!("x"), json!("y")), e("1", "a", json!(1), json!(3))]
        );
    }
    #[test]
    fn back_to_original_unstages() {
        let list = [e("1", "a", json!({"$numberInt": "1"}), json!({"$numberInt": "2"}))];
        assert!(stage_edit(&list, e("1", "a", json!({"$numberInt": "2"}), json!({"$numberInt": "1"}))).is_empty());
    }
    #[test]
    fn noop_edit_not_staged() {
        assert!(stage_edit(&[], e("1", "a", json!("same"), json!("same"))).is_empty());
    }
    /// Rust borrows forbid mutating `list`; checked anyway for parity.
    #[test]
    fn never_mutates_input() {
        let list = [e("1", "a", json!(1), json!(2))];
        let _ = stage_edit(&list, e("1", "a", json!(2), json!(3)));
        assert_eq!(list, [e("1", "a", json!(1), json!(2))]);
    }

    #[test]
    fn keys_are_id_plus_path() {
        let keys = pending_keys(&[e("1", "a", json!(0), json!(1)), e("2", "b.c", json!(0), json!(1))]);
        assert_eq!(keys, HashSet::from([pending_key("1", "a"), pending_key("2", "b.c")]));
    }
}
