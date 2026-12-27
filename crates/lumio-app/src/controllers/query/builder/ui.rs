//! The builder half of `QueryTabs`: wiring, card counts / indexes / field samples on the runtime,
//! the stage preview, and pushing the cards to the window.

use std::sync::Arc;
use std::time::Duration;

use lumio_core::services::{index, query};
use lumio_core::state::AppState;
use lumio_domain::doc::Doc;
use lumio_domain::field_info::FieldInfo;
use lumio_domain::filter_chips::ChipOp;
use lumio_domain::pipeline_stages::pipeline_to_json;
use lumio_domain::script_outcome::DisplayMode;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::bridge::lock;
use crate::controllers::query::builder_forms as forms;
use crate::controllers::query::{editor, grid, now_ms, QueryTabs, ResultSnapshot, Tab, Text};

use super::*;

thread_local! {
    /// The tab and card whose rows the window shows (another one gets fresh inputs).
    static SHOWN: std::cell::RefCell<(u64, Option<String>)> = const { std::cell::RefCell::new((0, None)) };
}

/// `rows` in the model on screen, changing only the rows that differ: the inputs of the others (and
/// the one being typed into) stay. `fresh`: a new model instead.
fn put_rows<T: Clone + PartialEq + 'static>(shown: ModelRc<T>, rows: Vec<T>, fresh: bool) -> Option<ModelRc<T>> {
    let Some(model) = shown.as_any().downcast_ref::<VecModel<T>>().filter(|_| !fresh) else {
        return Some(ModelRc::new(VecModel::from(rows)));
    };
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, r) in rows.into_iter().enumerate() {
        match model.row_data(i) {
            None => model.push(r),
            Some(old) if old != r => model.set_row_data(i, r),
            _ => {}
        }
    }
    None
}

impl QueryTabs {
    pub(in crate::controllers::query) fn wire_builder(self: &Arc<Self>, ui: &AppWindow) {
        crate::controllers::suggest::init(ui);
        let g = ui.global::<QueryUi>();
        let options: Vec<crate::StageOption> =
            stage_options().into_iter().map(|(cat, name, detail)| crate::StageOption { cat: cat.into(), name: name.into(), detail: detail.into() }).collect();
        g.set_stage_options(ModelRc::new(VecModel::from(options)));
        let ops: Vec<slint::SharedString> = FORM_OPS.iter().map(|o| o.as_str().into()).collect();
        g.set_chip_ops(ModelRc::new(VecModel::from(ops)));
        let me = self.clone();
        g.on_stage_add(move |name| me.builder_edit(|b| {
            b.add(&name);
            true
        }));
        let me = self.clone();
        g.on_stage_template(move |i| {
            me.builder_edit(|b| {
                b.template(i.max(0) as usize);
                false
            });
            me.builder_load_fields_at_end();
        });
        let me = self.clone();
        g.on_tpl_edit(move |q, v| me.builder_edit(|b| {
            b.tpl_edit(q.max(0) as usize, &v);
            false
        }));
        let me = self.clone();
        g.on_tpl_apply(move || me.builder_edit(|b| b.tpl_apply()));
        let me = self.clone();
        g.on_tpl_cancel(move || me.builder_edit(|b| {
            b.tpl = None;
            false
        }));
        let me = self.clone();
        g.on_stage_action(move |i, a| me.builder_edit(|b| b.action(i.max(0) as usize, &a)));
        let me = self.clone();
        g.on_stage_body_edited(move |i, t| me.builder_edit(|b| b.body_edited(i.max(0) as usize, &t)));
        let me = self.clone();
        g.on_stage_form_edited(move |i, t| me.builder_edit(|b| b.form_edited(i.max(0) as usize, &t)));
        let me = self.clone();
        g.on_form_edit(move |row, field, value| me.builder_edit(|b| {
            let Some(i) = b.selected() else { return false };
            b.struct_edit(i, |f| forms::edit(f, row.max(0) as usize, &field, &value))
        }));
        let me = self.clone();
        g.on_form_add(move |what| me.builder_edit(|b| {
            let Some(i) = b.selected() else { return false };
            b.struct_edit(i, |f| forms::add(f, &what))
        }));
        let me = self.clone();
        g.on_form_remove(move |row| me.builder_edit(|b| {
            let Some(i) = b.selected() else { return false };
            b.struct_edit(i, |f| forms::remove(f, row.max(0) as usize))
        }));
        let me = self.clone();
        g.on_stage_rename(move |i, name| me.builder_edit(|b| b.rename(i.max(0) as usize, &name)));
        let me = self.clone();
        g.on_next_step(move |k| me.builder_edit(|b| b.add_step(k.max(0) as usize)));
        let me = self.clone();
        g.on_builder_dismiss(move || me.builder_edit(|b| {
            b.discarded = 0;
            false
        }));
        let me = self.clone();
        g.on_copy_pipeline(move || {
            let Some(id) = me.active_id() else { return };
            let Some(text) = me.with_tab(id, |t| {
                t.builder.copied = true;
                pipeline_to_json(&t.builder.stages)
            }) else {
                return;
            };
            me.b.with_ui(|ui| ui.invoke_copy_text(text.into()));
            me.refresh();
        });
        let me = self.clone();
        g.on_stage_select(move |i| me.stage_select(i.max(0) as usize));
        let me = self.clone();
        g.on_match_chip_edited(move |i, field, op, value| me.match_edit(|rows| {
            let (Some(r), Some(op)) = (rows.get_mut(i.max(0) as usize), op_of(&op)) else { return };
            *r = r.edited(&field, op, &value);
        }));
        let me = self.clone();
        g.on_match_chip_add(move || me.match_edit(|rows| rows.push(MatchRow { field: String::new(), op: ChipOp::Eq, value: String::new() })));
        let me = self.clone();
        g.on_match_chip_remove(move |i| me.match_edit(|rows| {
            let i = i.max(0) as usize;
            if i < rows.len() {
                rows.remove(i);
            }
        }));
    }

