use super::*;
use crate::jobs::Job;
use neolog_core::{
    filter::{exact_term, log_template},
    session::ScanControl,
};

#[derive(Default)]
struct Pattern {
    text: String,
    total: usize,
    first: Option<i64>,
    last: Option<i64>,
    current: usize,
    previous: usize,
}
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Order {
    #[default]
    Frequent,
    Rare,
    Single,
    New,
    Burst,
}
type Key = (ViewId, u64, i64, Option<(i64, i64)>);
#[derive(Default)]
pub(super) struct Patterns {
    loaded: Option<Key>,
    job: Option<(Key, Job<Vec<Pattern>>)>,
    list: Vec<Pattern>,
    order: Order,
    seconds: u32,
    anchors: bool,
    filter: String,
    indices: Vec<usize>,
    cancelled: Option<Key>,
}
fn analyze(s: &Session, key: Key, token: &ScanControl) -> Vec<Pattern> {
    let (v, _, duration, range) = key;
    let len = s.visible_len(v);
    let (start, end) = match range {
        Some((a, b)) => (a.min(b), a.max(b)),
        None => {
            let mut end = i64::MIN;
            for i in 0..len {
                if i % 2048 == 0 && token.cancelled() {
                    return vec![];
                }
                if let Some(t) = s.line_ref(v, i).and_then(|l| s.line_time(l)) {
                    end = end.max(t)
                }
            }
            (end.saturating_sub(duration - 1), end)
        }
    };
    let prior = start.saturating_sub(end.saturating_sub(start).saturating_add(1));
    let mut groups: HashMap<String, Pattern> = HashMap::new();
    for i in 0..len {
        if i % 1024 == 0 {
            token.report(i, len);
            if token.cancelled() {
                return vec![];
            }
        }
        let Some(lr) = s.line_ref(v, i) else { continue };
        if s.event_head(lr) != lr {
            continue;
        }
        let key = log_template(s.plugin_for(lr.doc), &s.line_text(lr));
        let p = groups.entry(key).or_default();
        p.total += 1;
        if let Some(t) = s.line_time(lr) {
            p.first = Some(t.min(p.first.unwrap_or(t)));
            p.last = Some(t.max(p.last.unwrap_or(t)));
            p.current += usize::from((start..=end).contains(&t));
            p.previous += usize::from((prior..start).contains(&t));
        }
    }
    groups
        .into_iter()
        .map(|(text, p)| Pattern { text, ..p })
        .collect()
}
impl Patterns {
    fn sort(&mut self) {
        use Order::*;
        let filter = self.filter.to_lowercase();
        let list = &self.list;
        self.indices = (0..list.len())
            .filter(|&i| {
                let p = &list[i];
                (match self.order {
                    Single => p.total == 1,
                    New => p.current > 0 && p.current == p.total,
                    Burst => p.current >= 3 && p.current >= p.previous.saturating_mul(2),
                    _ => true,
                }) && (filter.is_empty() || p.text.to_lowercase().contains(&filter))
            })
            .collect();
        self.indices.sort_unstable_by(|&a, &b| {
            let (a, b) = (&list[a], &list[b]);
            match self.order {
                Rare => a.total.cmp(&b.total),
                Burst | New => b.current.cmp(&a.current),
                _ => b.total.cmp(&a.total),
            }
            .then_with(|| a.text.cmp(&b.text))
        });
    }
}
fn date(t: Option<i64>) -> String {
    t.map_or_else(|| "—".into(), |t| format_ts(t)[5..].to_string())
}

