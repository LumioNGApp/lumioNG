//! Pure helpers for comparing / syncing two collections (Compare tab). Port of `compare.ts`.
use serde_json::Value;

use crate::doc::Doc;
use crate::doc_diff::{diff_docs, DocChange};
use crate::js::{trim, js_string, stringify};

/// `SrcToDst` writes into the destination, `DstToSrc` writes into the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    SrcToDst,
    DstToSrc,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Direction::SrcToDst => "srcToDst",
            Direction::DstToSrc => "dstToSrc",
        }
    }
}

/// "a, b.c\n d" → ["a", "b.c", "d"].
pub fn parse_field_list(text: &str) -> Vec<String> {
    text.split([',', '\n']).map(trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Field changes the sync would make to the written side's document (empty for one-sided rows).
pub fn row_changes(src: Option<&Doc>, dst: Option<&Doc>, direction: Direction) -> Vec<DocChange> {
    let (Some(src), Some(dst)) = (src, dst) else {
        return vec![];
    };
    match direction {
        Direction::SrcToDst => diff_docs(dst, src),
        Direction::DstToSrc => diff_docs(src, dst),
    }
}

/// Short text for a key value in Canonical Extended JSON.
pub fn format_key(v: &Value) -> String {
    if let Some(o) = v.as_object() {
        if o.len() == 1 {
            let (k, x) = o.iter().next().expect("one entry");
            if matches!(k.as_str(), "$oid" | "$numberInt" | "$numberLong" | "$numberDouble" | "$numberDecimal") {
                return js_string(x);
            }
        }
    }
    stringify(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use crate::doc_diff::ChangeKind;

    #[test]
    fn parses_field_list() {
        assert_eq!(parse_field_list(" updatedAt, meta.seen\n\n_v ,"), ["updatedAt", "meta.seen", "_v"]);
        assert!(parse_field_list("").is_empty());
    }

    #[test]
    fn row_changes_reuse_doc_diff() {
        let d = |v: Value| v.as_object().unwrap().clone();
        let src = d(json!({ "_id": 1, "a": 1, "b": 2 }));
        let dst = d(json!({ "b": 2, "_id": 1, "a": 5, "c": 1 }));
        let changes = row_changes(Some(&src), Some(&dst), Direction::SrcToDst);
        let got: Vec<(&str, ChangeKind)> = changes.iter().map(|c| (c.path.as_str(), c.kind)).collect();
        assert_eq!(got, [("a", ChangeKind::Changed), ("c", ChangeKind::Removed)]);
        assert!(row_changes(Some(&d(json!({ "_id": 1 }))), None, Direction::SrcToDst).is_empty());
    }

    #[test]
    fn formats_key_values() {
        assert_eq!(format_key(&json!({ "$oid": "65a000000000000000000001" })), "65a000000000000000000001");
        assert_eq!(format_key(&json!({ "$numberInt": "7" })), "7");
        assert_eq!(format_key(&json!("abc")), "\"abc\"");
    }
}
