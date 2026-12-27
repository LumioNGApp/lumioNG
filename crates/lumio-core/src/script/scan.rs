//! Best-effort static scan for destructive method calls; mirrors `src/lib/domain/scriptScan.ts` (`DESTRUCTIVE`, `stripComments`, `scanDestructive`).
//! Used by `load()` on PROD sessions: code pulled in from the saved-query library must have passed the user's confirmation.

use std::sync::LazyLock;

use regex::Regex;

/// Method names that mutate or destroy data (keep in step with the frontend list).
pub const DESTRUCTIVE: &[&str] = &[
    "updateOne", "updateMany", "update",
    "replaceOne", "replace",
    "deleteOne", "deleteMany", "delete", "remove", "removeOne",
    "bulkWrite",
    "findOneAndUpdate", "findOneAndReplace", "findOneAndDelete", "findAndModify",
    "dropIndexes", "dropIndex", "dropDatabase", "drop",
    "renameCollection", "dropUser", "dropAllUsers", "dropRole", "dropAllRoles",
];

/// Raw commands and pipeline stages that destroy data, as the key of a document.
static DESTRUCTIVE_KEYS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[\s{,"'])(\$out|\$merge|dropDatabase|dropIndexes|dropAllUsersFromDatabase|dropAllRolesFromDatabase|dropUser|dropRole|drop|delete|update|findAndModify|renameCollection|bulkWrite|convertToCapped|collMod)["']?\s*:"#).expect("regex")
});
static RAW_COMMAND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:runCommand|adminCommand)\b").expect("regex"));
/// `db.c["deleteMany"](…)`.
static INDEXED_CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\[\s*["'`](\w+)["'`]\s*\]\s*\("#).expect("regex"));

/// Blanks out comments, leaving string, template and regex literals alone: `"http://x"` must not hide
/// the rest of its line from the scan.
fn strip_comments(src: &str) -> String {
    let c: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    // Last non-blank character copied: tells a regex literal from a division.
    let mut prev = ' ';
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if ch == '/' && next == Some('/') {
            out.push(' ');
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && next == Some('*') {
            if let Some(end) = (i + 2..c.len().saturating_sub(1)).find(|&j| c[j] == '*' && c[j + 1] == '/') {
                out.push(' ');
                i = end + 2;
                continue;
            }
        }
        let regex = ch == '/' && (prev == ' ' || "(,=:[!&|?{};+-*%<>~^".contains(prev));
        if regex || matches!(ch, '"' | '\'' | '`') {
            let start = i;
            let mut class = false;
            i += 1;
            while i < c.len() {
                match c[i] {
                    '\\' => i += 1,
                    '\n' if ch != '`' => break,
                    '[' if regex => class = true,
                    ']' if regex => class = false,
                    x if x == ch && !class => {
                        i += 1;
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
            i = i.min(c.len());
            out.extend(&c[start..i]);
            prev = ch;
            continue;
        }
        out.push(ch);
        if !ch.is_whitespace() {
            prev = ch;
        }
        i += 1;
    }
    out
}

/// True when `code` contains `.name(` (whitespace allowed around the dot and before the paren) with `name` ending at a word boundary.
fn calls_method(code: &str, name: &str) -> bool {
    let bytes = code.as_bytes();
    let mut from = 0;
    while let Some(pos) = code[from..].find(name) {
        let start = from + pos;
        let end = start + name.len();
        from = start + 1;
        let before = code[..start].trim_end();
        let after = code[end..].trim_start();
        let word_end = bytes.get(end).is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
        if before.ends_with('.') && after.starts_with('(') && word_end {
            return true;
        }
    }
    false
}

/// Distinct destructive method names invoked in `src`, in list order.
pub fn destructive_ops(src: &str) -> Vec<String> {
    let code = strip_comments(src);
    let indexed = |n: &str| INDEXED_CALL.captures_iter(&code).any(|c| &c[1] == n);
    let mut out: Vec<String> = DESTRUCTIVE.iter().filter(|n| calls_method(&code, n) || indexed(n)).map(|n| n.to_string()).collect();
    let raw = RAW_COMMAND.is_match(&code);
    for key in DESTRUCTIVE_KEYS.captures_iter(&code).map(|c| c[1].to_string()) {
        if (raw || key.starts_with('$')) && !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_marker_inside_a_literal_hides_nothing() {
        for src in [
            r#"var u = "http://x"; db.c.deleteMany({a: 1})"#,
            r#"var u = 'a//b'; db.c.deleteMany({a: 1})"#,
            "var u = `//`; db.c.deleteMany({a: 1})",
            r#"var g = "/*"; db.c.deleteMany({a: 1}); var h = "*/""#,
            r"db.x.find({u: /^http:\/\//}); db.c.deleteMany({a: 1})",
            r#"var q = "it\"s //"; db.c.deleteMany({a: 1})"#,
        ] {
            assert_eq!(destructive_ops(src), ["deleteMany"], "{src}");
        }
        assert!(destructive_ops("var a = 4 / 2; // db.c.drop()\ndb.c.find()").is_empty());
    }

    #[test]
    fn flags_the_same_write_family_as_the_frontend() {
        assert_eq!(destructive_ops("db.c.deleteMany({})"), ["deleteMany"]);
        assert_eq!(destructive_ops("db.c . updateOne ({a:1},{$set:{b:1}}); db.c.drop()"), ["updateOne", "drop"]);
        for name in DESTRUCTIVE {
            assert_eq!(destructive_ops(&format!("db.c.{name}(x)")), [*name], "{name}");
        }
    }

    #[test]
    fn finds_commands_stages_and_indexed_calls() {
        assert_eq!(destructive_ops("db.runCommand({dropDatabase: 1})"), ["dropDatabase"]);
        assert_eq!(destructive_ops("db.c.aggregate([{ $out: 'x' }])"), ["$out"]);
        assert_eq!(destructive_ops(r#"db.c["deleteMany"]({ a: 1 })"#), ["deleteMany"]);
        assert_eq!(destructive_ops("b.find({}).delete()"), ["delete"]);
        assert!(destructive_ops("db.c.find({ update: 1 })").is_empty());
    }

    #[test]
    fn ignores_reads_inserts_comments_and_lookalikes() {
        assert!(destructive_ops("db.c.find({}); db.c.insertOne({a:1})").is_empty());
        assert!(destructive_ops("// db.c.deleteMany({})\n/* db.c.drop() */ db.c.find()").is_empty());
        assert!(destructive_ops("db.c.dropper()").is_empty(), "name must end at a word boundary");
        assert!(destructive_ops("var deleteMany = 1").is_empty(), "needs a method call");
        assert!(destructive_ops("db.c.updateX(1)").is_empty());
    }

    #[test]
    fn update_alone_does_not_hide_update_one() {
        assert_eq!(destructive_ops("db.c.updateOne({})"), ["updateOne"]);
    }
}
