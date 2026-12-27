//! Cell edits (0.6.0 `commitEditFlow`: in the cell or a dialog, written at once with undo, or staged
//! when View › Review cell edits before saving is on) and document deletes with confirmation.

use std::collections::HashSet;
use std::sync::Arc;

use lumio_core::services::{mutation, query};
use lumio_core::state::AppState;
use lumio_domain::confirm_policy::{confirm_level, describe_destructive, DestructiveOp, DestructiveTarget};
use lumio_domain::doc::Doc;
use lumio_domain::docid::id_json;
use lumio_domain::environment::Environment;
use lumio_domain::mongosh::update_one_cmd;
use lumio_domain::pending_edits::PendingEdit;
use lumio_domain::schema::get_by_path;
use lumio_domain::undo::UndoKind;
use slint::ComponentHandle;

use crate::bridge::lock;
use crate::controllers::collection_edit::{cell_seed, cell_undo, commit_request, edit_value, fetch_doc, ids_filter, EditKind};
use crate::controllers::grid_bridge::{self as gb, View};
use crate::controllers::settings::{stage_cell_edits, STAGE_EDITS_KEY};
use crate::controllers::toasts;
use crate::controllers::undo::{self, UNDO_DELETE_CAP};
use crate::msg::msg;
use crate::{AppWindow, CollUi, Msg, ToastLevel};

use super::*;

/// What a staged commit did: edits attempted (they leave the list), written, matching no document,
/// timed for the command log, and the error that stopped it.
#[derive(Default)]
pub(crate) struct Committed {
    pub attempted: Vec<PendingEdit>,
    pub written: Vec<PendingEdit>,
    /// Not written, the stored value being another one now (`before`: that value).
    pub changed: Vec<PendingEdit>,
    pub missing: usize,
    pub logged: Vec<(PendingEdit, u64)>,
    pub error: Option<Msg>,
}

/// How a confirmed delete ended.
pub(crate) enum Deleted {
    /// Documents deleted (or why not) and their copies.
    Ran(Result<u64, Msg>, Option<Vec<Doc>>),
    /// Nothing deleted: these `_id`s could not be copied for undo.
    NoCopy(Vec<String>),
}

/// Writes staged edits one by one until an error; an edit whose stored value is another one now is not written.
pub(crate) async fn write_staged(core: &lumio_core::Core, (s, d, c): (String, String, String), edits: Vec<PendingEdit>) -> Committed {
    let mut r = Committed::default();
    for e in edits {
        let Some((filter, update)) = commit_request(&e) else {
            r.attempted.push(e);
            continue;
        };
        let started = std::time::Instant::now();
        let matched = match mutation::update_one(s.clone(), d.clone(), c.clone(), Some(filter), update, false, None, core.state::<AppState>()).await {
            Ok(res) => res.matched > 0,
            Err(err) => {
                r.error = Some(crate::msg::error_msg(&err));
                break;
            }
        };
        r.logged.push((e.clone(), started.elapsed().as_millis() as u64));
        if matched {
            r.attempted.push(e.clone());
            r.written.push(e);
            continue;
        }
        match fetch_doc(core.clone(), (s.clone(), d.clone(), c.clone()), e.id_json.clone()).await {
            Ok(doc) => {
                r.attempted.push(e.clone());
                r.changed.push(PendingEdit { before: get_by_path(&doc, &e.path).cloned(), ..e });
            }
            Err(m) if m.key == "undo_gone" => {
                r.attempted.push(e);
                r.missing += 1;
            }
            Err(m) => {
                r.error = Some(m);
                break;
            }
        }
    }
    r
}

/// Copies the documents for undo, then deletes them.
pub(crate) async fn delete_with_copies(core: &lumio_core::Core, (s, d, c): (String, String, String), ids: Vec<String>, filter: String, without_copy: bool) -> Deleted {
    let copies = if ids.len() <= UNDO_DELETE_CAP {
        let wanted: HashSet<&String> = ids.iter().collect();
        let read = query::find_raw_by_ids(s.clone(), d.clone(), c.clone(), ids.clone(), core.state::<AppState>()).await;
        let docs = read.ok().map(|texts| texts.iter().filter_map(|t| serde_json::from_str::<Doc>(t).ok()).filter(|doc| id_json(doc).is_some_and(|i| wanted.contains(&i))).collect::<Vec<_>>());
        if docs.is_none() && !without_copy {
            return Deleted::NoCopy(ids);
        }
        docs
    } else {
        None
    };
    let res = mutation::delete_many(s, d, c, Some(filter), false, core.state::<AppState>()).await.map_err(|e| crate::msg::error_msg(&e));
    Deleted::Ran(res, copies)
}

