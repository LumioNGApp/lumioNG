//! Pipeline builder of a query tab: the `aggregate([...])` stages as cards, synced with the script
//! both ways (regenerated after every card edit; switching to Builder re-parses a changed script).
//! Disabled stages stay in the script as `// off:` lines.
//!
//! Selection, drafts and counts belong to stage ids. An edit is kept as typed ([`Draft`]) and reaches
//! the stage only when it builds a complete body. The `QueryTabs` side lives in `builder/ui.rs`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use lumio_domain::chip_text::{literal_json, literal_text, quoted_text, split_list};
use lumio_domain::doc::Doc;
use lumio_domain::field_info::{field_infos, indexed_leading_fields, FieldInfo};
use lumio_domain::filter_chips::{Chip, ChipOp};
use lumio_domain::mongosh_literal::parse_mongosh_value;
use lumio_domain::pipeline_stages::{
    default_stage_body, is_default_stage_body, is_incomplete_stage, new_stage_id, parse_pipeline_from_script, stages_to_script, PipelineTarget, StageEntry,
};
use lumio_domain::schema::{infer_schema, merge_columns};
use lumio_domain::stage_forms::match_form::{build_match, parse_match, summarize_match};
use lumio_domain::stage_forms::{build_stage_form, expand_template, movable_match, next_steps, parse_stage_form, stage_warnings, summarize_stage_form, StageForm, Step, TemplateId, STAGE_CATEGORIES};
use lumio_domain::stage_forms::project::ProjectMode;
use serde_json::Value;

use super::builder_forms as forms;
use super::now_ms;
use crate::bridge::lock;
use crate::local_time::utc_offset_minutes as off;
use crate::msg::msg;
use crate::{AppWindow, FormRow, MatchChipRow, QueryUi, StageRow, TplQuestion};

mod ui;

const PREVIEW_SAMPLE_SIZE: i64 = 20;
/// Debounce of counts and previews after an edit (0.6.0 `PREVIEW_DEBOUNCE_MS`).
const EDIT_DEBOUNCE_MS: u64 = 450;
/// Upper bound of one card count (0.6.0 `COUNT_TIMEOUT_MS`).
const COUNT_TIMEOUT_MS: u64 = 5000;
const WRITE_STAGES: &[&str] = &["$out", "$merge"];
/// Template order of the picker (labels are listed in the view).
const TEMPLATES: [TemplateId; 8] = [
    TemplateId::CountBy,
    TemplateId::TopN,
    TemplateId::SumPerMonth,
    TemplateId::Join,
    TemplateId::Duplicates,
    TemplateId::Latest,
    TemplateId::Distinct,
    TemplateId::CountPerDay,
];
/// Chip operators the `$match` form edits; other chips keep the stage on the JSON editor.
const FORM_OPS: [ChipOp; 11] =
    [ChipOp::Eq, ChipOp::Ne, ChipOp::Gt, ChipOp::Gte, ChipOp::Lt, ChipOp::Lte, ChipOp::In, ChipOp::Exists, ChipOp::NotExists, ChipOp::Contains, ChipOp::StartsWith];

/// The stage clipboard, shared by every query tab (0.6.0 module-level `clipboard`; not the OS one).
static CLIPBOARD: Mutex<Option<(String, Value)>> = Mutex::new(None);

fn op_of(s: &str) -> Option<ChipOp> {
    FORM_OPS.iter().copied().find(|o| o.as_str() == s)
}

/// The questions of a template (0.6.0 `TemplatePicker` `qs`): `(key, kind)`, kind = `field` |
/// `number` | `text` | `coll` (text with collection suggestions).
pub fn template_questions(id: TemplateId) -> &'static [(&'static str, &'static str)] {
    match id {
        TemplateId::CountBy | TemplateId::Duplicates | TemplateId::Distinct => &[("field", "field")],
        TemplateId::TopN => &[("field", "field"), ("n", "number")],
        TemplateId::SumPerMonth => &[("dateField", "field"), ("valueField", "field")],
        TemplateId::Join => &[("from", "coll"), ("localField", "field"), ("foreignField", "text"), ("as", "text")],
        TemplateId::Latest => &[("dateField", "field"), ("n", "number")],
        TemplateId::CountPerDay => &[("dateField", "field")],
    }
}

/// Document count of a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    Counting,
    Docs(u64),
    Error,
}

/// One condition of the `$match` form, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchRow {
    pub field: String,
    pub op: ChipOp,
    pub value: String,
}

fn is_text_op(op: ChipOp) -> bool {
    matches!(op, ChipOp::Contains | ChipOp::StartsWith)
}

impl MatchRow {
    fn of(c: &Chip) -> MatchRow {
        let value = match c.op {
            // A list item with a comma (or quotes) of its own is quoted.
            ChipOp::In => {
                let plain = |t: &String| split_list(t) == [t.as_str()] && (!t.starts_with(['"', '{', '[']) || serde_json::from_str::<Value>(t).is_ok());
                c.values.iter().map(|v| Some(literal_text(v)).filter(plain).unwrap_or_else(|| v.clone())).collect::<Vec<_>>().join(", ")
            }
            op if is_text_op(op) => c.values.first().map(|v| serde_json::from_str(v).unwrap_or_else(|_| v.clone())).unwrap_or_default(),
            _ => c.values.first().map(|v| literal_text(v)).unwrap_or_default(),
        };
        MatchRow { field: c.field.clone(), op: c.op, value }
    }

    /// The row after an edit. A string is quoted for some operators and typed bare for text ones.
    pub fn edited(&self, field: &str, op: ChipOp, value: &str) -> MatchRow {
        let listed = |op| matches!(op, ChipOp::In | ChipOp::Exists | ChipOp::NotExists);
        let value = match (is_text_op(self.op), is_text_op(op)) {
            (false, true) if !listed(self.op) => quoted_text(value.trim()).unwrap_or_else(|| value.to_string()),
            (true, false) if !listed(op) && !value.is_empty() => literal_text(&Value::from(value).to_string()),
            _ => value.to_string(),
        };
        MatchRow { field: field.to_string(), op, value }
    }

    /// The condition, `None` while its field or value is empty (an empty string is typed `""`).
    fn chip(&self, now: i64) -> Option<Chip> {
        let field = self.field.trim();
        let blank = self.value.trim().is_empty();
        let values = match self.op {
            ChipOp::Exists | ChipOp::NotExists => Vec::new(),
            _ if blank => return None,
            ChipOp::In => split_list(&self.value).iter().map(|v| literal_json(v, now)).collect(),
            op if is_text_op(op) => vec![Value::from(self.value.as_str()).to_string()],
            _ => vec![literal_json(&self.value, now)],
        };
        (!field.is_empty() && !field.starts_with('$')).then(|| Chip::new(field, self.op, values))
    }
}

