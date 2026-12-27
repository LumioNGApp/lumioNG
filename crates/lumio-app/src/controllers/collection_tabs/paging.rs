//! Paging of a collection tab: page loads (with a race guard), page size, show all.

use std::sync::Arc;

use lumio_domain::paging::{clamp_page, skip_for, SHOW_ALL_WARN_THRESHOLD};
use slint::ComponentHandle;

use crate::bridge::lock;
use crate::controllers::collection_query::{self as cq, PageRequest};
use crate::controllers::grid_bridge as gb;
use crate::msg::msg;
use crate::{AppWindow, CollUi};
use lumio_core::Sink;

use super::*;

/// What a load of `t` fetches: its current page, or every match once "Show all" is on.
fn page_request(t: &CollView, timeout_ms: u64) -> PageRequest {
    PageRequest {
        session: t.session.clone(),
        db: t.db.clone(),
        coll: t.coll.clone(),
        filter: t.filter.clone(),
        sort: t.sort.clone(),
        hidden: t.saved.hidden.clone(),
        page: t.page,
        page_size: t.page_size,
        all: t.all_shown || t.all_pending,
        total: t.total,
        loaded: t.loaded.clone(),
        timeout_ms,
    }
}

impl CollectionTabs {
    /// The request and generation of the latest load of `id` (tests drive `apply` with them).
    #[cfg(test)]
    pub(crate) fn last_load(&self, id: u64) -> Option<(PageRequest, u64)> {
        let timeout = self.query_timeout_ms();
        lock(&self.st).tab(id).map(|t| (page_request(t, timeout), t.generation))
    }

    fn query_timeout_ms(&self) -> u64 {
        cq::query_timeout_ms(self.prefs.get(cq::QUERY_TIMEOUT_KEY).as_deref())
    }

    /// Loads the tab's current page; `with_count` also recounts (first page, new filter / sort).
    pub(super) fn load(self: &Arc<Self>, id: u64, with_count: bool) {
        self.start_load(id, with_count, false);
    }