impl crate::bridge::Recover for Deleted {
    fn panicked() -> Self {
        Deleted::Ran(Err(<Msg as crate::bridge::PanicError>::panicked()), None)
    }
}

/// A panicked commit: nothing written, the error shown (the edits stay staged).
impl crate::bridge::Recover for Committed {
    fn panicked() -> Self {
        Committed { error: Some(<Msg as crate::bridge::PanicError>::panicked()), ..Default::default() }
    }
}

impl CollectionTabs {
    /// Opens the editor for `path` of document `row` (0.6.0 `startEdit`): in the cell, or the dialog
    /// for long strings and objects / arrays (a staged value is edited further).
    pub(crate) fn begin_edit(self: &Arc<Self>, id: u64, row: usize, path: &str) {
        crate::controllers::grid_menu::release_edit();
        if lock(&self.st).edit.as_ref().is_some_and(|e| e.saving) {
            return;
        }
        self.close_editor();
        let Some(doc) = gb::doc(id, row) else { return };
        let Some(id_json) = id_json(&doc) else {
            return self.status(msg("collection_view_no_id_update", &[]));
        };
        let current = get_by_path(&doc, path).cloned();
        let Some((text, kind)) = cell_seed(&doc, path) else {
            return self.status(msg("err_inline_unsupported", &[]));
        };
        let projected = lock(&self.st).tab(id).is_some_and(|t| t.rows_projected);
        if projected && current.as_ref().is_some_and(|v| v.is_object() || v.is_array()) {
            return self.fetch_then_edit(id, row, path, id_json);
        }
        self.open_cell_editor(id, row, path, id_json, current, &text, kind);
    }

    /// Hidden columns are missing from the loaded value: the stored one is read and edited, else
    /// saving would delete them.
    fn fetch_then_edit(self: &Arc<Self>, id: u64, row: usize, path: &str, id_json: String) {
        let Some(ns) = self.tab_target(id) else { return };
        let read = fetch_doc(self.b.core.clone(), ns, id_json.clone());
        let (me, path) = (self.clone(), path.to_string());
        self.b.run(read, move |ui, res| match res {
            Ok(full) => me.edit_fetched(id, row, &path, id_json, &full),
            Err(m) => toasts::push(ui, ToastLevel::Error, m),
        });
    }

    /// The whole stored document arrived: staged edits of it are put back on top.
    pub(crate) fn edit_fetched(&self, id: u64, row: usize, path: &str, id_json: String, full: &Doc) {
        let same_row = gb::doc(id, row).as_ref().and_then(lumio_domain::docid::id_json).as_deref() == Some(id_json.as_str());
        let (current, seed) = {
            let mut st = lock(&self.st);
            if !same_row || st.edit.is_some() || st.shown != Some(id) {
                return;
            }
            let Some((s, d, c)) = st.tab(id).map(|t| (t.session.clone(), t.db.clone(), t.coll.clone())) else { return };
            let staged = st.edits.list(&s, &d, &c).iter().filter(|e| e.id_json == id_json).cloned().collect::<Vec<_>>();
            let doc = staged.iter().fold(full.clone(), |acc, e| lumio_domain::celledit::set_by_path(&acc, &e.path, e.after.clone()));
            (get_by_path(&doc, path).cloned(), cell_seed(&doc, path))
        };
        let Some((text, kind)) = seed else { return };
        self.open_cell_editor(id, row, path, id_json, current, &text, kind);
    }