/// An edit of a stage exactly as typed, so what is on screen never jumps while it is edited.
#[derive(Debug, Clone, PartialEq)]
enum Edit {
    Json(String),
    /// The single input of a number / text form.
    Field(String),
    Form(StageForm),
    Match(Vec<MatchRow>),
}

#[derive(Debug, Clone, PartialEq)]
struct Draft {
    edit: Edit,
    /// Not complete yet: the stage (and the script) still hold the last complete body.
    pending: bool,
}

#[derive(Debug, Default)]
pub struct Builder {
    pub stages: Vec<StageEntry>,
    pub target: PipelineTarget,
    pub parse_error: bool,
    /// Disabled stages dropped by the last re-parse (banner).
    pub discarded: usize,
    last_synced: Option<String>,
    self_generated: Option<String>,
    /// Stage id of the selected card.
    selected: Option<String>,
    /// Stage ids shown as JSON although they have a form.
    json_view: HashSet<String>,
    /// Stage id → its edit.
    drafts: HashMap<String, Draft>,
    /// (stage id, operator) → the body it had before its operator was changed.
    replaced: HashMap<(String, String), Value>,
    pub(super) preview_seq: u64,
    pub(super) preview_task: Option<tokio::task::AbortHandle>,
    /// Stage id → document count.
    pub counts: HashMap<String, Count>,
    count_seq: u64,
    count_task: Option<tokio::task::AbortHandle>,
    /// `(session, database)` the counts, samples and index lists were read from.
    read_from: (String, String),
    /// Collection → indexed leading fields (+ `_id`); `None` while loading.
    indexes: HashMap<String, Option<Vec<String>>>,
    /// Stage id (or `"__source"`) → sampled output, feeding the field suggestions.
    outputs: HashMap<String, Vec<Doc>>,
    /// Field suggestions for the input of stage `fields_at` (the selected card, or the end for a template).
    pub fields: Vec<FieldInfo>,
    fields_at: Option<usize>,
    fields_seq: u64,
    /// Template being answered: (index into TEMPLATES, answers in question order).
    pub tpl: Option<(usize, Vec<String>)>,
    /// "Copy pipeline" feedback until the next change.
    pub copied: bool,
}

/// Typed JSON, or the mongosh form of it (unquoted keys, `ObjectId("…")`).
fn parse_typed(text: &str, now: i64) -> Option<Value> {
    let t = text.trim();
    serde_json::from_str(t).ok().or_else(|| parse_mongosh_value(t, 0, now).filter(|p| p.end == t.len()).map(|p| p.value))
}

/// The body a form builds, `None` while it is incomplete: a blank or repeated name, half-typed JSON.
fn form_body(name: &str, form: &StageForm, now: i64) -> Option<Value> {
    let mut form = form.clone();
    if let StageForm::Project(p) | StageForm::AddFields(p) = &mut form {
        for e in p.iter_mut().filter(|e| e.mode == ProjectMode::Expr) {
            let text = e.value.clone().unwrap_or_default();
            match parse_typed(&text, now) {
                Some(v) => e.value = Some(v.to_string()),
                None if text.trim().is_empty() || text.trim_start().starts_with(['{', '[', '"', '\'']) => return None,
                None => {}
            }
        }
    }
    if forms::has_blank_name(&form) {
        return None;
    }
    let body = build_stage_form(&form);
    // Rows with equal names collapse into one key: not what the form shows.
    let back = parse_stage_form(name, &body)?;
    (forms::rows(&back).1.len() == forms::rows(&form).1.len()).then_some(body)
}

fn summary_of(s: &StageEntry, form: Option<&StageForm>, now: i64) -> String {
    if s.name == "$match" {
        if let Some(c) = parse_match(&s.body, now, &off) {
            return summarize_match(&c, &off);
        }
    } else if let Some(f) = form {
        return summarize_stage_form(f);
    }
    // 0.6.0 StageCard: the body, cut at 80 characters.
    let text = s.body.to_string();
    if text.chars().count() > 80 {
        format!("{}…", text.chars().take(79).collect::<String>())
    } else {
        text
    }
}

fn warning_key(k: &str) -> &'static str {
    match k {
        "sort_after_limit" => "builder_warn_sort_after_limit",
        "match_after_reshape" => "builder_warn_match_after_reshape",
        "lookup_unindexed" => "builder_warn_lookup_unindexed",
        "writes_disable_preview" => "builder_warn_writes_disable_preview",
        "zero_docs" => "builder_warn_zero_docs",
        _ => "",
    }
}

fn stage_doc(s: &StageEntry) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(s.name.clone(), s.body.clone());
    Value::Object(m)
}

/// First index where two stage lists differ (`None` = identical).
fn first_change(a: &[StageEntry], b: &[StageEntry]) -> Option<usize> {
    let n = a.len().max(b.len());
    (0..n).find(|&i| a.get(i) != b.get(i))
}

impl Builder {
    #[cfg(test)]
    pub fn enabled_names(&self) -> Vec<String> {
        self.stages.iter().filter(|s| s.enabled).map(|s| s.name.clone()).collect()
    }

    /// Index of the selected card.
    pub fn selected(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.stages.iter().position(|s| &s.id == id)
    }

    pub fn select(&mut self, i: Option<usize>) {
        self.selected = i.and_then(|i| self.stages.get(i)).map(|s| s.id.clone());
    }

    /// The namespace the shown pipeline reads, for the bar.
    pub fn namespace(&self) -> String {
        match &self.target.db {
            Some(db) => format!("{db}.{}", self.target.coll),
            None => self.target.coll.clone(),
        }
    }

    /// Forgets everything of a stage whose body was replaced.
    fn drop_draft(&mut self, i: usize) {
        if let Some(s) = self.stages.get(i) {
            self.drafts.remove(&s.id);
        }
    }

    /// The cards were read from `script` or wrote it.
    pub fn is_synced_with(&self, script: &str) -> bool {
        [&self.self_generated, &self.last_synced].into_iter().any(|t| t.as_deref() == Some(script))
    }