    /// Re-parses the editor text into the shown tab's cards (switching to Builder).
    pub(in crate::controllers::query) fn builder_sync_from_script(self: &Arc<Self>, id: u64) {
        let text = editor::text(id);
        let ns = (self.with_tab(id, |t| t.session.clone()).unwrap_or_default(), self.own_db(id));
        let from = self.with_tab(id, |t| {
            let b = &mut t.builder;
            let before = b.stages.clone();
            b.sync(&text);
            if b.read_from != ns {
                // Another session or database: nothing read so far applies.
                b.read_from = ns;
                b.indexes.clear();
                b.counts.clear();
                return Some(0);
            }
            first_change(&before, &b.stages).or_else(|| b.counts.is_empty().then_some(0))
        });
        if let Some(from) = from.flatten() {
            self.builder_after_edit(id, from, false);
        }
    }

    /// The database runs of tab `id` go to on its own session: the selected one belongs to another
    /// server while a session switch is still unconfirmed.
    fn own_db(&self, id: u64) -> String {
        let intended = self.intended_session(id);
        match self.with_tab(id, |t| (t.session.clone(), t.db.clone())) {
            Some((session, db)) if intended.is_some_and(|s| s != session) => db,
            _ => self.current_db(id),
        }
    }

    /// Where the pipeline of tab `id` reads: its own `getSiblingDB`, else the database runs go to.
    fn builder_ns(&self, id: u64) -> Option<(String, String, String)> {
        let current = self.own_db(id);
        let (session, target) = self.with_tab(id, |t| (t.session.clone(), t.builder.target.clone()))?;
        let db = target.db.unwrap_or(current);
        (!db.is_empty() && !target.coll.is_empty()).then_some((session, db, target.coll))
    }