    /// Starts a load; `show_all` fetches every match while the pager stays paged until it arrives
    /// (any other load drops a pending Show all).
    fn start_load(self: &Arc<Self>, id: u64, with_count: bool, show_all: bool) {
        let timeout = self.query_timeout_ms();
        let job = {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id) else { return };
            t.generation += 1;
            t.loading = true;
            t.load_started = Some(std::time::Instant::now());
            t.all_pending = show_all;
            t.progress = 0;
            t.load_error = None;
            t.load_projected = !t.saved.hidden.is_empty();
            if with_count {
                t.count_generation += 1;
            }
            (page_request(t, timeout), t.generation, t.count_generation)
        };
        let (req, generation, count_generation) = job;
        self.b.with_ui(|ui| self.push(ui));
        let core = self.b.core.clone();
        let me = self.clone();
        let progress = {
            let (me, ui) = (self.clone(), self.b.ui.clone());
            Sink::new(move |n: u64| {
                let me = me.clone();
                let _ = ui.upgrade_in_event_loop(move |ui| me.load_progress(&ui, id, generation, n));
            })
        };
        if with_count {
            let (core, r, me) = (core.clone(), req.clone(), self.clone());
            let task = self.b.run_abortable(cq::count(core, r.session, r.db, r.coll, r.filter, r.timeout_ms), move |ui, n| me.apply_count(ui, id, count_generation, n));
            if let Some(old) = lock(&self.st).tab(id).and_then(|t| t.count_task.replace(task)) {
                old.abort();
            }
        }
        let task = self.b.run_abortable(
            async move {
                let started = std::time::Instant::now();
                let page = cq::fetch_page(core, req, progress).await;
                (page, started.elapsed().as_millis() as u64)
            },
            move |ui, (page, ms)| me.apply(ui, id, generation, page, ms),
        );
        // A superseded load's result would be dropped by the generation guard: stop it now.
        let mut st = lock(&self.st);
        match st.tab(id) {
            Some(t) if t.generation == generation => {
                if let Some(old) = t.load_task.replace(task) {
                    old.abort();
                }
            }
            _ => task.abort(),
        }
    }

    /// Show all progress of load `generation` (throttled by the core): documents read so far.
    pub(crate) fn load_progress(&self, ui: &AppWindow, id: u64, generation: u64, read: u64) {
        let shown = {
            let mut st = lock(&self.st);
            let shown = st.shown == Some(id);
            let Some(t) = st.tab(id).filter(|t| t.generation == generation && t.loading) else { return };
            t.progress = read;
            shown
        };
        if shown {
            ui.global::<CollUi>().set_load_done(read.min(i32::MAX as u64) as i32);
        }
    }

    /// Cancel of a running Show all: the load stops and the page on screen stays.
    pub(super) fn cancel_load(self: &Arc<Self>, id: u64) {
        {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id).filter(|t| t.loading) else { return };
            t.generation += 1; // a result already on its way is dropped
            t.loading = false;
            t.load_started = None;
            t.all_pending = false;
            t.progress = 0;
            if let Some(task) = t.load_task.take() {
                task.abort();
            }
        }
        self.b.with_ui(|ui| self.push(ui));
    }

    /// The count of the applied filter arrived. A page past its end moves back to the last one.
    pub(crate) fn apply_count(self: &Arc<Self>, ui: &AppWindow, id: u64, generation: u64, count: Result<usize, String>) {
        let (moved, error) = {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id).filter(|t| t.count_generation == generation) else { return };
            t.count_task = None;
            match count {
                Ok(n) => {
                    // With every match on screen the rows themselves are the count.
                    if !t.all_shown || t.loading {
                        t.total = n;
                    }
                    let page = clamp_page(t.page as f64, t.page_count());
                    (!t.all_shown && !t.all_pending && std::mem::replace(&mut t.page, page) != page, None)
                }
                Err(e) => {
                    t.load_error = Some(e.clone());
                    (false, Some(e))
                }
            }
        };
        if moved {
            return self.load(id, false);
        }
        self.push(ui);
        if let Some(e) = error {
            ui.set_status(msg("app_query_failed", &[&e]));
        }
    }

    /// Count, then page, of the latest load.
    #[cfg(test)]
    pub(crate) fn apply_both(self: &Arc<Self>, ui: &AppWindow, id: u64, generation: u64, count: Option<Result<usize, String>>, page: Result<cq::PageResult, String>, ms: u64) {
        if let Some(n) = count {
            let count_generation = lock(&self.st).tab(id).map_or(0, |t| t.count_generation);
            self.apply_count(ui, id, count_generation, n);
        }
        self.apply(ui, id, generation, page, ms);
    }

    pub(crate) fn apply(self: &Arc<Self>, ui: &AppWindow, id: u64, generation: u64, page: Result<cq::PageResult, String>, ms: u64) {
        let (error, docs, depth, offset) = {
            let mut st = lock(&self.st);
            let depth = st.depth;
            let Some(t) = st.tab(id) else { return }; // closed meanwhile
            if t.generation != generation {
                return; // a newer load owns the tab
            }
            t.loading = false;
            t.load_started = None;
            let show_all = std::mem::take(&mut t.all_pending);
            t.progress = 0;
            let offset = if t.all_shown || show_all { 0 } else { skip_for(t.page, t.page_size) };
            match page {
                Ok(p) => {
                    t.last_ms = Some(ms);
                    t.last_skip = p.used_skip;
                    t.loaded = p.loaded;
                    t.all_shown |= show_all;
                    t.total = if t.all_shown {
                        p.docs.len()
                    } else if p.docs.is_empty() {
                        t.total
                    } else {
                        t.total.max(offset + p.docs.len()) // the count may still be running
                    };
                    t.loaded_once = true;
                    t.rows_projected = t.load_projected;
                    (None, Some(p.docs), depth, offset)
                }
                Err(e) => {
                    t.load_error = Some(e.clone());
                    (Some(e), None, depth, offset)
                }
            }
        };
        let arrived = docs.is_some();
        if let Some(docs) = docs {
            gb::set_page(id, &docs, depth, offset);
        }
        if arrived {
            self.peek_sync(id);
        }
        self.push(ui);
        // The error stays above the grid until the next load (0.6.0 ResultTable `.error`).
        if let Some(e) = error {
            ui.set_status(msg("app_query_failed", &[&e]));
        }
    }

    pub(super) fn go_to_page(self: &Arc<Self>, id: u64, n: f64) {
        {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id) else { return };
            let target = clamp_page(n, t.page_count());
            if t.all_shown || (target == t.page && t.loaded.is_some()) {
                return;
            }
            t.page = target;
        }
        self.load(id, false);
    }

    pub(super) fn set_page_size(self: &Arc<Self>, id: u64, n: i32) {
        {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id) else { return };
            let size = if n >= 1 { n as usize } else { DEFAULT_PAGE_SIZE };
            if size == t.page_size {
                return;
            }
            t.page_size = size;
            t.page = 1;
        }
        self.load(id, false);
    }

    pub(super) fn show_all(self: &Arc<Self>, id: u64, confirmed: bool) {
        {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id) else { return };
            if !confirmed && t.total > SHOW_ALL_WARN_THRESHOLD {
                let total = t.total;
                self.b.with_ui(|ui| {
                    let g = ui.global::<CollUi>();
                    g.set_confirm_show_all_count(total.min(i32::MAX as usize) as i32);
                    g.set_confirm_show_all_open(true);
                });
                return;
            }
        }
        self.start_load(id, false, true);
    }

    pub(super) fn back_to_paged(self: &Arc<Self>, id: u64) {
        {
            let mut st = lock(&self.st);
            let Some(t) = st.tab(id) else { return };
            t.all_shown = false;
            t.page = 1;
            t.loaded = None;
        }
        self.load(id, false);
    }
}
