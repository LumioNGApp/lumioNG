//! Row selection: index ranges, `_id`-based filters, click semantics.
//! Port of `selection.ts`. Row indices index the page's `docs`.
use std::collections::{BTreeSet, HashSet};


/// Inclusive ascending range between `a` and `b`, order-independent.
pub fn range_between(a: usize, b: usize) -> Vec<usize> {
    (a.min(b)..=a.max(b)).collect()
}

/// `{"_id":{"$in":[…]}}` from id ExtJSON strings; caller guarantees a non-empty, valid list.
pub fn id_in_filter<S: AsRef<str>>(id_jsons: &[S]) -> String {
    let ids: Vec<&str> = id_jsons.iter().map(AsRef::as_ref).collect();
    format!(r#"{{"_id":{{"$in":[{}]}}}}"#, ids.join(","))
}

/// Selected rows plus the shift-click anchor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RowSelection {
    pub selected: BTreeSet<usize>,
    pub anchor: Option<usize>,
}

/// Modifier keys held during a click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClickMods {
    pub ctrl: bool,
    pub shift: bool,
}

/// Next selection for a row click: shift range-selects from the anchor (limited to `visible`
/// when a quick search is active), ctrl toggles, a plain click selects just that row.
pub fn click_row_selection(
    current: &RowSelection,
    row: usize,
    mods: ClickMods,
    visible: Option<&[usize]>,
) -> RowSelection {
    if let (true, Some(anchor)) = (mods.shift, current.anchor) {
        let range = range_between(anchor, row);
        let selected = match visible {
            None => range.into_iter().collect(),
            Some(v) => {
                let vis: HashSet<usize> = v.iter().copied().collect();
                range.into_iter().filter(|i| vis.contains(i)).collect()
            }
        };
        return RowSelection { selected, anchor: Some(anchor) };
    }
    if mods.ctrl {
        let mut selected = current.selected.clone();
        if !selected.remove(&row) {
            selected.insert(row);
        }
        return RowSelection { selected, anchor: Some(row) };
    }
    RowSelection { selected: BTreeSet::from([row]), anchor: Some(row) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[usize]) -> BTreeSet<usize> {
        v.iter().copied().collect()
    }
    fn sel(v: &[usize], anchor: Option<usize>) -> RowSelection {
        RowSelection { selected: set(v), anchor }
    }
    const PLAIN: ClickMods = ClickMods { ctrl: false, shift: false };
    const CTRL: ClickMods = ClickMods { ctrl: true, shift: false };
    const SHIFT: ClickMods = ClickMods { ctrl: false, shift: true };

    #[test]
    fn range_forward() {
        assert_eq!(range_between(2, 5), [2, 3, 4, 5]);
    }
    #[test]
    fn range_backward() {
        assert_eq!(range_between(5, 2), [2, 3, 4, 5]);
    }
    #[test]
    fn range_single() {
        assert_eq!(range_between(3, 3), [3]);
    }

    #[test]
    fn in_filter_one() {
        assert_eq!(id_in_filter(&[r#"{"$oid":"a"}"#]), r#"{"_id":{"$in":[{"$oid":"a"}]}}"#);
    }
    #[test]
    fn in_filter_order() {
        assert_eq!(id_in_filter(&["1", "2", "3"]), r#"{"_id":{"$in":[1,2,3]}}"#);
    }
    #[test]
    fn in_filter_valid_json() {
        let f = id_in_filter(&[r#"{"$oid":"a"}"#, r#"{"$oid":"b"}"#]);
        assert!(serde_json::from_str::<serde_json::Value>(&f).is_ok());
    }

    #[test]
    fn plain_click() {
        assert_eq!(click_row_selection(&sel(&[], None), 2, PLAIN, None), sel(&[2], Some(2)));
    }
    #[test]
    fn ctrl_click_adds() {
        let r = click_row_selection(&sel(&[1], Some(1)), 3, CTRL, None);
        assert_eq!(r.selected, set(&[1, 3]));
        assert_eq!(r.anchor, Some(3));
    }
    #[test]
    fn ctrl_click_removes() {
        assert_eq!(click_row_selection(&sel(&[1, 3], Some(3)), 3, CTRL, None).selected, set(&[1]));
    }
    #[test]
    fn shift_click_range() {
        let r = click_row_selection(&sel(&[2], Some(2)), 5, SHIFT, None);
        assert_eq!(r.selected, set(&[2, 3, 4, 5]));
        assert_eq!(r.anchor, Some(2));
    }
    #[test]
    fn shift_without_anchor() {
        assert_eq!(click_row_selection(&sel(&[], None), 4, SHIFT, None), sel(&[4], Some(4)));
    }
    #[test]
    fn shift_range_limited_to_visible() {
        assert_eq!(click_row_selection(&sel(&[1], Some(1)), 4, SHIFT, Some(&[1, 4])).selected, set(&[1, 4]));
    }
}