    /// Applies a card edit to the shown tab; when the stages changed, regenerates the script and
    /// recounts from the first changed card.
    fn builder_edit(self: &Arc<Self>, f: impl FnOnce(&mut Builder) -> bool) {
        let Some(id) = self.active_id() else { return };
        // The script changed behind the cards: show it, never overwrite it with an old pipeline.
        let text = editor::text(id);
        if self.with_tab(id, |t| t.builder.is_synced_with(&text)) == Some(false) {
            self.builder_sync_from_script(id);
            return self.refresh();
        }
        let out = self.with_tab(id, |t| {
            if t.builder.parse_error {
                return (None, None, false); // the script is not what the cards say: never overwrite it
            }
            let before = t.builder.stages.clone();
            let sel_before = t.builder.selected.clone();
            let changed = f(&mut t.builder);
            let from = first_change(&before, &t.builder.stages);
            let script = (changed || from.is_some()).then(|| t.builder.regenerate());
            (script, from, sel_before != t.builder.selected)
        });
        let Some((script, from, reselected)) = out else { return };
        if let Some(script) = script {
            // Never call into the editor with the state locked: it reports the change back.
            editor::set_text(id, &script);
        }
        if let Some(from) = from {
            self.builder_after_edit(id, from, true);
        } else if reselected {
            self.builder_preview_selected(id, false);
        }
        // The shown preview belonged to a card that is gone.
        if reselected && self.with_tab(id, |t| t.builder.selected.is_none()) == Some(true) {
            return self.clear_preview();
        }
        self.refresh();
    }

    /// After a change at `from`: stale outputs / counts from there on, recount (debounced), load the
    /// index lists the warnings need, re-preview the selection and reload its field suggestions.
    /// `typing`: wait for a pause first.
    fn builder_after_edit(self: &Arc<Self>, id: u64, from: usize, typing: bool) {
        self.with_tab(id, |t| t.builder.invalidate_from(from));
        self.builder_counts(id, from);
        self.builder_indexes(id);
        self.builder_preview_selected(id, typing);
    }

    fn builder_counts(self: &Arc<Self>, id: u64, from: usize) {
        let ns = self.builder_ns(id);
        let Some((seq, jobs)) = self.with_tab(id, |t| {
            if let Some(task) = t.builder.count_task.take() {
                task.abort();
            }
            let counts = t.builder.begin_counts(from);
            if ns.is_none() {
                t.builder.counts.clear();
            }
            counts
        }) else {
            return;
        };
        let Some(ns) = ns else { return };
        let timeout = self.timeout_ms().min(COUNT_TIMEOUT_MS);
        self.builder_count_step(id, seq, Arc::new(ns), jobs, 0, timeout);
    }

    /// Counts card `k` of `jobs`, then the next one (each result shows as it arrives).
    fn builder_count_step(self: &Arc<Self>, id: u64, seq: u64, ns: Arc<(String, String, String)>, jobs: Vec<(String, String)>, k: usize, timeout: u64) {
        let Some((stage_id, pipeline)) = jobs.get(k).cloned() else { return };
        let (core, me, me2, ns2) = (self.b.core.clone(), self.clone(), self.clone(), ns.clone());
        let task = self.b.run_abortable(
            async move {
                if k == 0 {
                    tokio::time::sleep(Duration::from_millis(EDIT_DEBOUNCE_MS)).await;
                }
                if me2.with_tab(id, |t| t.builder.count_seq) != Some(seq) {
                    return None; // superseded by a newer edit
                }
                let (s, d, c) = (*ns2).clone();
                Some(query::aggregate_count(s, d, c, pipeline, Some(timeout), core.state::<AppState>()).await)
            },
            move |_, res| {
                let Some(res) = res else { return };
                let current = me.with_tab(id, |t| {
                    if t.builder.count_seq != seq {
                        return false;
                    }
                    t.builder.counts.insert(stage_id, res.map_or(Count::Error, Count::Docs));
                    true
                });
                if current == Some(true) {
                    me.refresh();
                    me.builder_count_step(id, seq, ns, jobs, k + 1, timeout);
                }
            },
        );
        self.with_tab(id, |t| t.builder.count_task = Some(task));
    }

