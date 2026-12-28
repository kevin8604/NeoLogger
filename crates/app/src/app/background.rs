use super::*;
use crate::jobs::{Job, LARGE};

#[derive(Clone)]
pub(super) enum Edit {
    Fork(ViewId, String, bool),
    Replace(ViewId, String),
    Range(ViewId, i64, i64),
    Measure(ViewId, [Option<LineRef>; 2]),
    Invert(ViewId, String),
    Named(ViewId, String, String, String, bool),
    Follow,
    History(Box<undo::Change>, bool),
    Relocate(DocId, PathBuf),
    Reopen(
        std::sync::Arc<neolog_core::session::ClosedTab>,
        bool,
        ViewId,
    ),
    Calibrate(DocId, i64, i32),
    Global(Vec<DocId>, String, String),
    Merge(Vec<DocId>),
    Correlate(Vec<DocId>, String, String, String),
    Plugin(DocId, String),
    Encoding(DocId, TextEncoding),
    Refresh(Vec<WatchFile>, Vec<DocId>, String),
    Reload(DocId, ReloadMode, FileStamp),
}
impl Edit {
    fn apply(&mut self, s: &mut Session) -> Result<Option<ViewId>, String> {
        match self {
            Self::History(change, _) => change.apply(s).map(|_| None),
            Self::Relocate(d, p) => s.relocate(*d, p.clone()).map(|_| None),
            Self::Reopen(tab, follow, _) => s.reopen_tab(tab, *follow).map(Some),
            Self::Calibrate(id, offset, zone) => s.calibrate(*id, *offset, *zone).map(|_| None),
            Self::Global(docs, title, q) => s.search_view(docs, &*title, q).map(Some),
            Self::Refresh(w, invalid, msg) => {
                (*invalid, *msg) = NeoLogApp::refresh_files(s, w);
                Ok(None)
            }
            Self::Correlate(docs, title, query, key) => {
                let v = s.create_merged_view(docs, &*title)?;
                s.update_view(v, query)?;
                s.set_view_meta(v, title, &format!("跨 {} 个文件的同一 {key}", docs.len()));
                Ok(Some(v))
            }
            Self::Plugin(doc, plugin) => s
                .set_doc_plugin(*doc, plugin)
                .then_some(None)
                .ok_or_else(|| "插件不可用".into()),
            Self::Encoding(doc, encoding) => s
                .set_doc_encoding(*doc, *encoding)
                .map(|_| None)
                .map_err(|e| e.to_string()),
            Self::Range(v, a, b) => s
                .derive_range(*v, *a, *b, &[], neolog_core::McapClock::LogTime, None)
                .map(Some),
            Self::Measure(v, lines) => crate::annotations::Anchors { lines: *lines }
                .derive(s, *v)
                .map(Some),
            Self::Merge(docs) => s.create_merged_view(docs, "").map(Some),
            Self::Fork(v, q, _) => s.fork_view(*v, q).map(Some),
            Self::Replace(v, q) => s.update_view(*v, q).map(|_| None),
            Self::Invert(v, q) => {
                let child = s.fork_inverted(*v, q)?;
                s.set_view_meta(
                    child,
                    &format!("排除 {}", truncate_chars(q.trim(), 18)),
                    "反过滤",
                );
                Ok(Some(child))
            }
            Self::Named(v, q, title, note, _) => {
                let child = s.fork_view(*v, q)?;
                s.set_view_meta(child, title, note);
                Ok(Some(child))
            }
            Self::Follow => {
                for d in s.doc_ids().collect::<Vec<_>>() {
                    if s.scan_cancelled() {
                        return Err("已取消跟随".into());
                    }
                    if s.doc(d).is_some_and(|d| {
                        !d.missing && !d.ephemeral && !d.unmapped && d.path.is_file()
                    }) {
                        s.unpin_doc(d).map_err(|e| e.to_string())?;
                    }
                }
                Ok(None)
            }
            Self::Reload(d, mode, _) => s
                .reload_doc(*d, *mode)
                .map(|_| None)
                .map_err(|e| e.to_string()),
        }
    }