    #[allow(clippy::too_many_arguments)]
    fn open_cell_editor(&self, id: u64, row: usize, path: &str, id_json: String, current: Option<serde_json::Value>, text: &str, kind: EditKind) {
        // Only the table draws the in-cell editor.
        let in_table = lock(&self.st).tab(id).is_some_and(|t| t.view == View::Table);
        let inline = in_table && kind != EditKind::Modal;
        lock(&self.st).edit = Some(EditCtx { tab: id, row, id_json, path: path.to_string(), original: current, kind, inline, saving: false });
        self.b.with_ui(|ui| {
            let g = ui.global::<CollUi>();
            g.set_edit_error(Msg::default());
            if inline {
                gb::begin_inline_edit(id, row, path, text);
            } else {
                g.set_edit_path(path.into());
                g.set_edit_text(text.into());
                g.set_edit_multiline(true);
                g.set_edit_open(true);
            }
        });
    }

    /// Closes the open editor (inline or dialog) without writing.
    fn close_editor(&self) {
        let Some(ctx) = lock(&self.st).edit.take() else { return };
        self.b.with_ui(|ui| {
            let g = ui.global::<CollUi>();
            g.set_edit_error(Msg::default());
            if ctx.inline {
                gb::end_inline_edit(ctx.tab);
            } else {
                g.set_edit_open(false);
            }
        });
    }

    /// The open editor if it is the one at `row` / `path` of view `id`, not being written, and (inline)
    /// still open in the grid (a new page or search closes it).
    fn editor_at(&self, id: u64, row: usize, path: &str) -> Option<EditCtx> {
        lock(&self.st)
            .edit
            .clone()
            .filter(|e| e.tab == id && e.row == row && e.path == path && !e.saving)
            .filter(|e| !e.inline || gb::inline_edit(id).is_some_and(|g| g.row == row && g.path == path))
    }

    /// The command log line of a cell write (0.6.0 `commandLog.pushTimed(updateOneCmd(…))`).
    fn log_cell_write(&self, session: &str, coll: &str, edit: &PendingEdit, ms: u64) {
        if let (Some((filter, update)), Some((docs, _))) = (commit_request(edit), self.links.get()) {
            docs.log_write(session, update_one_cmd(coll, &filter, &update), ms);
        }
    }

    /// Edit dialog Save.
    pub(crate) fn edit_commit(self: &Arc<Self>, text: &str) {
        let Some(ctx) = lock(&self.st).edit.clone().filter(|e| !e.inline && !e.saving) else { return };
        self.commit_value(ctx, text, false);
    }

    /// Inline editor Enter (`advance`: bare Enter, then the next row's cell).
    pub(super) fn inline_commit(self: &Arc<Self>, id: u64, row: usize, path: &str, text: &str, advance: bool) {
        let Some(ctx) = self.editor_at(id, row, path).filter(|e| e.inline) else { return };
        self.commit_value(ctx, text, advance);
    }

    /// The inline editor closed itself (Escape, or left unchanged).
    pub(super) fn inline_cancelled(&self, id: u64) {
        let mut st = lock(&self.st);
        if st.edit.as_ref().is_some_and(|e| e.inline && e.tab == id) {
            st.edit = None;
            drop(st);
            self.b.with_ui(|ui| ui.global::<CollUi>().set_edit_error(Msg::default()));
        }
    }

    /// The inline editor lost focus with a changed value: Save or discard (0.6.0 `cellEditBlur`).
    pub(super) fn inline_blurred(self: &Arc<Self>, id: u64, row: usize, path: String, text: String) {
        if self.editor_at(id, row, &path).is_none() {
            return;
        }
        let (save, discard) = (self.clone(), self.clone());
        self.b.with_ui(|ui| {
            crate::controllers::grid_menu::ask_blur(ui, move || save.inline_commit(id, row, &path, &text, false), move || discard.close_editor());
        });
    }