    /// Re-parses `script` unless it is what the builder wrote last or did not change.
    pub fn sync(&mut self, script: &str) {
        if self.self_generated.as_deref() == Some(script) {
            // The stages are still the ones this text was written from.
            self.parse_error = false;
            self.last_synced = self.self_generated.clone();
            return;
        }
        if self.last_synced.as_deref() == Some(script) {
            return;
        }
        self.last_synced = Some(script.to_string());
        let Some(mut p) = parse_pipeline_from_script(script) else {
            self.parse_error = true;
            return;
        };
        self.parse_error = false;
        self.self_generated = None;
        let off = |stages: &[StageEntry]| stages.iter().filter(|s| !s.enabled).count();
        self.discarded = off(&self.stages).saturating_sub(off(&p.stages));
        if self.target != p.target {
            self.counts.clear();
            self.outputs.clear();
            self.fields_at = None;
        } else {
            // Unchanged leading stages keep their cards (selection, count, draft).
            for (new, old) in p.stages.iter_mut().zip(&self.stages) {
                if (&new.name, &new.body, new.enabled) != (&old.name, &old.body, old.enabled) {
                    break;
                }
                new.id = old.id.clone();
            }
        }
        self.target = p.target;
        self.stages = p.stages;
        let live: HashSet<&String> = self.stages.iter().map(|s| &s.id).collect();
        self.drafts.retain(|id, _| live.contains(id));
        self.replaced.clear();
        if self.selected().is_none() {
            self.selected = None;
        }
    }

    /// The script for the current stages (remembered so the next sync keeps the cards).
    pub fn regenerate(&mut self) -> String {
        self.copied = false;
        let text = stages_to_script(&self.target, &self.stages);
        self.self_generated = Some(text.clone());
        self.last_synced = Some(text.clone());
        text
    }

    /// Adds a stage after the selected card (at the end without one) and selects it (0.6.0 `add`).
    pub fn add(&mut self, name: &str) {
        let at = self.selected().map_or(self.stages.len(), |i| i + 1);
        self.stages.insert(at, StageEntry { id: new_stage_id(), name: name.into(), body: default_stage_body(name), enabled: true });
        self.select(Some(at));
    }

    /// The stage operator picker of a card: another operator starts from its default body, or from the
    /// one this card had under it before. Returns whether the stage changed.
    pub fn rename(&mut self, i: usize, name: &str) -> bool {
        let Some(s) = self.stages.get_mut(i) else { return false };
        if s.name == name || name.is_empty() {
            return false;
        }
        let id = s.id.clone();
        if !is_default_stage_body(&s.name, &s.body) {
            self.replaced.insert((id.clone(), s.name.clone()), s.body.clone());
        }
        s.body = self.replaced.get(&(id, name.to_string())).cloned().unwrap_or_else(|| default_stage_body(name));
        s.name = name.to_string();
        self.drop_draft(i);
        true
    }

    /// "Next?" chips: suggestions after the last enabled stage (0.6.0 `nextSteps`).
    pub fn next_steps(&self) -> Vec<Step> {
        next_steps(self.stages.iter().rev().find(|s| s.enabled).map(|s| (s.name.as_str(), &s.body)))
    }

    /// A "Next?" chip: appends its stage and selects it (0.6.0 `addStep`).
    pub fn add_step(&mut self, k: usize) -> bool {
        let Some(step) = self.next_steps().into_iter().nth(k) else { return false };
        self.stages.push(StageEntry { id: new_stage_id(), name: step.stage.name, body: step.stage.body, enabled: true });
        self.select(Some(self.stages.len() - 1));
        true
    }

    /// Opens the questions of template `index` ("How many" starts at 10, as 0.6.0).
    pub fn template(&mut self, index: usize) {
        let Some(id) = TEMPLATES.get(index).copied() else { return };
        let answers = template_questions(id).iter().map(|(k, _)| if *k == "n" { "10".to_string() } else { String::new() }).collect();
        self.tpl = Some((index, answers));
    }

    pub fn tpl_edit(&mut self, q: usize, value: &str) {
        if let Some(a) = self.tpl.as_mut().and_then(|(_, a)| a.get_mut(q)) {
            *a = value.to_string();
        }
    }

    /// Every question answered, numbers with a whole number ≥ 1.
    pub fn tpl_ready(&self) -> bool {
        self.tpl.as_ref().is_some_and(|(i, a)| {
            template_questions(TEMPLATES[*i]).iter().zip(a).all(|((_, kind), v)| match *kind {
                "number" => v.trim().parse::<u32>().is_ok_and(|n| n >= 1),
                "field" => !v.trim().trim_start_matches('$').is_empty(),
                _ => !v.trim().is_empty(),
            })
        })
    }

    /// Inserts the answered template at the end (0.6.0 `applyTemplate`). Returns whether stages were added.
    pub fn tpl_apply(&mut self) -> bool {
        if !self.tpl_ready() {
            return false;
        }
        let Some((index, answers)) = self.tpl.take() else { return false };
        let id = TEMPLATES[index];
        let args: Vec<(&str, &str)> = template_questions(id).iter().zip(&answers).map(|((k, kind), v)| (*k, if *kind == "field" { v.trim().trim_start_matches('$') } else { v.trim() })).collect();
        for st in expand_template(id, &args) {
            self.stages.push(StageEntry { id: new_stage_id(), name: st.name, body: st.body, enabled: true });
        }
        true
    }

    /// Card buttons. Returns whether the stages changed.
    pub fn action(&mut self, i: usize, action: &str) -> bool {
        if i >= self.stages.len() {
            return false;
        }
        match action {
            "toggle" => self.stages[i].enabled = !self.stages[i].enabled,
            "up" if i > 0 => self.stages.swap(i, i - 1),
            "down" if i + 1 < self.stages.len() => self.stages.swap(i, i + 1),
            "duplicate" => {
                let mut copy = self.stages[i].clone();
                copy.id = new_stage_id();
                self.stages.insert(i + 1, copy);
            }
            "delete" | "cut" => {
                let gone = self.stages.remove(i);
                self.drafts.remove(&gone.id);
                if self.selected.as_ref() == Some(&gone.id) {
                    self.selected = None;
                }
                if action == "cut" {
                    *lock(&CLIPBOARD) = Some((gone.name, gone.body));
                }
            }
            "copy" => {
                *lock(&CLIPBOARD) = Some((self.stages[i].name.clone(), self.stages[i].body.clone()));
                return false;
            }
            "paste" => {
                let Some((name, body)) = lock(&CLIPBOARD).clone() else { return false };
                self.stages.insert(i + 1, StageEntry { id: new_stage_id(), name, body, enabled: true });
            }
            "form" => {
                let id = self.stages[i].id.clone();
                self.drafts.remove(&id);
                if !self.json_view.remove(&id) {
                    self.json_view.insert(id);
                }
                return false;
            }
            _ => return false,
        }
        true
    }