    fn title(&self) -> &str {
        match self {
            Self::History(..) => "正在恢复操作",
            Self::Relocate(..) => "正在重新定位文件",
            Self::Reopen(..) => "正在恢复标签",
            Self::Follow => "正在开启跟随",
            Self::Calibrate(..) => "正在校准时间",
            Self::Global(..) => "全局搜索",
            Self::Merge(..) | Self::Correlate(..) => "正在合并日志",
            Self::Plugin(..) | Self::Encoding(..) => "正在重建索引",
            Self::Reload(..) | Self::Refresh(..) => "正在更新日志",
            _ => "正在过滤",
        }
    }
}
impl Edit {
    fn current(&self, original: (u64, Option<ViewId>), now: (u64, Option<ViewId>)) -> bool {
        original.0 == now.0
            && (original.1 == now.1
                || matches!(self, Edit::Reload(..) | Edit::Follow | Edit::Refresh(..)))
    }
}
type EditResult = Result<(Session, Option<ViewId>, Edit), String>;
struct Pending {
    op: Edit,
    revision: u64,
    active: Option<ViewId>,
    job: Job<EditResult>,
}
#[derive(Default)]
pub(super) struct Background {
    edit: Option<Pending>,
    export: Option<Job<std::io::Result<export::Staged>>>,
    find: Option<Job<neolog_core::RowSet>>,
    step: Option<bool>,
}

impl NeoLogApp {
    pub(super) fn editing(&self) -> bool {
        self.background.edit.is_some()
    }
    pub(super) fn start_edit(&mut self, mut op: Edit) {
        self.background.edit = None;
        let large = match &op {
            Edit::Range(v, ..) | Edit::Fork(v, ..) | Edit::Named(v, ..) => {
                self.session.visible_len(*v) >= LARGE
            }
            Edit::Replace(v, ..) | Edit::Invert(v, ..) => self
                .session
                .view_docs(*v)
                .iter()
                .any(|&d| self.session.doc(d).is_some_and(|d| d.len() >= LARGE)),
            _ => true,
        };
        if !large {
            let change = undo::History::before_edit(&self.session, &op);
            let result = op.apply(&mut self.session);
            if result.is_ok() {
                if let Some(c) = change {
                    self.history.record(c);
                }
            }
            self.finish_edit(op, result);
            return;
        }
        let mut s = self.session.clone();
        let mut request = op.clone();
        let job = Job::start(move |c| {
            s.set_scan_control(Some(c));
            let child = request.apply(&mut s)?;
            s.set_scan_control(None);
            Ok((s, child, request))
        });
        self.background.edit = Some(Pending {
            op,
            revision: self.session.revision(),
            active: self.active.last().copied(),
            job,
        });
    }