    fn builder_indexes(self: &Arc<Self>, id: u64) {
        let Some((session, db, _)) = self.builder_ns(id) else { return };
        let wanted = self.with_tab(id, |t| t.builder.missing_indexes()).unwrap_or_default();
        for coll in wanted {
            let (core, s, d, c) = (self.b.core.clone(), session.clone(), db.clone(), coll.clone());
            let me = self.clone();
            self.b.run(async move { index::list_indexes(s, d, c, core.state::<AppState>()).await }, move |_, res| {
                // Unreadable: stays "unknown" (no warning), as 0.6.0's ignored failure.
                if let Ok(raw) = res {
                    me.with_tab(id, |t| t.builder.set_indexes(&coll, &raw));
                    me.refresh();
                }
            });
        }
    }

    /// Field suggestions for the input of stage `at` (FieldPicker): the sampled output of the stage
    /// before it, or the collection for the first stage (0.6.0 `fieldsAt`).
    fn builder_load_fields(self: &Arc<Self>, id: u64, at: usize, typing: bool) {
        let ns = self.builder_ns(id);
        let me2 = self.clone();
        let Some(job) = self.with_tab(id, |t| {
            let b = &mut t.builder;
            b.fields_seq += 1;
            let key = b.input_key(at);
            if let Some(docs) = b.outputs.get(&key).cloned() {
                b.set_fields(at, &docs);
                return None;
            }
            let pipeline = b.prefix_json(at.checked_sub(1))?.0;
            Some((pipeline, key, b.fields_seq))
        }) else {
            return self.refresh();
        };
        let (Some((pipeline, key, seq)), Some((session, db, coll))) = (job, ns) else { return self.refresh() };
        let (core, timeout) = (self.b.core.clone(), self.timeout_ms());
        let me = self.clone();
        self.b.run(
            async move {
                if typing {
                    tokio::time::sleep(Duration::from_millis(EDIT_DEBOUNCE_MS)).await;
                    if me2.with_tab(id, |t| t.builder.fields_seq) != Some(seq) {
                        return None;
                    }
                }
                query::aggregate(session, db, coll, pipeline, Some(0), Some(PREVIEW_SAMPLE_SIZE), Some(timeout), core.clone(), core.state::<AppState>())
                    .await
                    .map(|docs| docs.iter().filter_map(|d| serde_json::from_str::<Doc>(d.get()).ok()).collect::<Vec<Doc>>())
                    .ok() // no suggestions, as 0.6.0
            },
            move |_, docs| {
                let Some(docs) = docs else { return };
                me.with_tab(id, |t| {
                    // Sampled for an older pipeline: neither shown nor cached.
                    if t.builder.fields_seq == seq {
                        t.builder.outputs.insert(key, docs.clone());
                        t.builder.set_fields(at, &docs);
                    }
                });
                me.refresh();
            },
        );
    }

    fn builder_load_fields_at_end(self: &Arc<Self>) {
        let Some(id) = self.active_id() else { return };
        let Some(end) = self.with_tab(id, |t| t.builder.stages.len()) else { return };
        self.builder_load_fields(id, end, false);
    }

    fn match_edit(self: &Arc<Self>, f: impl FnOnce(&mut Vec<MatchRow>)) {
        self.builder_edit(|b| b.selected().is_some_and(|i| b.match_edit(i, f)));
    }

    pub(in crate::controllers::query) fn builder_move_match_first(self: &Arc<Self>, id: u64) -> bool {
        let script = self.with_tab(id, |t| (!t.builder.parse_error && t.builder.move_match_first()).then(|| t.builder.regenerate())).flatten();
        match script {
            Some(s) => {
                editor::set_text(id, &s);
                self.builder_after_edit(id, 0, false);
                true
            }
            None => false,
        }
    }