    /// Keeps `edit` as typed and applies the body it builds, if any. Returns whether the stages changed.
    fn apply(&mut self, i: usize, edit: Edit, body: Option<Value>) -> bool {
        let Some(s) = self.stages.get_mut(i) else { return false };
        self.drafts.insert(s.id.clone(), Draft { edit, pending: body.is_none() });
        match body {
            Some(b) if b != s.body => {
                s.body = b;
                true
            }
            _ => false,
        }
    }

    fn edit_of(&self, i: usize) -> Option<&Edit> {
        self.drafts.get(&self.stages.get(i)?.id).map(|d| &d.edit)
    }

    /// The card holds an edit that is not in the script yet.
    pub fn is_pending(&self, i: usize) -> bool {
        self.stages.get(i).and_then(|s| self.drafts.get(&s.id)).is_some_and(|d| d.pending)
    }

    /// JSON (or mongosh literals) typed into a card: applied once it parses.
    pub fn body_edited(&mut self, i: usize, text: &str) -> bool {
        self.apply(i, Edit::Json(text.to_string()), parse_typed(text, now_ms()))
    }

    /// The single field of a number / text stage form.
    pub fn form_edited(&mut self, i: usize, text: &str) -> bool {
        let Some(s) = self.stages.get(i) else { return false };
        let t = text.trim();
        let whole = |min: f64| t.parse::<f64>().ok().filter(|n| n.fract() == 0.0 && *n >= min);
        let path = Some(forms::typed_path(t)).filter(|t| !t.is_empty() && *t != "$").map(str::to_string);
        let form = match s.name.as_str() {
            "$limit" => whole(1.0).map(StageForm::LimitSkip),
            "$skip" => whole(0.0).map(StageForm::LimitSkip),
            "$sample" => whole(1.0).map(StageForm::Sample),
            "$count" => Some(t).filter(|t| !t.is_empty() && !t.starts_with('$') && !t.contains('.')).map(|t| StageForm::Count(t.to_string())),
            "$sortByCount" => path.map(StageForm::SortByCount),
            "$replaceRoot" => path.map(StageForm::ReplaceRoot),
            _ => return false,
        };
        self.apply(i, Edit::Field(text.to_string()), form.map(|f| build_stage_form(&f)))
    }

    /// The form model of stage `i`: the one being edited, else its parsed body.
    pub fn form_model(&self, i: usize) -> Option<StageForm> {
        let s = self.stages.get(i)?;
        match self.edit_of(i) {
            Some(Edit::Form(f)) => Some(f.clone()),
            _ => parse_stage_form(&s.name, &s.body),
        }
    }

    /// Structured form edit on stage `i` (see `builder_forms`).
    pub fn struct_edit(&mut self, i: usize, f: impl FnOnce(&mut StageForm) -> bool) -> bool {
        let Some(mut form) = self.form_model(i) else { return false };
        if forms::kind_of(&form).is_empty() || !f(&mut form) {
            return false;
        }
        let body = form_body(&self.stages[i].name, &form, now_ms());
        self.apply(i, Edit::Form(form), body)
    }

    /// Conditions of `$match` stage `i` (when its form applies).
    pub fn match_rows(&self, i: usize) -> Option<Vec<MatchRow>> {
        let s = self.stages.get(i).filter(|s| s.name == "$match")?;
        if let Some(Edit::Match(rows)) = self.edit_of(i) {
            return Some(rows.clone());
        }
        let chips = parse_match(&s.body, now_ms(), &off).filter(|c| c.iter().all(|c| FORM_OPS.contains(&c.op)))?;
        Some(chips.iter().map(MatchRow::of).collect())
    }

    /// Edits the conditions of `$match` stage `i`.
    pub fn match_edit(&mut self, i: usize, f: impl FnOnce(&mut Vec<MatchRow>)) -> bool {
        let Some(mut rows) = self.match_rows(i) else { return false };
        f(&mut rows);
        let now = now_ms();
        let body = rows.iter().map(|r| r.chip(now)).collect::<Option<Vec<Chip>>>().and_then(|chips| {
            let body = build_match(&chips, now, &off);
            // Every condition must survive the way back (two that cannot stand together do not).
            parse_match(&body, now, &off).filter(|back| back.len() == chips.len()).map(|_| body)
        });
        self.apply(i, Edit::Match(rows), body)
    }

    /// Explain advice: the `$match` moves as early as it can without changing the result.
    pub fn move_match_first(&mut self) -> bool {
        let Some((from, to)) = movable_match(&self.stages) else { return false };
        let stage = self.stages.remove(from);
        self.stages.insert(to, stage);
        true
    }

    /// Enabled stages up to and including `i` (`None` = nothing), `None` overall when it reaches a write
    /// stage or one with blanks to fill in.
    fn prefix_json(&self, through: Option<usize>) -> Option<(String, usize)> {
        let prefix: Vec<&StageEntry> = match through {
            Some(i) => self.stages.iter().take(i + 1).filter(|s| s.enabled).collect(),
            None => Vec::new(),
        };
        if prefix.iter().any(|s| WRITE_STAGES.contains(&s.name.as_str()) || is_incomplete_stage(&s.name, &s.body)) {
            return None;
        }
        Some((Value::Array(prefix.iter().map(|s| stage_doc(s)).collect()).to_string(), prefix.len()))
    }

    /// Enabled stages up to and including `i` as a pipeline (see `prefix_json`).
    pub fn preview_pipeline(&self, i: usize) -> Option<(String, usize, usize)> {
        let (p, n) = self.prefix_json(Some(i))?;
        Some((p, n, self.stages.iter().filter(|s| s.enabled).count()))
    }

    /// Marks the cards from `from` on as counting (and earlier ones whose count is cut short by this)
    /// and returns the count jobs `(stage id, pipeline)`; stages at or after a write stage get none.
    pub fn begin_counts(&mut self, from: usize) -> (u64, Vec<(String, String)>) {
        self.count_seq += 1;
        let unfinished = self.stages.iter().position(|s| self.counts.get(&s.id) == Some(&Count::Counting));
        let from = unfinished.map_or(from, |u| u.min(from));
        let mut jobs = Vec::new();
        let mut blocked = false;
        for i in from..self.stages.len() {
            let id = self.stages[i].id.clone();
            if !self.stages[i].enabled || blocked {
                self.counts.remove(&id);
                continue;
            }
            match self.prefix_json(Some(i)) {
                Some((p, _)) => {
                    self.counts.insert(id.clone(), Count::Counting);
                    jobs.push((id, p));
                }
                None => {
                    blocked = true;
                    self.counts.remove(&id);
                }
            }
        }
        self.counts.retain(|k, _| self.stages.iter().any(|s| &s.id == k));
        (self.count_seq, jobs)
    }