    /// 0.6.0 `commitEdit`: the typed value is checked against the stored type, then staged (View ›
    /// Review cell edits before saving) or written at once (`$set` of the one path, app-wide undo).
    fn commit_value(self: &Arc<Self>, ctx: EditCtx, text: &str, advance: bool) {
        let after = match edit_value(ctx.original.as_ref(), &ctx.kind, text) {
            Ok(v) => v,
            Err(key) => return self.b.with_ui(|ui| ui.global::<CollUi>().set_edit_error(msg(key, &[]))),
        };
        let Some(ns) = self.tab_target(ctx.tab) else { return };
        // The staged "before" is the stored value, not an earlier staged one (stage_edit keeps it).
        let edit = PendingEdit { id_json: ctx.id_json.clone(), path: ctx.path.clone(), before: ctx.original.clone(), after };
        if stage_cell_edits(self.prefs.get(STAGE_EDITS_KEY).as_deref()) {
            let pending = {
                let mut st = lock(&self.st);
                st.edits.stage(&ns.0, &ns.1, &ns.2, edit);
                st.edits.list(&ns.0, &ns.1, &ns.2).to_vec()
            };
            self.close_editor();
            gb::set_pending(ctx.tab, &pending);
            self.b.with_ui(|ui| self.push(ui));
            if advance {
                self.advance_edit(ctx.tab, ctx.row, &ctx.path);
            }
            return;
        }
        let Some((filter, update)) = commit_request(&edit) else { return };
        if let Some(e) = lock(&self.st).edit.as_mut() {
            e.saving = true;
        }
        if ctx.inline {
            gb::set_inline_edit_saving(ctx.tab, true);
        }
        let core = self.b.core.clone();
        let me = self.clone();
        let (s, d, c) = ns.clone();
        self.b.run(
            async move {
                let started = std::time::Instant::now();
                let res = mutation::update_one(s, d, c, Some(filter), update, false, None, core.state::<AppState>()).await;
                res.map(|r| (r.matched, started.elapsed().as_millis() as u64)).map_err(|e| crate::msg::error_msg(&e))
            },
            move |_, res| me.edit_written(ctx.tab, ns, edit, ctx.row, advance, res),
        );
    }

    /// The immediate write answered (`res`: documents matched and the time it took, or why it failed).
    /// Every answered write is logged; undo records every written edit; the loaded document gets the
    /// value; the editor closes (and moves to the next row for `advance`) only if it is still the one
    /// that was written. A failure keeps it open with the reason (0.6.0 `commitEditFlow`); if it went
    /// away meanwhile (new page, search) its context goes too and a failure is a toast.
    pub(crate) fn edit_written(self: &Arc<Self>, id: u64, ns: (String, String, String), edit: PendingEdit, row: usize, advance: bool, res: Result<(u64, u64), Msg>) {
        if let Ok((_, ms)) = res {
            self.log_cell_write(&ns.0, &ns.2, &edit, ms);
        }
        let res = match res {
            Ok((0, _)) => Err(msg("edit_changed_meanwhile", &[])),
            Ok(_) => Ok(()),
            Err(m) => Err(m),
        };
        if res.is_ok() {
            undo::record(&ns.0, &ns.1, &ns.2, cell_undo(&edit));
            gb::patch_doc(id, &edit);
        }
        let ctx = lock(&self.st).edit.clone().filter(|e| e.tab == id && e.row == row && e.path == edit.path && e.saving);
        let Some(ctx) = ctx.filter(|e| !e.inline || gb::inline_edit(id).is_some_and(|g| g.row == row && g.path == edit.path)) else {
            // 0.6.0 `finally { saving = false }`: a written context never stays stuck.
            {
                let mut st = lock(&self.st);
                if st.edit.as_ref().is_some_and(|e| e.tab == id && e.row == row && e.path == edit.path && e.saving) {
                    st.edit = None;
                }
            }
            return self.b.with_ui(|ui| {
                if let Err(m) = res {
                    toasts::push(ui, ToastLevel::Error, m);
                }
                self.push(ui);
            });
        };
        match res {
            Ok(()) => {
                self.close_editor();
                self.b.with_ui(|ui| self.push(ui));
                if advance && ctx.inline {
                    self.advance_edit(id, row, &edit.path);
                }
            }
            Err(m) => {
                if let Some(e) = lock(&self.st).edit.as_mut() {
                    e.saving = false;
                }
                self.b.with_ui(|ui| {
                    if ctx.inline {
                        gb::set_inline_edit_saving(id, false);
                    }
                    ui.global::<CollUi>().set_edit_error(m);
                });
            }
        }
    }

    /// Bare Enter: the next row's cell of the same column, if there is one (0.6.0 `commitAndAdvance`).
    fn advance_edit(self: &Arc<Self>, id: u64, row: usize, path: &str) {
        if row + 1 < gb::doc_count(id) {
            self.begin_edit(id, row + 1, path);
        }
    }

