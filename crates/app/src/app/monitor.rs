use super::*;
use crate::jobs::Job;
use neolog_core::LogDoc;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Monitor {
    pub open: bool,
    pub ignored: HashSet<DocId>,
    since: Option<Instant>,
    seen: HashMap<DocId, Instant>,
    recent: VecDeque<(Instant, usize)>,
    alerts: [Vec<LineRef>; 2],
    rule: String,
    matcher: Option<SearchMatcher>,
    error: Option<String>,
    silence: u32,
    pub stopped: Option<LineRef>,
    snapshot: Option<Job<Result<LogDoc, String>>>,
}

impl Monitor {
    pub fn forget(&mut self, id: DocId) {
        self.seen.remove(&id);
        self.stopped = self.stopped.filter(|l| l.doc != id);
        for alerts in &mut self.alerts {
            alerts.retain(|l| l.doc != id)
        }
    }
    pub fn begin(&mut self) {
        self.since = Some(Instant::now());
        self.seen.clear();
        self.recent.clear();
        self.alerts = Default::default();
        self.stopped = None;
    }
    fn rate(&mut self, now: Instant) -> f64 {
        while self
            .recent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(5))
        {
            self.recent.pop_front();
        }
        let elapsed = self
            .since
            .map_or(5., |t| now.duration_since(t).as_secs_f64())
            .clamp(1., 5.);
        self.recent.iter().map(|(_, n)| n).sum::<usize>() as f64 / elapsed
    }
    fn silent(&self, id: DocId, now: Instant) -> bool {
        self.silence > 0
            && self
                .seen
                .get(&id)
                .copied()
                .or(self.since)
                .is_some_and(|t| now.duration_since(t).as_secs() >= self.silence as u64)
    }
    pub fn record(&mut self, s: &Session, starts: &HashMap<DocId, usize>, paused: &mut bool) {
        let now = Instant::now();
        let mut count = 0;
        for (&id, &start) in starts {
            if self.ignored.contains(&id) {
                continue;
            }
            let Some(d) = s.doc(id) else { continue };
            if start == 0 {
                self.forget(id)
            }
            self.seen.insert(id, now);
            let p = s.plugin_for(id);
            for i in start..d.len() {
                let lr = LineRef::new(id, i);
                if d.event_bounds(i).0 == i {
                    count += 1;
                    let level = d.indexed_fields(i).map(|f| f.0).unwrap_or_else(|| {
                        d.bag()
                            .map(|b| b.severity(i))
                            .or_else(|| p.severity(&d.line_text(i)))
                    });
                    match level {
                        Some(Severity::Error | Severity::Fatal) => self.alerts[0].push(lr),
                        Some(Severity::Warn) => self.alerts[1].push(lr),
                        _ => {}
                    }
                }
                if !*paused
                    && self
                        .matcher
                        .as_ref()
                        .is_some_and(|m| m.is_match(&d.line_text(i)))
                {
                    self.stopped = Some(lr);
                    *paused = true;
                }
            }
        }
        if count > 0 {
            self.recent.push_back((now, count))
        }
    }
}

fn freeze(
    s: &Session,
    view: ViewId,
    alerts: Option<Vec<LineRef>>,
    name: &str,
    c: &neolog_core::session::ScanControl,
) -> Result<LogDoc, String> {
    let mut text = String::new();
    let mut stamps = vec![];
    let mut heads = vec![];
    let mut last = None;
    let mut append = |lr: LineRef| {
        let head = s.event_head(lr);
        heads.push(Some(head) != last);
        last = Some(head);
        stamps.push(s.line_time(lr).unwrap_or(neolog_core::time::UNKNOWN));
        text.push_str(&s.line_text(lr));
        text.push('\n');
    };
    if let Some(list) = alerts {
        for lr in list {
            if c.cancelled() {
                return Err("已取消".into());
            }
            if let Some(d) = s.doc(lr.doc) {
                let (a, b) = d.event_bounds(lr.line as usize);
                for i in a..b {
                    append(LineRef::new(lr.doc, i))
                }
            }
        }
    } else {
        let n = s.visible_len(view);
        for i in 0..n {
            if i % 1024 == 0 {
                c.report(i, n);
                if c.cancelled() {
                    return Err("已取消".into());
                }
            }
            if let Some(lr) = s.line_ref(view, i) {
                append(lr)
            }
        }
    }
    if stamps.is_empty() {
        return Err("没有可冻结的日志".into());
    }
    let mut d = LogDoc::from_string(0, name, text);
    Session::prepare_document(&mut d, s.plugins(), |_, _| !c.cancelled());
    d.set_times(stamps);
    d.set_owned(heads);
    d.ephemeral = true;
    Ok(d)
}