    /// Collections whose index list the warnings need and that are not loaded / loading yet.
    pub fn missing_indexes(&mut self) -> Vec<String> {
        let mut wanted = vec![self.target.coll.clone()];
        for s in self.stages.iter().filter(|s| s.name == "$lookup") {
            if let Some(from) = s.body.get("from").and_then(Value::as_str) {
                wanted.push(from.to_string());
            }
        }
        let mut out = Vec::new();
        for c in wanted {
            if !c.is_empty() && !self.indexes.contains_key(&c) {
                self.indexes.insert(c.clone(), None);
                out.push(c);
            }
        }
        out
    }

    /// Index list of `coll` (raw `listIndexes` documents) arrived.
    pub fn set_indexes(&mut self, coll: &str, raw: &[String]) {
        let mut fields: Vec<String> = indexed_leading_fields(raw).into_iter().collect();
        fields.push("_id".into());
        self.indexes.insert(coll.to_string(), Some(fields));
    }

    /// Drops the sampled outputs of stages from `from` on (their input changed).
    fn invalidate_from(&mut self, from: usize) {
        for s in self.stages.iter().skip(from) {
            self.outputs.remove(&s.id);
        }
        if from == 0 {
            self.outputs.remove("__source");
        }
        if self.fields_at.is_some_and(|a| a >= from) {
            self.fields_at = None;
        }
    }

    /// Cache key of the documents flowing into stage `at`.
    fn input_key(&self, at: usize) -> String {
        if at == 0 {
            "__source".into()
        } else {
            self.stages.get(at - 1).map_or_else(|| "__source".into(), |s| s.id.clone())
        }
    }

    /// Field suggestions from sampled documents entering stage `at` (indexed flags only for the source).
    pub fn set_fields(&mut self, at: usize, docs: &[Doc]) {
        let indexed: HashSet<String> = if at == 0 { self.indexes.get(&self.target.coll).cloned().flatten().unwrap_or_default().into_iter().collect() } else { HashSet::new() };
        let schema = infer_schema(docs);
        self.fields = field_infos(&merge_columns(Some(&schema), docs), &indexed);
        self.fields_at = Some(at);
    }

    pub fn rows(&self, now: i64) -> Vec<StageRow> {
        let mut warnings = stage_warnings(&self.stages, &|c| self.indexes.get(c).cloned().flatten());
        for (index, s) in self.stages.iter().enumerate() {
            if self.counts.get(&s.id) == Some(&Count::Docs(0)) {
                warnings.push(lumio_domain::stage_forms::StageWarning { index, key: "zero_docs" });
            }
        }
        self.stages
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let model = if s.name == "$match" { None } else { self.form_model(i) };
                let typed = match self.edit_of(i) {
                    Some(Edit::Field(t)) => Some(t.clone()),
                    _ => None,
                };
                let (form, form_text) = match (&model, s.name.as_str()) {
                    (_, "$match") => (if self.match_rows(i).is_some() { "match" } else { "" }, String::new()),
                    (Some(StageForm::LimitSkip(n)) | Some(StageForm::Sample(n)), _) => ("number", typed.unwrap_or_else(|| format!("{n}"))),
                    (Some(StageForm::Count(t)) | Some(StageForm::SortByCount(t)) | Some(StageForm::ReplaceRoot(t)), _) => ("text", typed.unwrap_or_else(|| t.clone())),
                    (Some(f), _) => (forms::kind_of(f), String::new()),
                    (None, _) => ("", String::new()),
                };
                let body = match self.edit_of(i) {
                    Some(Edit::Json(t)) => t.clone(),
                    _ => serde_json::to_string_pretty(&s.body).unwrap_or_default(),
                };
                let show_form = !form.is_empty() && !self.json_view.contains(&s.id);
                let hint = match (self.is_pending(i), self.edit_of(i)) {
                    (true, Some(Edit::Json(_))) => msg("builder_invalid_json", &[]),
                    (true, _) => msg("builder_not_applied", &[]),
                    _ if is_incomplete_stage(&s.name, &s.body) => msg("builder_fill_in", &[]),
                    _ => Default::default(),
                };
                let warning = warnings.iter().find(|w| w.index == i).map(|w| warning_key(w.key)).filter(|k| !k.is_empty());
                let count = match self.counts.get(&s.id) {
                    Some(Count::Counting) => msg("builder_counting", &[]),
                    Some(Count::Docs(1)) => msg("builder_docs_one", &["1"]),
                    Some(Count::Docs(n)) => msg("builder_docs", &[&n.to_string()]),
                    Some(Count::Error) => crate::msg::raw("—"),
                    None => Default::default(),
                };
                StageRow {
                    pick: stage_options().iter().position(|o| o.0.is_empty() && o.1 == s.name).map_or(-1, |p| p as i32),
                    name: s.name.as_str().into(),
                    enabled: s.enabled,
                    summary: summary_of(s, model.as_ref(), now).into(),
                    body: body.into(),
                    hint,
                    form: form.into(),
                    form_text: form_text.into(),
                    show_form,
                    count,
                    count_error: self.counts.get(&s.id) == Some(&Count::Error),
                    advanced: form.is_empty(),
                    warning: warning.map(|k| msg(k, &[])).unwrap_or_default(),
                }
            })
            .collect()
    }
}

/// Every stage operator of the picker, grouped as in 0.6.0.
#[cfg(test)]
pub fn stage_names() -> Vec<&'static str> {
    STAGE_CATEGORIES.iter().flat_map(|(_, names)| names.iter().copied()).collect()
}