impl NeoLogApp {
    pub(super) fn open_patterns(&mut self) {
        let Some(&v) = self.active.last() else { return };
        let Some(node) = self.session.view(v) else {
            return;
        };
        if node.query == "templates:" {
            return;
        }
        if self
            .session
            .view_docs(v)
            .iter()
            .any(|&id| self.session.doc(id).is_some_and(|d| d.bag().is_some()))
        {
            self.status = "请在普通日志视图中分析模板".into();
            return;
        }
        let existing = node.children.iter().copied().find(|&id| {
            self.session
                .view(id)
                .is_some_and(|n| n.query == "templates:")
        });
        if let Some(id) = existing.or_else(|| self.session.fork_view(v, "templates:").ok()) {
            if existing.is_none() {
                self.session.set_view_meta(id, "模板分析", "按事件聚类");
            }
            self.set_active_path(self.session.view_path(id));
        }
    }
    pub(super) fn pattern_table(&mut self, ui: &mut Ui, v: ViewId) {
        use Order::*;
        let p = &mut self.patterns;
        let anchors = self.anchors.times(&self.session);
        let mut dirty = false;
        if p.seconds == 0 {
            p.seconds = 60
        }
        if anchors.is_none() {
            p.anchors = false
        }
        ui.horizontal_wrapped(|ui| {
            for (name, mode) in [
                ("高频", Frequent),
                ("低频", Rare),
                ("仅一次", Single),
                ("新出现", New),
                ("突增", Burst),
            ] {
                dirty |= ui.selectable_value(&mut p.order, mode, name).changed();
            }
            ui.separator();
            if anchors.is_some() {
                ui.checkbox(&mut p.anchors, "A–B");
            }
            if !p.anchors {
                ui.label("末尾");
                ui.add(
                    egui::DragValue::new(&mut p.seconds)
                        .range(1..=604800)
                        .suffix(" 秒"),
                );
            }
            dirty |= ui
                .add(
                    TextEdit::singleline(&mut p.filter)
                        .desired_width(140.)
                        .hint_text("筛选模板"),
                )
                .changed();
            ui.small(format!("{} / {} 组", p.indices.len(), p.list.len()));
        });
        let key = (
            v,
            self.session.rows_rev(v),
            p.seconds as i64 * 1_000_000_000,
            anchors.filter(|_| p.anchors),
        );
        if p.loaded != Some(key)
            && p.cancelled != Some(key)
            && p.job.as_ref().is_none_or(|(k, _)| k != &key)
        {
            let s = self.session.clone();
            p.job = Some((key, Job::start(move |token| analyze(&s, key, &token))));
        }
        if let Some((_, job)) = &p.job {
            if let Some(result) = job.poll(ui.ctx()) {
                let (k, _) = p.job.take().unwrap();
                if let Ok(list) = result {
                    p.list = list;
                    p.loaded = Some(k);
                    dirty = true;
                } else {
                    p.cancelled = Some(k);
                }
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(job.label("正在聚类"));
                    if ui.button("取消").clicked() {
                        p.cancelled = Some(key);
                    }
                });
                if p.cancelled == Some(key) {
                    p.job = None
                }
            }
        }
        if p.cancelled == Some(key) && ui.button("重新分析").clicked() {
            p.cancelled = None
        }
        if p.loaded.is_none_or(|old| old.0 != v) {
            return;
        }
        if dirty {
            p.sort()
        }
        ui.small("双击模板查看事件 · 新出现指首次落入窗口 · 突增指窗口内至少 3 次且达到前一等长窗口的 2 倍");
        let mut action = None;
        egui::ScrollArea::both()
            .id_salt(("patterns", v))
            .auto_shrink([false, false])
            .show_rows(ui, 23., p.indices.len() + 1, |ui, range| {
                for idx in range {
                    ui.horizontal(|ui| {
                        let cell = |ui: &mut Ui, text: &str, width: f32| {
                            ui.add_sized(
                                [width, 21.],
                                egui::Label::new(RichText::new(text).monospace()).truncate(),
                            );
                        };
                        if idx == 0 {
                            for (title, w) in [
                                ("总次数", 72.),
                                ("上期 → 本期", 108.),
                                ("首次", 150.),
                                ("末次", 150.),
                                ("操作", 52.),
                                ("模板", 80.),
                            ] {
                                cell(ui, title, w)
                            }
                            return;
                        }
                        let row = &p.list[p.indices[idx - 1]];
                        cell(ui, &row.total.to_string(), 72.);
                        cell(ui, &format!("{} → {}", row.previous, row.current), 108.);
                        cell(ui, &date(row.first), 150.);
                        cell(ui, &date(row.last), 150.);
                        if ui
                            .add_sized([52., 21.], egui::Button::new("排除"))
                            .clicked()
                        {
                            action = Some((row.text.clone(), true))
                        }
                        let label = truncate_chars(&row.text, 200);
                        let resp = ui.selectable_label(false, &label).on_hover_text(&row.text);
                        if resp.double_clicked() {
                            action = Some((row.text.clone(), false))
                        }
                    });
                }
            });
        if let Some((text, exclude)) = action {
            let term = exact_term("log.template", &text);
            let query = if exclude { format!("!({term})") } else { term };
            let title = format!(
                "{} · {}",
                if exclude { "排除" } else { "模板" },
                truncate_chars(&text, 22)
            );
            self.start_edit(Edit::Named(v, query, title, text, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pattern_tab_and_popups_paint_in_a_compact_workspace() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text(
            "system.log",
            "<27>Dec 28 14:32:15 robot motor[2831]: timeout 120ms\n  stack\n",
        );
        let root = s.create_doc_view(d).unwrap();
        let mut app =
            NeoLogApp::with_session(s, vec![root], Default::default(), Default::default());
        let ctx = egui::Context::default();
        app.open_patterns();
        let child = app.active[1];
        assert_eq!(app.session.view(child).unwrap().parent, Some(root));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut rendered = false;
        while !rendered {
            assert!(Instant::now() < deadline);
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(850., 300.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.main_view(ui));
                },
            );
            rendered=out.shapes.iter().any(|s|matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("timeout <*>ms")));
            std::thread::yield_now();
        }
        app.set_active_path(vec![root]);
        app.open_clock(Some(d));
        app.open_goto();
        app.open_global_search();
        app.monitor.open = true;
        let _ = ctx.run(Default::default(), |ctx| {
            app.clock_window(ctx);
            app.goto_window(ctx);
            app.global_window(ctx);
            app.monitor_window(ctx);
        });
        assert!(app.session.view(child).is_some());
    }
    #[test]
    fn event_templates_window_and_complement() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d=s.open_text("patterns","10:00:02 boot\n10:00:03 motor 1 timeout after 100ms\n   retry\n10:00:11 motor 3 timeout after 5ms\n10:00:12 motor 20 timeout after 9ms\n10:00:13 motor 2 timeout after 300ms\n10:00:14 recovered\n");
        let v = s.create_doc_view(d).unwrap();
        let list = analyze(&s, (v, 0, 6_000_000_000, None), &Default::default());
        assert_eq!(list.len(), 3);
        // Last six seconds end at :14. The preceding window is (:02, :08].
        assert_eq!(list.iter().find(|p| p.text == "boot").unwrap().previous, 0);
        let mut p = Patterns {
            list,
            ..Default::default()
        };
        p.order = Order::Burst;
        p.sort();
        assert_eq!(p.indices.len(), 1);
        let burst = &p.list[p.indices[0]];
        assert_eq!(burst.text, "motor <*> timeout after <*>ms");
        assert_eq!((burst.total, burst.current, burst.previous), (4, 3, 1));
        let q = exact_term("log.template", &burst.text);
        let only = s.fork_view(v, &q).unwrap();
        let other = s.fork_view(v, &format!("!({q})")).unwrap();
        assert_eq!(s.visible_len(only), 5);
        assert_eq!(s.visible_len(other), 2);
        p.order = Order::New;
        p.sort();
        assert_eq!(p.indices.len(), 1);
        assert_eq!(p.list[p.indices[0]].text, "recovered");
        p.order = Order::Single;
        p.sort();
        assert_eq!(p.indices.len(), 2);
    }
}