    pub(super) fn discard_pending(&self, id: u64) {
        {
            let mut st = lock(&self.st);
            if let Some((s, d, c)) = st.tab(id).map(|t| (t.session.clone(), t.db.clone(), t.coll.clone())) {
                st.edits.discard(&s, &d, &c);
            }
        }
        gb::set_pending(id, &[]);
        self.b.with_ui(|ui| self.push(ui));
    }

    /// Commit: one `update_one({_id}, {$set})` per staged edit (audited, read-only sessions refuse).
    /// Each written edit lands on the app-wide undo stack (one toast for the batch, as 0.6.0). One
    /// commit per namespace at a time, whichever view started it.
    pub(super) fn commit_pending(self: &Arc<Self>, id: u64) {
        let job = {
            let mut st = lock(&self.st);
            let Some((s, d, c, loading)) = st.tab(id).map(|t| (t.session.clone(), t.db.clone(), t.coll.clone(), t.loading)) else { return };
            if loading {
                return;
            }
            let Some(edits) = st.edits.begin_commit(&s, &d, &c) else { return };
            if let Some(t) = st.tab(id) {
                t.loading = true;
            }
            (s, d, c, edits)
        };
        self.b.with_ui(|ui| self.push(ui));
        let (session, db, coll, edits) = job;
        let core = self.b.core.clone();
        let me = self.clone();
        let (s, d, c) = (session.clone(), db.clone(), coll.clone());
        self.b.run(
            async move { write_staged(&core, (s, d, c), edits).await },
            move |ui, r| me.pending_committed(ui, id, (session, db, coll), r),
        );
    }

    /// The staged commit of `ns` (started from view `id`) answered: only the edits it attempted leave
    /// the list (0.6.0 `pendingEdits.commit`).
    pub(crate) fn pending_committed(self: &Arc<Self>, ui: &AppWindow, id: u64, ns: (String, String, String), r: Committed) {
        let (session, db, coll) = ns;
        for (e, ms) in &r.logged {
            self.log_cell_write(&session, &coll, e, *ms);
        }
        if let Some(u) = undo::get() {
            for e in &r.written {
                u.record(&session, &db, &coll, cell_undo(e), false);
            }
        }
        let (view, pending) = {
            let mut st = lock(&self.st);
            if let Some(t) = st.tab(id) {
                t.loading = false;
            }
            st.edits.finish_commit(&session, &db, &coll, &r.attempted);
            for e in &r.changed {
                if !st.edits.list(&session, &db, &coll).iter().any(|p| p.id_json == e.id_json && p.path == e.path) {
                    st.edits.stage(&session, &db, &coll, e.clone());
                }
            }
            // The namespace's view now, which may be a new one if the user switched away and back.
            let view = st.views.iter().find(|t| t.session == session && t.db == db && t.coll == coll).map(|t| t.id);
            (view, st.edits.list(&session, &db, &coll).to_vec())
        };
        if let Some(v) = view {
            gb::set_pending(v, &pending);
        }
        if !r.written.is_empty() {
            let n = r.written.len().to_string();
            let done = if r.written.len() == 1 { msg("pending_committed_one", &[]) } else { msg("pending_committed", &[&n]) };
            toasts::push(ui, ToastLevel::Success, done);
        }
        if !r.changed.is_empty() {
            toasts::push(ui, ToastLevel::Error, msg("pending_changed", &[&r.changed.len().to_string()]));
        }
        if r.missing > 0 {
            let m = if r.missing == 1 { msg("pending_missing_one", &[]) } else { msg("pending_missing", &[&r.missing.to_string()]) };
            toasts::push(ui, ToastLevel::Error, m);
        }
        if let Some(m) = r.error {
            toasts::push(ui, ToastLevel::Error, m);
        }
        if let Some(v) = view {
            self.load(v, false);
        }
    }

