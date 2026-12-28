use super::*;
use neolog_core::session::Marks;
type Tab = std::sync::Arc<neolog_core::session::ClosedTab>;

#[derive(Clone)]
pub(super) enum Change {
    Marks(Marks),
    Rules(Vec<HighlightRule>),
    Query(ViewId, String),
    Clock(DocId, i64, i32),
    Closed(Tab, ViewId, bool),
    Split(Option<ViewId>, bool, f32, workspace_ui::Sync),
    Draft(ViewId, String),
}
impl Change {
    pub(super) fn apply(&mut self, s: &mut Session) -> Result<(), String> {
        match self {
            Self::Marks(m) => {
                let prev = s.capture_marks();
                s.restore_marks(m);
                *m = prev;
            }
            Self::Rules(r) => {
                let prev = s.rules().to_vec();
                s.replace_rules(r.clone());
                *r = prev;
            }
            Self::Query(v, q) => {
                let old = s.view(*v).ok_or("视图已关闭")?.query.clone();
                s.update_view(*v, q)?;
                *q = old;
            }
            Self::Clock(d, offset, zone) => {
                let doc = s.doc(*d).ok_or("文件已关闭")?;
                let prior = (doc.offset_ns, doc.zone_minutes);
                s.calibrate(*d, *offset, *zone)?;
                (*offset, *zone) = prior;
            }
            Self::Closed(tab, _, follow) => {
                s.reopen_tab(tab, *follow)?;
            }
            _ => return Err("界面操作需要在主线程执行".into()),
        }
        Ok(())
    }
}
#[derive(Default)]
pub(super) struct History {
    undo: Vec<Change>,
    redo: Vec<Change>,
    marks: Option<(u64, Marks)>,
    rules: Option<(u64, Vec<HighlightRule>)>,
    split: Option<(Option<ViewId>, bool, f32, workspace_ui::Sync)>,
    skip: bool,
}
impl History {
    pub(super) fn record(&mut self, change: Change) {
        if self.skip {
            return;
        }
        if self.undo.len() >= 32 {
            self.undo.remove(0);
        }
        self.undo.push(change);
        self.redo.clear();
    }
    pub(super) fn forget(&mut self, tab: &Tab) {
        self.undo
            .retain(|c| !matches!(c,Change::Closed(t,..) if std::sync::Arc::ptr_eq(t,tab)));
    }
    pub(super) fn reset_cache(&mut self) {
        self.marks = None;
        self.rules = None;
        self.split = None;
    }
    pub(super) fn before_edit(s: &Session, e: &Edit) -> Option<Change> {
        match e {
            Edit::Calibrate(d, ..) => s
                .doc(*d)
                .map(|doc| Change::Clock(*d, doc.offset_ns, doc.zone_minutes)),
            Edit::Replace(v, _) => s.view(*v).map(|n| Change::Query(*v, n.query.clone())),
            _ => None,
        }
    }
}
impl NeoLogApp {
    pub(super) fn observe_history(&mut self, ctx: &egui::Context) {
        let h = &mut self.history;
        let s = &self.session;
        if h.marks.as_ref().is_none_or(|(r, _)| *r != s.bookmark_rev()) {
            if let Some((_, old)) = h.marks.replace((s.bookmark_rev(), s.capture_marks())) {
                h.record(Change::Marks(old));
            }
        }
        if h.rules
            .as_ref()
            .is_none_or(|(r, _)| *r != s.highlight_rev())
        {
            if let Some((_, old)) = h.rules.replace((s.highlight_rev(), s.rules().to_vec())) {
                h.record(Change::Rules(old));
            }
        }
        if !ctx.input(|i| i.pointer.primary_down()) {
            let now = (
                self.side_view,
                self.side_sync,
                self.split_ratio,
                self.tools.split.mode,
            );
            if let Some((v, sync, ratio, m)) = h.split.replace(now).filter(|p| *p != now) {
                h.record(Change::Split(v, sync, ratio, m));
            }
        }
    }
    pub(super) fn undo_change(&mut self, redo: bool) {
        if self.editing() {
            self.status = "后台操作完成后可撤销".into();
            return;
        }
        let h = &mut self.history;
        let stack = if redo { &mut h.redo } else { &mut h.undo };
        let Some(change) = stack.last().cloned() else {
            self.status = "没有可恢复的操作".into();
            return;
        };
        let inverse = match change {
            Change::Split(v, sync, ratio, mode) => {
                let old = Change::Split(
                    self.side_view,
                    self.side_sync,
                    self.split_ratio,
                    self.tools.split.mode,
                );
                self.side_view = v.filter(|&v| self.session.view(v).is_some());
                self.side_selected = None;
                self.side_selection = None;
                self.side_sync = sync;
                self.split_ratio = ratio;
                self.tools.split.mode = mode;
                old
            }
            Change::Draft(v, text) => {
                if self.session.view(v).is_none() {
                    stack.pop();
                    return;
                }
                self.set_active_path(self.session.view_path(v));
                let old = std::mem::replace(&mut self.filter_input, text);
                self.query_bar.reset_visual();
                Change::Draft(v, old)
            }
            Change::Closed(tab, _, _) if redo => {
                let id = tab.root_id();
                if !self.tab_guard(id) {
                    return;
                }
                self.history.skip = true;
                if self.session.view(id).is_some_and(|n| n.parent.is_some()) {
                    self.close_child_tab(id);
                } else {
                    self.close_tab(id);
                }
                self.history.skip = false;
                let Some((tab, leaf)) = self.tabs.closed.last() else {
                    return;
                };
                Change::Closed(tab.clone(), *leaf, self.follow)
            }
            mut other => {
                if let Change::Closed(_, _, follow) = &mut other {
                    *follow = self.follow;
                }
                self.start_edit(Edit::History(Box::new(other), redo));
                return;
            }
        };
        self.finish_history(inverse, redo);
    }
    pub(super) fn finish_history(&mut self, inverse: Change, redo: bool) {
        match &inverse {
            Change::Query(v, _) => {
                self.synced_view = None;
                self.set_active_path(self.session.view_path(*v));
                self.sync_filter_input();
            }
            Change::Closed(tab, leaf, _) if !redo => {
                self.tabs
                    .closed
                    .retain(|(t, _)| !std::sync::Arc::ptr_eq(t, tab));
                for d in self.session.docs().iter().filter(|d| !d.retired) {
                    self.closed_paths.remove(&d.path);
                }
                self.set_active_path(self.session.view_path(*leaf));
                if self.follow {
                    self.arm_watch();
                    self.ensure_watcher();
                }
            }
            _ => {}
        }
        let h = &mut self.history;
        if redo {
            h.redo.pop();
            h.undo.push(inverse);
        } else {
            h.undo.pop();
            h.redo.push(inverse);
        }
        h.reset_cache();
        self.status = if redo { "已重做" } else { "已撤销" }.into();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn swapped_actions_refresh_bookmark_and_filter_descendants() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text("a.log", "error\ninfo\nerror\n");
        let root = s.create_doc_view(d).unwrap();
        let v = s.fork_view(root, "error").unwrap();
        let marks = s.fork_view(v, "bm:").unwrap();
        let mut c = Change::Marks(s.capture_marks());
        s.toggle_bookmark(LineRef::new(d, 0));
        assert_eq!(s.visible_len(marks), 1);
        c.apply(&mut s).unwrap();
        assert_eq!(s.visible_len(marks), 0);
        c.apply(&mut s).unwrap();
        assert_eq!(s.visible_len(marks), 1);
        let mut q = Change::Query(v, "info".into());
        q.apply(&mut s).unwrap();
        assert_eq!(s.visible_len(marks), 0);
        q.apply(&mut s).unwrap();
        assert_eq!(s.visible_len(marks), 1);
    }
}