    /// Selecting a card previews the pipeline through it; selecting it again shows the run's result.
    fn stage_select(self: &Arc<Self>, i: usize) {
        let Some(id) = self.active_id() else { return };
        let Some(deselect) = self.with_tab(id, |t| {
            let deselect = t.builder.selected() == Some(i);
            t.builder.select((!deselect).then_some(i));
            deselect
        }) else {
            return;
        };
        if deselect {
            return self.clear_preview();
        }
        self.builder_preview_selected(id, false);
        self.refresh();
    }

    /// Previews the pipeline through the selected card and loads its field suggestions.
    fn builder_preview_selected(self: &Arc<Self>, id: u64, typing: bool) {
        let ns = self.builder_ns(id);
        let Some(Some((pipeline, seq, i, stage_id))) = self.with_tab(id, |t| {
            let i = t.builder.selected()?;
            t.abandon_preview();
            let b = &t.builder;
            Some((b.preview_pipeline(i), b.preview_seq, i, b.stages[i].id.clone()))
        }) else {
            return;
        };
        self.builder_load_fields(id, i, typing);
        let (Some((pipeline, stage, of)), Some((session, db, coll))) = (pipeline, ns) else { return };
        self.with_tab(id, |t| t.preview_loading = true);
        self.refresh();
        let (core, timeout) = (self.b.core.clone(), self.timeout_ms());
        let me = self.clone();
        let task = self.b.run_abortable(
            async move {
                if typing {
                    tokio::time::sleep(Duration::from_millis(EDIT_DEBOUNCE_MS)).await;
                }
                query::aggregate(session, db, coll, pipeline, Some(0), Some(PREVIEW_SAMPLE_SIZE), Some(timeout), core.clone(), core.state::<AppState>())
                    .await
                    .map(|docs| docs.iter().map(|d| d.get().to_string()).collect::<Vec<String>>())
                    .map_err(|e| Text::of_error(&e))
            },
            move |_, res| {
                if me.with_tab(id, |t| t.builder.preview_seq) != Some(seq) {
                    return;
                }
                me.with_tab(id, |t| t.preview_loading = false);
                match res {
                    Ok(rows) => {
                        me.with_tab(id, |t| {
                            let docs = rows.iter().filter_map(|r| serde_json::from_str::<Doc>(r).ok()).collect();
                            t.builder.outputs.insert(stage_id, docs);
                        });
                        me.show_preview(id, rows, stage, of)
                    }
                    Err(e) => {
                        me.with_tab(id, |t| t.preview_error = Some(e));
                        me.refresh();
                    }
                }
            },
        );
        self.with_tab(id, |t| t.builder.preview_task = Some(task));
    }

    /// The preview temporarily replaces the result; the run's own result comes back on
    /// `clear_preview` (never by re-running).
    pub fn show_preview(self: &Arc<Self>, id: u64, rows: Vec<String>, stage: usize, of: usize) {
        self.with_tab(id, |t| {
            if t.preview_stash.is_none() {
                t.preview_stash = Some(t.result.clone());
            }
            t.result = ResultSnapshot { mode: Some(DisplayMode::GridReadonly), total: rows.len(), ..Default::default() };
            t.preview = Some((stage, of));
        });
        grid::set_preview_rows(id, &rows);
        self.refresh();
    }

    pub(in crate::controllers::query) fn clear_preview(self: &Arc<Self>) {
        let Some(id) = self.active_id() else { return };
        let restored = self.with_tab(id, |t| {
            t.builder.selected = None;
            // A preview still on its way must not show up afterwards.
            t.abandon_preview();
            t.preview = None;
            match t.preview_stash.take() {
                Some(s) => {
                    t.result = s;
                    true
                }
                None => false,
            }
        });
        if restored == Some(true) {
            grid::restore_rows(id);
        }
        self.refresh();
    }