    /// Delete selected: the confirm policy of the session's environment decides between a plain
    /// confirmation and typing the collection name.
    pub(crate) fn begin_delete(self: &Arc<Self>, id: u64, view: View) {
        let rows = gb::target_docs(id, view);
        if rows.is_empty() {
            return;
        }
        let docs: Vec<Doc> = rows.iter().filter_map(|&r| gb::doc(id, r)).collect();
        if docs.iter().any(|d| id_json(d).is_none()) {
            return self.status(msg("collection_view_selection_missing_id_delete", &[]));
        }
        self.begin_delete_docs(id, docs);
    }


    /// Asks to delete these documents of tab `id` (drawer Delete, Delete selected).
    pub(crate) fn begin_delete_docs(self: &Arc<Self>, id: u64, docs: Vec<Doc>) {
        let Some((session, db, coll)) = self.tab_target(id) else { return };
        let me = self.clone();
        self.ask_delete(&session, &db, &coll, &docs, move |_| me.load(id, true));
    }

    /// The delete confirmation (destructive policy of the session's environment) for documents of
    /// `db.coll`; once deleted (with an undo snapshot) `done` runs. Also used by query results.
    pub fn ask_delete(&self, session: &str, db: &str, coll: &str, docs: &[Doc], done: impl FnOnce(&AppWindow) + Send + 'static) {
        let ids: Option<Vec<String>> = docs.iter().map(id_json).collect();
        let Some(ids) = ids.filter(|v| !v.is_empty()) else {
            return self.status(msg("collection_view_no_id_delete", &[]));
        };
        let env = self.session_info(session, db).and_then(|(e, _, _)| Environment::parse(&e)).unwrap_or_default();
        let n = ids.len();
        let op = if n == 1 { DestructiveOp::DeleteOne } else { DestructiveOp::DeleteMany };
        let level = confirm_level(env, op, Some(n as u64));
        let target = DestructiveTarget { db: db.to_string(), coll: Some(coll.to_string()), ..DestructiveTarget::default() };
        let desc = describe_destructive(op, &target, Some(n as u64), level, n <= UNDO_DELETE_CAP);
        let count = n.to_string();
        let (title, action) = if n == 1 {
            (msg("destructive_title_deleteOne", &[]), msg("destructive_action_deleteOne", &[]))
        } else {
            (msg("destructive_title_deleteMany", &[]), msg("destructive_action_deleteMany", &[&count]))
        };
        let dialog = (title, action, desc.expected_name.unwrap_or_default());
        self.show_delete(DeleteJob { session: session.into(), db: db.into(), coll: coll.into(), ids, done: Box::new(done), dialog, without_copy: false });
    }

    fn show_delete(&self, job: DeleteJob) {
        let (title, action, expected) = job.dialog.clone();
        lock(&self.st).delete = Some(job);
        self.b.with_ui(|ui| {
            let g = ui.global::<CollUi>();
            g.set_delete_title(title);
            g.set_delete_action(action);
            g.set_delete_expected(expected.into());
            g.set_delete_open(true);
        });
    }