    fn finish_edit(&mut self, op: Edit, result: Result<Option<ViewId>, String>) {
        let child = match result {
            Ok(child) => child,
            Err(e) => {
                if matches!(
                    op,
                    Edit::Replace(..) | Edit::Fork(..) | Edit::Invert(..) | Edit::Named(..)
                ) {
                    self.filter_error = Some(e.clone());
                }
                self.status = format!("{}失败 · {e}", op.title().trim_start_matches("正在"));
                return;
            }
        };
        match &op {
            Edit::History(inverse, redo) => {
                self.finish_history(*inverse.clone(), *redo);
                return;
            }
            Edit::Relocate(..) => {
                self.history = Default::default();
                self.arm_watch();
                self.status = "已重新定位文件".into();
                return;
            }
            Edit::Reopen(tab, _, leaf) => {
                self.history.forget(tab);
                self.history.reset_cache();
                self.tabs
                    .closed
                    .retain(|(t, _)| !std::sync::Arc::ptr_eq(t, tab));
                for d in self.session.docs().iter().filter(|d| !d.retired) {
                    self.closed_paths.remove(&d.path);
                }
                if self.follow {
                    self.arm_watch();
                    self.ensure_watcher();
                }
                self.set_active_path(self.session.view_path(*leaf));
                self.status = "已恢复关闭的标签及其子视图".into();
                return;
            }
            Edit::Refresh(w, invalid, msg) => {
                if !invalid.is_empty() {
                    self.history = Default::default();
                }
                self.watch = w.clone();
                if self.watch.len() != self.session.docs().len() {
                    self.arm_watch();
                }
                self.selection = None;
                for &doc in invalid {
                    self.invalidate_positions(doc);
                    if self.selected.is_some_and(|l| l.doc == doc) {
                        self.selected = None;
                    }
                }
                if self.follow && !self.tail.paused {
                    self.pending_scroll = Some(log_view::Scroll::End);
                }
                self.status = msg.clone();
                return;
            }
            Edit::Calibrate(..) => {
                self.status = "时间已校准 · 原文件未修改".into();
                return;
            }
            Edit::Global(..) => {
                if let Some(v) = child {
                    self.activate_root(v);
                    self.status = format!(
                        "搜索结果 · {} 行 · 双击返回原文",
                        self.session.visible_len(v)
                    );
                }
                return;
            }
            Edit::Plugin(_, plugin) => {
                self.status = format!("已切换插件 {plugin}（时间轴已重建）");
                return;
            }
            Edit::Encoding(doc, encoding) => {
                self.history = Default::default();
                self.invalidate_positions(*doc);
                self.status = format!("已按 {} 重新读取", encoding.label());
                return;
            }
            Edit::Correlate(_, _, _, key) => {
                if let Some(id) = child {
                    self.activate_root(id);
                    self.status = format!("已按 {key} 串起 {} 行", self.session.visible_len(id));
                }
                return;
            }
            Edit::Merge(docs) => {
                if let Some(id) = child {
                    self.activate_root(id);
                }
                self.status = format!("已按时间合并 {} 个文件", docs.len());
                return;
            }
            Edit::Follow => {
                self.follow = true;
                self.monitor.begin();
                self.tail = Default::default();
                self.arm_watch();
                self.ensure_watcher();
                self.pending_scroll = Some(log_view::Scroll::End);
                self.status = "已开启跟随".into();
                return;
            }
            Edit::Reload(d, mode, stamp) => {
                if let Some(w) = self.watch.get_mut(*d as usize) {
                    w.stamp = Some(*stamp);
                    w.missing = false;
                }
                if *mode == ReloadMode::Rewrite {
                    self.history = Default::default();
                    self.invalidate_positions(*d);
                    if self.selected.is_some_and(|l| l.doc == *d) {
                        self.selected = None;
                    }
                    self.tail.rotated = self.tail.paused;
                }
                if !self.tail.paused
                    && self
                        .active
                        .last()
                        .is_some_and(|&v| self.session.view_docs(v).contains(d))
                {
                    self.pending_scroll = Some(log_view::Scroll::End);
                }
                self.status = "日志已更新".into();
                return;
            }
            Edit::Range(..) | Edit::Measure(..) => {}
            Edit::Named(_, _, _, _, results) => {
                if *results {
                    self.workbench.open = false;
                    self.find_open = false;
                }
            }
            Edit::Fork(_, q, _) | Edit::Replace(_, q) | Edit::Invert(_, q) => {
                self.query_bar.remember(q);
                self.save_user_state();
            }
        }
        self.filter_error = None;
        if let Some(child) = child {
            if matches!(op, Edit::Fork(_, _, true)) {
                self.place_side(child);
            } else {
                self.set_active_path(self.session.view_path(child));
            }
            self.status = format!("已派生视图 · {} 行", self.session.visible_len(child));
        } else {
            self.selection = None;
            self.status = "已替换当前过滤".into();
        }
    }
    pub(super) fn export_history(
        &mut self,
        id: DocId,
        request: crate::mcap_snapshot::HistoryExport,
    ) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("attribute-history.csv")
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };
        let s = self.session.clone();
        self.background.export = Some(Job::start(move |ctl| request.prepare(&s, id, path, &ctl)));
    }
    pub(super) fn export_interval(&mut self, v: ViewId, a: i64, b: i64) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("interval.csv")
            .save_file()
        else {
            return;
        };
        let mut s = self.session.clone();
        self.background.export = Some(Job::start(move |token| {
            s.set_scan_control(Some(token.clone()));
            let child = s
                .derive_range(
                    v,
                    a,
                    b.saturating_add(1),
                    &[],
                    neolog_core::McapClock::LogTime,
                    None,
                )
                .map_err(std::io::Error::other)?;
            export::Staged::prepare(&s, child, export::ExportFormat::Csv, path, |i, n| {
                token.report(i, n);
                !token.cancelled()
            })
        }));
    }
    pub(super) fn queue_export(&mut self, v: ViewId, format: export::ExportFormat, path: PathBuf) {
        let s = self.session.clone();
        self.background.export = Some(Job::start(move |token| {
            export::Staged::prepare(&s, v, format, path, |i, n| {
                token.report(i, n);
                !token.cancelled()
            })
        }));
    }
    pub(super) fn pending_tasks(&self) -> Vec<String> {
        let mut tasks = vec![];
        if let Some(t) = &self.background.edit {
            tasks.push(t.job.label(t.op.title()));
        }
        if let Some(t) = &self.background.find {
            tasks.push(t.label("查找"));
        }
        if let Some(t) = &self.background.export {
            tasks.push(t.label("导出"));
        }
        if let Some(t) = &self.report {
            tasks.push(t.label("生成报告"));
        }
        if let Some(t) = self.loader.status() {
            tasks.push(t);
        }
        tasks
    }
    pub(super) fn task_status(&self) -> Option<String> {
        let bg = &self.background;
        bg.export
            .as_ref()
            .map(|j| j.label("正在导出"))
            .or_else(|| bg.edit.as_ref().map(|e| e.job.label(e.op.title())))
            .or_else(|| bg.find.as_ref().map(|j| j.label("正在查找")))
    }
    pub(super) fn cancel_task(&mut self) {
        if self.background.export.take().is_none()
            && self.background.edit.take().is_none()
            && self.background.find.take().is_some()
        {
            self.background.step = None;
            self.find_cache.error = Some("已取消，修改条件后重试".into());
        }
        self.status = "任务已取消".into();
    }
    pub(super) fn poll_tasks(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.background.export.as_ref().and_then(|j| j.poll(ctx)) {
            self.background.export = None;
            self.status = result
                .and_then(|r| {
                    r.and_then(export::Staged::publish)
                        .map_err(|e| e.to_string())
                })
                .unwrap_or_else(|e| format!("导出失败 · {e}"));
        }
        if let Some(p) = &self.background.edit {
            if !p.op.current(
                (p.revision, p.active),
                (self.session.revision(), self.active.last().copied()),
            ) {
                self.background.edit = None;
                self.status = "视图或数据已变更，已取消旧任务".into();
            } else if let Some(result) = p.job.poll(ctx) {
                let p = self.background.edit.take().unwrap();
                match result.and_then(|r| r) {
                    Ok((s, child, op)) => {
                        if let Edit::Reload(d, mode, _) = &op {
                            let start = if *mode == ReloadMode::Rewrite {
                                0
                            } else {
                                self.session.doc(*d).map_or(0, |d| d.len())
                            };
                            self.monitor.record(
                                &s,
                                &HashMap::from([(*d, start)]),
                                &mut self.tail.paused,
                            );
                        }
                        if let (true, Some(&v), Edit::Reload(d, mode, _)) =
                            (self.tail.paused, self.active.last(), &op)
                        {
                            let rewrite = *mode == ReloadMode::Rewrite;
                            let old = if rewrite {
                                0
                            } else {
                                self.session.doc(*d).map_or(0, |d| d.len())
                            };
                            self.tail.update(
                                &s,
                                v,
                                self.session.visible_len(v),
                                rewrite,
                                &HashMap::from([(*d, old)]),
                            );
                        }
                        if let Some(c) = undo::History::before_edit(&self.session, &op) {
                            self.history.record(c);
                        }
                        self.session = s;
                        self.finish_edit(op, Ok(child));
                    }
                    Err(e) => self.finish_edit(p.op, Err(e)),
                }
            }
        }
        if let Some(job) = &self.background.find {
            if self
                .find_cache
                .key
                .as_ref()
                .is_none_or(|(v, rev, text, opts)| {
                    self.active.last() != Some(v)
                        || *rev != self.session.rows_rev(*v)
                        || text != &self.find_input
                        || *opts != self.find_options
                })
            {
                self.background.find = None;
                self.background.step = None;
                self.find_cache = Default::default();
            } else if let Some(result) = job.poll(ctx) {
                self.background.find = None;
                match result {
                    Ok(rows) => self.find_cache.matches = rows,
                    Err(e) => self.find_cache.error = Some(e),
                }
                if let Some(f) = self.background.step.take() {
                    self.find_step(f);
                }
            }
        }
    }
    pub(super) fn search_pending(&mut self, step: Option<bool>) -> bool {
        if self.background.find.is_none() {
            return false;
        }
        if let Some(f) = step {
            self.background.step = Some(f);
        }
        true
    }
    pub(super) fn queue_find(&mut self, v: ViewId, matcher: SearchMatcher) {
        self.background.step = None;
        let s = self.session.clone();
        self.background.find = Some(Job::start(move |token| {
            // Coalesce typing bursts without holding a worker for a long debounce.
            for _ in 0..6 {
                if token.cancelled() {
                    return Default::default();
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            s.find_rows(
                v,
                |line| matcher.is_match(line),
                |row, total| {
                    token.report(row, total);
                    !token.cancelled()
                },
            )
        }));
    }
    pub(super) fn clear_find_job(&mut self) {
        self.background.find = None;
        self.background.step = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_filter_results_do_not_replace_a_newer_session_or_another_view() {
        let op = Edit::Fork(1, "error".into(), false);
        let original = (4, Some(1));
        assert!(op.current(original, original));
        assert!(!op.current(original, (5, Some(1))));
        assert!(!op.current(original, (4, Some(2))));
        assert!(Edit::Follow.current(original, (4, None)));
        assert!(!Edit::Follow.current(original, (5, None)));
    }
}