    /// `db`: the database shown for the tab.
    pub(in crate::controllers::query) fn push_builder(&self, ui: &AppWindow, t: &Tab, db: &str) {
        let g = ui.global::<QueryUi>();
        let b = &t.builder;
        let now = (t.id, b.selected.clone());
        let (other_tab, other_card) = SHOWN.with_borrow_mut(|s| {
            let changed = (s.0 != now.0, *s != now);
            *s = now;
            changed
        });
        let selected = b.selected();
        let stages = if b.parse_error { Vec::new() } else { b.rows(now_ms()) };
        if let Some(m) = put_rows(g.get_stages(), stages, other_tab) {
            g.set_stages(m);
        }
        g.set_builder_parse_error(b.parse_error);
        g.set_builder_discarded(b.discarded as i32);
        g.set_builder_coll(b.namespace().into());
        g.set_selected_stage(selected.map_or(-1, |i| i as i32));
        g.set_pipeline_copied(b.copied);
        let next: Vec<slint::SharedString> = if b.parse_error { Vec::new() } else { b.next_steps().into_iter().map(|s| s.label.into()).collect() };
        if let Some(m) = put_rows(g.get_next_steps(), next, other_tab) {
            g.set_next_steps(m);
        }
        g.set_has_stage_clipboard(lock(&CLIPBOARD).is_some());
        let (stage, of) = t.preview.unwrap_or((0, 0));
        g.set_preview_stage(stage as i32);
        g.set_preview_of(of as i32);
        let conditions = selected.and_then(|i| b.match_rows(i).map(|c| (i, c)));
        g.set_match_stage(conditions.as_ref().map_or(-1, |(i, _)| *i as i32));
        let rows: Vec<MatchChipRow> =
            conditions.map(|(_, c)| c).unwrap_or_default().iter().map(|r| MatchChipRow { field: r.field.as_str().into(), op: r.op.as_str().into(), value: r.value.as_str().into() }).collect();
        if let Some(m) = put_rows(g.get_match_chips(), rows, other_card) {
            g.set_match_chips(m);
        }
        // Structured form of the selected card.
        let form = selected.and_then(|i| b.form_model(i).filter(|f| !forms::kind_of(f).is_empty()).map(|f| (i, f)));
        let (check, frows) = form.as_ref().map(|(_, f)| forms::rows(f)).unwrap_or_default();
        g.set_form_stage(form.as_ref().map_or(-1, |(i, _)| *i as i32));
        g.set_form_check(check);
        let frows: Vec<FormRow> =
            frows.into_iter().map(|r| FormRow { kind: r.kind.into(), a: r.a.into(), b: r.b.into(), c: r.c.into(), idx: r.idx, removable: r.removable }).collect();
        if let Some(m) = put_rows(g.get_form_rows(), frows, other_card) {
            g.set_form_rows(m);
        }
        // Field suggestions: for the selected card's input, or the end (template questions).
        let target = if b.tpl.is_some() { Some(b.stages.len()) } else { selected };
        let fields: &[FieldInfo] = if target.is_some() && b.fields_at == target { &b.fields } else { &[] };
        g.set_stage_fields(crate::controllers::suggest::fields(fields));
        let colls = self.sessions.coll_context(&t.session, b.target.db.as_deref().unwrap_or(db)).map(|c| c.2).unwrap_or_default();
        g.set_builder_collections(crate::controllers::suggest::labels(&colls));
        // Template questions.
        g.set_tpl_picked(b.tpl.as_ref().map_or(-1, |(i, _)| *i as i32));
        let qs: Vec<TplQuestion> = b
            .tpl
            .as_ref()
            .map(|(i, answers)| {
                template_questions(TEMPLATES[*i])
                    .iter()
                    .zip(answers)
                    .map(|((k, kind), v)| TplQuestion { key: (*k).into(), kind: (*kind).into(), value: v.as_str().into() })
                    .collect()
            })
            .unwrap_or_default();
        let other_template = g.get_tpl_questions().row_count() != qs.len();
        if let Some(m) = put_rows(g.get_tpl_questions(), qs, other_tab || other_template) {
            g.set_tpl_questions(m);
        }
        g.set_tpl_ready(b.tpl_ready());
    }
}