impl NeoLogApp {
    fn freeze_view(&mut self, alert: Option<usize>) {
        let Some(&v) = self.active.last() else { return };
        let s = self.session.clone();
        let name = format!(
            "{} · {}",
            alert.map_or("快照", |i| ["新增 ERROR", "新增 WARN"][i]),
            chrono::Local::now().format("%H%M%S")
        );
        let hits = alert.map(|i| self.monitor.alerts[i].clone());
        self.monitor.snapshot = Some(Job::start(move |c| freeze(&s, v, hits, &name, &c)));
    }
    pub(super) fn poll_freeze(&mut self, ctx: &egui::Context) {
        let Some(result) = self.monitor.snapshot.as_ref().and_then(|j| j.poll(ctx)) else {
            return;
        };
        self.monitor.snapshot = None;
        match result.and_then(|r| r) {
            Ok(d) => {
                let id = self.session.attach_prepared(d);
                if self.watch.len() == id as usize {
                    self.watch.push(WatchFile {
                        stamp: None,
                        missing: false,
                    });
                }
                if let Some(v) = self.session.create_doc_view(id) {
                    self.activate_root(v);
                    self.status = "已冻结当前结果 · 临时标签，可导出保存".into();
                }
            }
            Err(e) => self.status = e,
        }
    }
    pub(super) fn monitor_status(&mut self, ui: &mut Ui) {
        if !self.follow {
            return;
        }
        let now = Instant::now();
        let silent = self
            .session
            .docs()
            .iter()
            .filter(|d| {
                !d.ephemeral
                    && !self.monitor.ignored.contains(&d.id)
                    && self.monitor.silent(d.id, now)
            })
            .count();
        let mut label = format!("{:.1} 事件/s", self.monitor.rate(now));
        if silent > 0 {
            label.push_str(&format!(" · {silent} 静默"))
        }
        if ui
            .small_button(label)
            .on_hover_text("所有跟随文件 · 最近 5 秒 · 点击设置")
            .clicked()
        {
            self.monitor.open = true
        }
        for (i, label, level) in [(0, "E", Severity::Error), (1, "W", Severity::Warn)] {
            let n = self.monitor.alerts[i].len();
            if ui
                .small_button(
                    RichText::new(format!("{label}+{n}")).color(theme::ink(level.color())),
                )
                .on_hover_text("打开所有跟随文件的新增事件快照，E 含 FATAL")
                .clicked()
                && n > 0
            {
                self.freeze_view(Some(i))
            }
        }
        if let Some(lr) = self.monitor.stopped.filter(|_| self.tail.paused) {
            if ui
                .small_button("规则命中")
                .on_hover_text("定位到命中原文")
                .clicked()
            {
                self.activate_doc_line(lr.doc, lr.line);
                self.tail.paused = true;
            }
        }
        if self.monitor.snapshot.is_some() {
            if ui.small_button("取消快照").clicked() {
                self.monitor.snapshot = None
            }
        } else if ui
            .small_button("冻结")
            .on_hover_text("将当前视图另存为临时标签，原文件继续跟随")
            .clicked()
        {
            self.freeze_view(None)
        }
    }
    pub(super) fn monitor_window(&mut self, ctx: &egui::Context) {
        if !self.monitor.open {
            return;
        }
        let mut open = true;
        egui::Window::new("跟随监控")
            .open(&mut open)
            .show(ctx, |ui| {
                let mut on = self.follow;
                if ui
                    .checkbox(&mut on, "开启跟随 · 过滤视图同步更新")
                    .changed()
                {
                    self.set_follow(on)
                }
                let m = &mut self.monitor;
                ui.horizontal(|ui| {
                    ui.label("自动暂停滚动");
                    if ui
                        .add(TextEdit::singleline(&mut m.rule).hint_text("正则，例如 timeout|离线"))
                        .changed()
                    {
                        match SearchMatcher::build(
                            &m.rule,
                            SearchOptions {
                                regex: true,
                                ..Default::default()
                            },
                        ) {
                            Ok(rule) => {
                                m.matcher = rule;
                                m.error = None
                            }
                            Err(e) => {
                                m.matcher = None;
                                m.error = Some(e)
                            }
                        }
                    }
                });
                if let Some(e) = &m.error {
                    ui.colored_label(egui::Color32::LIGHT_RED, e);
                }
                ui.horizontal(|ui| {
                    ui.label("静默提醒（秒，0 关闭）");
                    ui.add(egui::DragValue::new(&mut m.silence).range(0..=86400));
                    if ui.button("清除新增计数").clicked() {
                        m.begin()
                    }
                });
                ui.small("仅勾选的文件参与监控。命中时暂停滚动，按 End 恢复。");
                let now = Instant::now();
                egui::ScrollArea::vertical()
                    .max_height(260.)
                    .show(ui, |ui| {
                        for d in self
                            .session
                            .docs()
                            .iter()
                            .filter(|d| !d.ephemeral && d.archive_member.is_none())
                        {
                            let mut on = !m.ignored.contains(&d.id);
                            let mut text = d.short_name();
                            if on && self.follow && m.silent(d.id, now) {
                                text.push_str(" · 静默")
                            }
                            if ui
                                .checkbox(&mut on, text)
                                .on_hover_text(d.path.display().to_string())
                                .changed()
                            {
                                if on {
                                    m.ignored.remove(&d.id);
                                    m.seen.insert(d.id, now);
                                } else {
                                    m.ignored.insert(d.id);
                                }
                                self.probe = None;
                            }
                        }
                    });
            });
        self.monitor.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frozen_filtered_view_stays_still_while_original_and_search_advance() {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("neolog-test-freeze-{}.log", std::process::id()));
        std::fs::write(
            &path,
            "Dec 31 23:59:59 robot task[34]: ERROR initial\n  stack\n",
        )
        .unwrap();
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let id = s.open_path(&path).unwrap();
        s.calibrate(id, 100_000_000, 480).unwrap();
        let root = s.create_doc_view(id).unwrap();
        let v = s.fork_view(root, "process:task").unwrap();
        let search = s.search_view(&[id], "search", "ERROR order:time").unwrap();
        let mut app =
            NeoLogApp::with_session(s, vec![root, v], Default::default(), Default::default());
        let ctx = egui::Context::default();
        let wait = |app: &mut NeoLogApp| {
            let limit = Instant::now() + Duration::from_secs(10);
            while app.editing() || app.probe.is_some() || app.monitor.snapshot.is_some() {
                assert!(Instant::now() < limit);
                app.poll_tasks(&ctx);
                if app.probe.is_some() {
                    app.check_tail(&ctx)
                }
                app.poll_freeze(&ctx);
                std::thread::yield_now();
            }
        };
        app.set_follow(true);
        wait(&mut app);
        app.freeze_view(None);
        wait(&mut app);
        let frozen = app.active[0];
        assert_ne!(frozen, root);
        app.pending_scroll = None;
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap(),
            "Jan  1 00:00:01 robot task[34]: ERROR new"
        )
        .unwrap();
        let poll = |app: &mut NeoLogApp| {
            app.last_watch = Instant::now() - Duration::from_secs(1);
            app.check_tail(&ctx);
            wait(app);
        };
        app.monitor.ignored.insert(id);
        poll(&mut app);
        assert_eq!(app.session.visible_len(v), 2);
        app.monitor.ignored.clear();
        poll(&mut app);
        assert_eq!(app.session.visible_len(v), 3);
        assert_eq!(app.session.visible_len(search), 3);
        assert_eq!(app.session.visible_len(frozen), 2);
        assert!(app.pending_scroll.is_none());
        assert_eq!(app.monitor.alerts[0].len(), 1);
        let doc = app.session.doc(id).unwrap();
        assert_eq!(
            doc.time_at(2).unwrap() - doc.time_at(0).unwrap(),
            2_000_000_000
        );
        assert_eq!(doc.offset_ns, 100_000_000);
        assert_eq!(app.snapshot().views.len(), 3);
        drop(app);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn monitor_per_file_alerts_pause_freeze_and_silence() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let a = s.open_text(
            "a",
            "10:00:00 INFO boot\n10:00:01 ERROR dropped\n Traceback\n10:00:02 WARN retry\n",
        );
        let b = s.open_text("b", "10:00:00 WARN restart\n");
        let root = s.create_doc_view(a).unwrap();
        let v = s.fork_view(root, "level=error").unwrap();
        let mut m = Monitor::default();
        m.begin();
        m.silence = 10;
        m.ignored.insert(b);
        m.matcher = SearchMatcher::build("Traceback", Default::default()).unwrap();
        let mut paused = false;
        m.record(&s, &HashMap::from([(a, 1), (b, 0)]), &mut paused);
        assert!(paused);
        assert_eq!(m.stopped, Some(LineRef::new(a, 2)));
        assert_eq!(m.alerts[0].len(), 1);
        assert_eq!(m.alerts[1].len(), 1);
        assert_eq!(m.rate(Instant::now()), 2.);
        assert!(m.silent(a, Instant::now() + Duration::from_secs(11)));
        let c = Default::default();
        for rows in [None, Some(m.alerts[0].clone())] {
            let d = freeze(&s, v, rows, "frozen", &c).unwrap();
            assert_eq!(d.len(), 2);
            assert_eq!(d.event_bounds(1), (0, 2));
            let id = s.attach_prepared(d);
            let frozen = s.create_doc_view(id).unwrap();
            s.fork_view(frozen, "dropped").unwrap();
            let snap = s.snapshot();
            assert_eq!(snap.roots, vec![root]);
            assert_eq!(snap.views.len(), 2);
        }
    }
}