/// The grouped picker rows (0.6.0 StagePicker): `(category, "", "")` heads its group, then
/// `("", name, detail)` per stage (detail from `mongo_ops::PIPELINE_STAGES`).
pub fn stage_options() -> Vec<(&'static str, &'static str, &'static str)> {
    let detail = |n: &str| lumio_domain::mongo_ops::PIPELINE_STAGES.iter().find(|e| e.label == n).and_then(|e| e.detail).unwrap_or("");
    STAGE_CATEGORIES
        .iter()
        .flat_map(|(cat, names)| std::iter::once((*cat, "", "")).chain(names.iter().map(move |n| ("", *n, detail(n)))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "db.getCollection(\"orders\").aggregate([\n  { \"$match\": { \"status\": \"shipped\" } },\n  { \"$group\": { \"_id\": \"$c\" } },\n  { \"$limit\": 5 }\n])";

    // pipelineTree.test.ts (sync / regenerate / edits)
    #[test]
    fn switching_a_match_operator_converts_the_quotes() {
        let row = MatchRow { field: "zip".into(), op: ChipOp::Eq, value: "\"100\"".into() };
        let text = row.edited("zip", ChipOp::Contains, &row.value);
        assert_eq!(text.value, "100");
        assert_eq!(text.edited("zip", ChipOp::Eq, "100").value, "\"100\"", "still a string");
        assert_eq!(row.edited("zip", ChipOp::Ne, "5").value, "5");
    }

    #[test]
    fn script_and_cards_stay_in_sync() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert!(!b.parse_error);
        assert_eq!(b.target.coll, "orders");
        assert_eq!(b.enabled_names(), ["$match", "$group", "$limit"]);
        let ids: Vec<String> = b.stages.iter().map(|s| s.id.clone()).collect();
        // The script the builder wrote does not re-parse (card ids survive).
        assert!(b.action(2, "toggle"));
        let text = b.regenerate();
        assert!(text.contains("// off: {\"$limit\":5}"), "a disabled stage stays as a comment: {text}");
        b.sync(&text);
        assert_eq!(b.stages.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), ids);
        // A hand-edited script re-parses and reports the dropped disabled stage.
        b.sync("db.getCollection(\"orders\").aggregate([{ \"$count\": \"n\" }])");
        assert_eq!((b.stages.len(), b.discarded), (1, 1));
        b.sync("db.orders.find({})");
        assert!(b.parse_error, "not an aggregate");
        // Back to the last displayable text: the cards show again.
        let text = "db.getCollection(\"orders\").aggregate([{ \"$count\": \"n\" }, { \"$limit\": 3 }])";
        b.sync(text);
        assert!(!b.parse_error);
        let written = b.regenerate();
        b.sync("db.orders.find({})");
        b.sync(&written);
        assert!(!b.parse_error);
        // An edit further down keeps the untouched cards (and the selection).
        b.select(Some(0));
        let id = b.stages[0].id.clone();
        b.sync(&text.replace("3", "4"));
        assert_eq!((b.stages[0].id == id, b.selected(), &b.stages[1].body), (true, Some(0), &serde_json::json!(4)));
        // A text the builder wrote earlier is parsed again once other stages took over.
        b.sync(&written);
        assert_eq!(b.stages[1].body, serde_json::json!(3));
    }

    #[test]
    fn the_database_hop_and_options_survive_an_edit() {
        let mut b = Builder::default();
        b.sync("db.getSiblingDB(\"archive\").o.aggregate([{ $limit: 5 }], { allowDiskUse: true })");
        assert_eq!(b.namespace(), "archive.o");
        assert!(b.form_edited(0, "6"));
        let text = b.regenerate();
        assert!(text.contains("getSiblingDB(\"archive\")") && text.contains("allowDiskUse: true"), "{text}");
    }

    #[test]
    fn match_conditions_keep_types_and_wait_until_complete() {
        let mut b = Builder::default();
        b.sync("db.o.aggregate([{ $match: { zip: \"100\", city: { $in: [\"Hanoi, VN\", \"x\", 5] } } }])");
        let body = b.stages[0].body.clone();
        let rows = b.match_rows(0).unwrap();
        assert_eq!((rows[0].value.as_str(), rows[1].value.as_str()), ("\"100\"", "\"Hanoi, VN\", x, 5"));
        // Editing another part of the condition does not retype its value.
        assert!(b.match_edit(0, |r| r[0].op = ChipOp::Ne));
        assert_eq!(b.stages[0].body["zip"], serde_json::json!({ "$ne": "100" }));
        assert_eq!(b.stages[0].body["city"], body["city"]);
        // A new condition reaches the script when it is complete; the list keeps its trailing comma.
        let before = b.stages[0].body.clone();
        assert!(!b.match_edit(0, |r| r.push(MatchRow { field: String::new(), op: ChipOp::Eq, value: String::new() })));
        assert!(!b.match_edit(0, |r| r[2].field = "n".into()));
        assert_eq!((b.stages[0].body == before, b.rows(0)[0].hint.key.as_str()), (true, "builder_not_applied"));
        assert!(b.match_edit(0, |r| r[2].value = "7".into()));
        assert_eq!((&b.stages[0].body["n"], b.rows(0)[0].hint.key.as_str()), (&serde_json::json!(7), ""));
        assert!(!b.match_edit(0, |r| r[1].value.push(',')));
        assert_eq!(b.match_rows(0).unwrap()[1].value, "\"Hanoi, VN\", x, 5,");
    }

    // Rows that would collapse into one key are never written; the form keeps showing all of them.
    #[test]
    fn equal_names_are_not_written() {
        let mut b = Builder::default();
        b.sync("db.o.aggregate([{ $group: { _id: \"$a.id\", total: { $sum: \"$x\" } } }, { $project: { name: 1 } }])");
        b.struct_edit(0, |f| forms::add(f, "acc"));
        b.struct_edit(0, |f| forms::edit(f, 2, "a", "y"));
        assert!(!b.struct_edit(0, |f| forms::edit(f, 2, "c", "total")));
        assert_eq!((b.is_pending(0), forms::rows(&b.form_model(0).unwrap()).1.len()), (true, 3));
        assert!(b.struct_edit(0, |f| forms::edit(f, 2, "c", "total_y")));
        assert!(!b.struct_edit(0, |f| forms::add(f, "by")));
        assert!(b.struct_edit(0, |f| forms::edit(f, 1, "a", "b.id")));
        assert_eq!(b.stages[0].body["_id"], serde_json::json!({ "a_id": "$a.id", "b_id": "$b.id" }));
        b.struct_edit(1, |f| forms::add(f, "proj"));
        assert!(!b.struct_edit(1, |f| forms::edit(f, 1, "a", "name")));
        assert!(b.struct_edit(1, |f| forms::edit(f, 1, "a", "name_full")));
        assert_eq!(b.stages[1].body, serde_json::json!({ "name": 1, "name_full": 1 }));
        // Half-typed JSON of a computed field is not stored as text.
        assert!(!b.struct_edit(1, |f| forms::edit(f, 1, "idx", "3")), "compute what?");
        assert!(!b.struct_edit(1, |f| forms::edit(f, 1, "c", "{ $add: [\"$a\"")));
        assert!(b.struct_edit(1, |f| forms::edit(f, 1, "c", "{ $add: [\"$a\", 1] }")));
        assert_eq!(b.stages[1].body["name_full"], serde_json::json!({ "$add": ["$a", 1] }));
    }

    #[test]
    fn changing_the_operator_back_restores_the_body() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert!(b.rename(0, "$sort"));
        assert!(b.rename(0, "$match"));
        assert_eq!(b.stages[0].body, serde_json::json!({ "status": "shipped" }));
    }

    #[test]
    fn the_selection_follows_its_stage() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        b.select(Some(0));
        b.action(0, "down");
        assert_eq!(b.selected(), Some(1));
        b.action(0, "duplicate");
        assert_eq!(b.selected(), Some(2));
        b.action(0, "delete");
        assert_eq!(b.selected(), Some(1), "deleting another card keeps it");
        b.action(1, "delete");
        assert_eq!(b.selected(), None);
    }

    #[test]
    fn a_newer_edit_recounts_what_was_still_counting() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert_eq!(b.begin_counts(0).1.len(), 3);
        b.counts.insert(b.stages[0].id.clone(), Count::Docs(9));
        assert_eq!(b.begin_counts(2).1.len(), 2, "$group had no answer yet");
        // Nothing runs past a new $lookup until its names are filled in.
        b.select(Some(0));
        b.add("$lookup");
        assert_eq!(b.rows(0)[1].hint.key, "builder_fill_in");
        assert!(b.begin_counts(1).1.is_empty());
        assert_eq!(b.preview_pipeline(1), None);
    }

    #[test]
    fn card_actions_forms_and_json() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert!(b.action(0, "down"));
        assert_eq!(b.stages[1].name, "$match");
        assert!(!b.move_match_first(), "a filter does not move over $group");
        assert!(b.action(1, "up"));
        assert!(b.action(2, "duplicate"));
        assert_eq!(b.enabled_names(), ["$match", "$group", "$limit", "$limit"]);
        assert!(b.action(3, "delete"));
        // $limit form: a whole number ≥ 0.
        let rows = b.rows(0);
        assert_eq!((rows[2].form.as_str(), rows[2].form_text.as_str(), rows[2].show_form), ("number", "5", true));
        assert!(b.form_edited(2, "20"));
        assert_eq!(b.stages[2].body, serde_json::json!(20));
        assert!(!b.form_edited(2, "x"), "not a number: unchanged");
        assert!(!b.form_edited(2, "1.5"), "not a whole number: unchanged");
        assert_eq!((b.rows(0)[2].form_text.as_str(), b.rows(0)[2].hint.key.as_str()), ("1.5", "builder_not_applied"));
        // $group: a structured form.
        assert_eq!(b.rows(0)[1].form, "group");
        assert!(!b.rows(0)[1].advanced);
        // JSON editing: applied once valid; the draft is kept meanwhile.
        assert!(!b.body_edited(1, "{ \"_id\": "));
        assert_eq!(b.rows(0)[1].hint.key, "builder_invalid_json");
        assert!(b.body_edited(1, "{ _id: \"$d\" }"), "mongosh syntax is fine");
        assert_eq!((b.rows(0)[1].hint.key.as_str(), b.rows(0)[1].body.as_str()), ("", "{ _id: \"$d\" }"), "kept as typed");
        assert!(b.body_edited(1, "{ \"_id\": \"$d\", \"x\": { \"$top\": 1 } }"));
        assert!(b.rows(0)[1].advanced, "no form for $top: JSON only");
        // $match form: chips.
        assert_eq!(b.rows(0)[0].form, "match");
        assert!(b.match_edit(0, |r| r.push(MatchRow { field: "total".into(), op: ChipOp::Gt, value: "100".into() })));
        assert_eq!(b.stages[0].body, serde_json::json!({ "status": "shipped", "total": { "$gt": 100 } }));
        assert_eq!(b.rows(0)[0].summary, "status = shipped, total > 100");
        // Form ↔ JSON toggle is view state only.
        assert!(!b.action(0, "form"));
        assert!(!b.rows(0)[0].show_form);
    }

    // StageCard.svelte `edit`: a form model that does not build a valid body stays a draft.
    #[test]
    fn structured_form_drafts_until_the_body_is_valid() {
        let mut b = Builder::default();
        b.sync("db.getCollection(\"o\").aggregate([{ \"$group\": { \"_id\": \"$a\", \"n\": { \"$sum\": 1 } } }])");
        assert!(!b.struct_edit(0, |f| forms::add(f, "by")), "empty by field: draft only");
        assert_eq!(b.stages[0].body, serde_json::json!({ "_id": "$a", "n": { "$sum": 1 } }));
        assert_eq!(forms::rows(&b.form_model(0).unwrap()).1.len(), 3, "the draft shows its empty row");
        assert!(b.struct_edit(0, |f| forms::edit(f, 1, "a", "b")));
        assert_eq!(b.stages[0].body["_id"], serde_json::json!({ "a": "$a", "b": "$b" }));
        assert_eq!(b.rows(0)[0].summary, "by a, b · count");
    }

    // pipelineTree.test.ts "stage clipboard (cut/copy/paste/duplicate)"
    // pipelineTree.test.ts (renameStage / nextSteps / addStep) + StageCard's operator picker.
    #[test]
    fn operator_picker_and_next_step_chips() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert_eq!(b.rows(0)[2].pick, stage_options().iter().position(|o| o.1 == "$limit").unwrap() as i32);
        // Another operator: the body becomes its default; the same operator changes nothing.
        assert!(!b.rename(2, "$limit"));
        assert!(b.rename(2, "$skip"));
        assert_eq!((b.stages[2].name.as_str(), &b.stages[2].body), ("$skip", &serde_json::json!(10)));
        assert!(!b.rename(9, "$skip"));
        // "Next?" follows the last enabled stage.
        let labels = |b: &Builder| b.next_steps().into_iter().map(|s| s.label).collect::<Vec<_>>();
        assert_eq!(labels(&b), ["Limit 10"]);
        assert!(b.action(2, "toggle"));
        assert_eq!(labels(&b), ["Sort by _id ↓", "Limit 10"], "the disabled $skip is skipped");
        assert!(b.add_step(1));
        assert_eq!((b.stages.len(), b.stages[3].name.as_str(), b.selected()), (4, "$limit", Some(3)));
        assert!(labels(&b).is_empty(), "nothing after $limit");
        assert!(!b.add_step(0));
        assert_eq!(labels(&Builder::default()), ["Filter ($match)", "Group ($group)"]);
    }

    #[test]
    fn stage_clipboard_is_shared_between_builders() {
        *lock(&CLIPBOARD) = None;
        let mut a = Builder::default();
        a.sync(SCRIPT);
        assert!(!a.action(0, "paste"), "pasting with an empty clipboard does nothing");
        assert!(!a.action(0, "copy"), "copy keeps the stages");
        assert_eq!(a.stages.len(), 3);
        let mut b = Builder::default();
        b.sync("db.getCollection(\"x\").aggregate([{ \"$limit\": 1 }])");
        assert!(b.action(0, "paste"));
        assert_eq!(b.enabled_names(), ["$limit", "$match"]);
        assert_ne!(b.stages[1].id, a.stages[0].id, "a pasted stage gets a fresh id");
        assert!(a.action(1, "cut"));
        assert_eq!(a.enabled_names(), ["$match", "$limit"]);
        assert!(a.action(1, "paste"));
        assert_eq!(a.enabled_names(), ["$match", "$limit", "$group"]);
        *lock(&CLIPBOARD) = None;
    }

    #[test]
    fn preview_counts_warnings_and_templates() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        let (p, stage, of) = b.preview_pipeline(1).unwrap();
        assert_eq!((stage, of), (2, 3));
        assert!(p.starts_with("[{\"$match\""));
        // Counts: every enabled card from the change on, none from a write stage on.
        b.select(Some(2));
        b.add("$out");
        assert_eq!(b.selected(), Some(3), "added after the selected card and selected");
        assert_eq!(b.preview_pipeline(3), None);
        assert_eq!(b.stages[3].body, serde_json::json!("REPLACE_WITH_COLLECTION_NAME"));
        let (_, jobs) = b.begin_counts(1);
        assert_eq!(jobs.len(), 2, "$group and $limit, not $out");
        assert!(jobs[1].1.ends_with("{\"$limit\":5}]"));
        assert_eq!(b.rows(0)[1].count.key, "builder_counting");
        b.counts.insert(b.stages[1].id.clone(), Count::Docs(0));
        b.counts.insert(b.stages[2].id.clone(), Count::Docs(1));
        let rows = b.rows(0);
        assert_eq!(rows[1].warning.key, "builder_warn_zero_docs");
        assert_eq!((rows[2].count.key.as_str(), rows[2].count.arg.as_str()), ("builder_docs_one", "1"));
        assert_eq!(rows[3].warning.key, "builder_warn_writes_disable_preview");
        // Index-based warning: the joined field has no index in the other collection.
        b.sync("db.getCollection(\"o\").aggregate([{ \"$lookup\": { \"from\": \"users\", \"localField\": \"u\", \"foreignField\": \"email\", \"as\": \"x\" } }])");
        assert_eq!(b.missing_indexes(), ["o", "users"]);
        assert!(b.missing_indexes().is_empty(), "requested once");
        assert_eq!(b.rows(0)[0].warning.key, "", "unknown while loading");
        b.set_indexes("users", &[r#"{"v":2,"key":{"_id":1},"name":"_id_"}"#.to_string()]);
        assert_eq!(b.rows(0)[0].warning.key, "builder_warn_lookup_unindexed");
        b.set_indexes("users", &[r#"{"key":{"email":1},"name":"email_1"}"#.to_string()]);
        assert_eq!(b.rows(0)[0].warning.key, "");
        // Templates ask first (TemplatePicker), then insert at the end.
        b.template(1);
        assert_eq!(b.tpl, Some((1, vec![String::new(), "10".into()])));
        assert!(!b.tpl_ready());
        assert!(!b.tpl_apply());
        b.tpl_edit(0, "city");
        assert!(b.tpl_ready());
        assert!(b.tpl_apply());
        assert_eq!(b.enabled_names(), ["$lookup", "$group", "$sort", "$limit"]);
        assert_eq!(b.stages[1].body, serde_json::json!({ "_id": "$city", "count": { "$sum": 1 } }));
        assert_eq!(b.stages[3].body, serde_json::json!(10));
        assert_eq!(b.tpl, None);
        assert!(stage_names().contains(&"$lookup"));
    }

    // StagePicker.svelte: `<optgroup>` per category, options "name — detail".
    #[test]
    fn stage_options_group_like_the_0_6_0_picker() {
        let o = stage_options();
        assert_eq!(o[0], ("filter", "", ""));
        assert_eq!(o[1], ("", "$match", "filter documents"));
        let heads: Vec<&str> = o.iter().filter(|r| !r.0.is_empty()).map(|r| r.0).collect();
        assert_eq!(heads, ["filter", "reshape", "group", "join", "output"]);
        let names: Vec<&str> = o.iter().filter(|r| r.0.is_empty()).map(|r| r.1).collect();
        assert_eq!(names, stage_names());
        assert!(o.iter().filter(|r| r.0.is_empty()).all(|r| !r.2.is_empty()), "every stage has its detail");
    }

    #[test]
    fn field_suggestions_come_from_the_previous_stage_output() {
        let mut b = Builder::default();
        b.sync(SCRIPT);
        assert_eq!(b.input_key(0), "__source");
        assert_eq!(b.input_key(2), b.stages[1].id);
        b.indexes.insert("orders".into(), Some(vec!["status".into(), "_id".into()]));
        let docs: Vec<Doc> = vec![serde_json::from_str(r#"{"_id":1,"status":"a","n":{"$numberInt":"2"}}"#).unwrap(), serde_json::from_str(r#"{"_id":2,"status":"b"}"#).unwrap()];
        b.set_fields(0, &docs);
        let st = b.fields.iter().find(|f| f.path == "status").unwrap();
        assert!(st.indexed);
        let n = b.fields.iter().find(|f| f.path == "n").unwrap();
        assert_eq!((n.ty.as_str(), n.presence), ("number", Some(0.5)));
        b.set_fields(1, &docs);
        assert!(!b.fields.iter().any(|f| f.indexed), "indexes only describe the collection itself");
        b.outputs.insert(b.stages[1].id.clone(), docs);
        b.invalidate_from(1);
        assert!(b.outputs.is_empty() && b.fields_at.is_none());
    }
}