    /// Confirmed: full copies first (the grid may hold projected rows; an encrypting session's
    /// ciphertext is read as stored) so the delete can be undone, then `delete_many` by `_id`. Without
    /// those copies nothing is deleted until the user confirms once more.
    pub(super) fn confirm_delete(self: &Arc<Self>) {
        let Some(job) = lock(&self.st).delete.take() else { return };
        self.b.with_ui(|ui| ui.global::<CollUi>().set_delete_open(false));
        let DeleteJob { session, db, coll, ids, done, dialog, without_copy } = job;
        let Some(filter) = ids_filter(&ids) else { return };
        let core = self.b.core.clone();
        let me = self.clone();
        let (s, d, c) = (session.clone(), db.clone(), coll.clone());
        self.b.run(
            async move { delete_with_copies(&core, (s, d, c), ids, filter, without_copy).await },
            move |ui, end| {
                let (res, snapshot) = match end {
                    Deleted::Ran(res, snapshot) => (res, snapshot),
                    Deleted::NoCopy(ids) => {
                        toasts::push(ui, ToastLevel::Error, msg("delete_no_copy", &[]));
                        // Another delete may be waiting for its answer by now.
                        if lock(&me.st).delete.is_none() {
                            me.show_delete(DeleteJob { session, db, coll, ids, done, dialog, without_copy: true });
                        }
                        return;
                    }
                };
                match res {
                    Ok(n) => match snapshot.filter(|s| !s.is_empty()) {
                        Some(docs) => undo::record(&session, &db, &coll, UndoKind::Delete { docs }),
                        None => toasts::push(ui, ToastLevel::Success, msg("collection_view_bulk_deleted", &[&n.to_string()])),
                    },
                    Err(m) => toasts::push(ui, ToastLevel::Error, m),
                }
                done(ui);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::collection_edit::id_filter;
    use lumio_core::state::Session;
    use mongodb::bson::{doc, Document};
    use serde_json::json;

    /// Writes only to `lumio_test_edits.cells` (dropped at the end).
    #[test]
    #[ignore = "needs a MongoDB server (LUMIO_TEST_MONGO_URI, default mongodb://localhost:27017)"]
    fn edits_and_deletes_never_lose_what_others_wrote() {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(edits_and_deletes());
    }

    async fn edits_and_deletes() {
        let uri = std::env::var("LUMIO_TEST_MONGO_URI").unwrap_or_else(|_| "mongodb://localhost:27017".into());
        let root = std::env::temp_dir().join(format!("lumio-app-edits-{}", std::process::id()));
        let core = lumio_core::Core::new(lumio_core::Paths::rooted_at(&root), lumio_core::Sink::noop());
        let client = mongodb::Client::with_uri_str(&uri).await.unwrap();
        let db = client.database("lumio_test_edits");
        db.drop().await.unwrap();
        let coll = db.collection::<Document>("cells");
        coll.insert_one(doc! { "_id": 1, "o": { "a": 1, "b": 1 }, "l": [1, { "x": f64::NAN }], "d": 1.5, "n": null, "big": 5_i64 }).await.unwrap();
        core.state::<AppState>().insert_session("s".into(), Session::new(client.clone(), false, "S".into(), String::new())).await;
        let ns = || ("s".to_string(), "lumio_test_edits".to_string(), "cells".to_string());
        let id = json!({ "$numberInt": "1" }).to_string();
        let read = || async { fetch_doc(core.clone(), ns(), json!({ "$numberInt": "1" }).to_string()).await.unwrap() };
        let staged = |doc: &Doc, path: &str| PendingEdit { id_json: id.clone(), path: path.into(), before: get_by_path(doc, path).cloned(), after: json!("new") };

        // Every kind of unchanged value is matched and written.
        let seen = read().await;
        let r = write_staged(&core, ns(), ["l.1.x", "l", "d", "n", "big", "absent"].map(|p| staged(&seen, p)).to_vec()).await;
        assert_eq!((r.written.len(), r.changed.len(), r.missing), (5, 1, 0), "`l` changed with its own element");
        assert!(r.error.is_none());

        // Someone else changes o.b: the stale object is not written over it.
        let seen = read().await;
        coll.update_one(doc! { "_id": 1 }, doc! { "$set": { "o.b": 2 } }).await.unwrap();
        let r = write_staged(&core, ns(), vec![staged(&seen, "o")]).await;
        assert!(r.written.is_empty() && r.missing == 0);
        assert_eq!(r.changed[0].before, get_by_path(&read().await, "o").cloned(), "staged again on the present value");
        assert_eq!(coll.find_one(doc! { "_id": 1 }).await.unwrap().unwrap().get_document("o").unwrap(), &doc! { "a": 1, "b": 2 });
        assert_eq!(write_staged(&core, ns(), r.changed).await.written.len(), 1);

        // No copy, no delete; confirmed again it goes on. An unknown session cannot be read.
        let filter = id_filter(&id).unwrap();
        let lost = ("gone".to_string(), ns().1, ns().2);
        assert!(matches!(delete_with_copies(&core, lost.clone(), vec![id.clone()], filter.clone(), false).await, Deleted::NoCopy(ids) if ids == [id.clone()]));
        assert!(matches!(delete_with_copies(&core, lost, vec![id.clone()], filter.clone(), true).await, Deleted::Ran(Err(_), None)));
        assert!(matches!(delete_with_copies(&core, ns(), vec![id.clone()], filter, false).await, Deleted::Ran(Ok(1), Some(docs)) if docs.len() == 1));
        assert_eq!(write_staged(&core, ns(), vec![staged(&seen, "d")]).await.missing, 1);
        db.drop().await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
