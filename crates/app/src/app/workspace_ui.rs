use super::*;
use serde::{Deserialize, Serialize};
#[derive(Default)]
pub(super) struct Tools {
    pub peek: Option<LineRef>,
    pub layouts: Vec<(String, Preset)>,
    pub name: String,
    pub split: Split,
    pub span: Option<(i64, i64)>,
}
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub(super) enum Sync {
    #[default]
    Auto,
    Line,
    Time,
    Id,
    Ratio,
}
type CorrelationJob = (ViewId, bool, u64, crate::jobs::Job<Option<usize>>);
#[derive(Default)]
pub(super) struct Split {
    pub mode: Sync,
    pub maximized: Option<bool>,
    pub query: String,
    pub find: String,
    pub matcher: Option<SearchMatcher>,
    pub tools: bool,
    pub search: Option<crate::jobs::Job<Option<usize>>>,
    pub correlation: Option<CorrelationJob>,
    pub pair: Option<(ViewId, ViewId)>,
}
#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub(crate) struct Preset {
    sidebar: bool,
    pinned: bool,
    width: f32,
    filter: bool,
    details: bool,
    workbench: bool,
    timeline: bool,
    split: bool,
    ratio: f32,
    sync: bool,
    mode: Sync,
    read: Reading,
    font: f32,
    preferences: crate::ordinary::Preferences,
    snapshot: crate::mcap_snapshot::Layout,
    analysis: mcap_analysis::PanelLayout,
    chart: bool,
    focus: bool,
}
impl NeoLogApp {
    pub(super) fn density_menu(&mut self, ui: &mut Ui) {
        for (value, label) in [(-1, "紧凑"), (0, "默认"), (1, "舒适")] {
            if ui
                .selectable_value(&mut self.read_prefs.density, value, label)
                .changed()
            {
                self.pending_scroll = Some(log_view::Scroll::Row(self.top_row));
                ui.close_menu();
            }
        }
    }
    fn snapshot_layout(&self) -> Preset {
        Preset {
            sidebar: self.sidebar_open,
            pinned: self.sidebar_pinned,
            width: self.sidebar_width,
            filter: self.filter_bar_open,
            details: self.details.open,
            workbench: self.workbench.open,
            timeline: self.timeline.open,
            split: self.side_view.is_some(),
            ratio: self.split_ratio,
            sync: self.side_sync,
            mode: self.tools.split.mode,
            read: self.reading(),
            font: self.font_size,
            preferences: self.read_prefs.clone(),
            snapshot: self.snapshots.layout,
            analysis: self.mcap_analysis.layout,
            chart: self.mcap_analysis.is_open(),
            focus: self.focus_reading,
        }
    }
    fn restore_layout(&mut self, p: Preset) {
        self.set_reading(p.read);
        self.sidebar_open = p.sidebar;
        self.sidebar_pinned = p.pinned;
        self.sidebar_width = p.width.clamp(220., 800.);
        self.filter_bar_open = p.filter;
        self.details.open = p.details;
        self.workbench.open = p.workbench;
        self.timeline.open = p.timeline;
        self.snapshots.layout = p.snapshot;
        self.mcap_analysis.layout = p.analysis;
        if !p.chart {
            self.mcap_analysis.collapse();
        } else if let Some(d) = self.active_bag() {
            self.mcap_analysis.open_for(d);
        }
        if !p.split {
            self.side_view = None;
        } else if self.side_view.is_none() {
            if let Some(&v) = self.active.last() {
                self.place_side(self.session.view(v).and_then(|n| n.parent).unwrap_or(v));
            }
        }
        self.split_ratio = p.ratio.clamp(0.22, 0.78);
        self.side_sync = p.sync;
        self.tools.split.mode = p.mode;
        self.tools.split.maximized = None;
        self.font_size = p.font.clamp(FONT_MIN, FONT_MAX);
        self.read_prefs = p.preferences;
        if p.focus != self.focus_reading {
            self.toggle_focus_reading();
        }
        self.pending_scroll = Some(log_view::Scroll::Row(self.top_row));
        self.save_ui_prefs();
    }
    pub(super) fn layout_menu(&mut self, ui: &mut Ui) {
        for (i, name) in [
            "默认阅读",
            "专注阅读",
            "日志对照",
            "实时监控",
            "MCAP 分析",
            "故障排查",
        ]
        .iter()
        .enumerate()
        {
            if ui.button(*name).clicked() {
                if i == 4 && self.active_bag().is_none() {
                    self.status = "请先切换到 MCAP 文件".into();
                    ui.close_menu();
                    return;
                }
                let mut p = self.snapshot_layout();
                p.sidebar = false;
                p.details = i == 5;
                p.timeline = matches!(i, 3 | 5);
                p.workbench = false;
                p.chart = false;
                p.filter = true;
                p.split = i == 2;
                p.sync = p.split;
                p.focus = i == 1;
                if i == 4 {
                    if let Some(d) = self.active_bag() {
                        self.snapshots.enable(d, true);
                    }
                    p.snapshot = Default::default();
                }
                if i == 3 && !self.follow {
                    self.set_follow(true);
                }
                self.restore_layout(p);
                ui.close_menu();
            }
        }
        ui.separator();
        let mut drop = None;
        let mut load = None;
        for (i, (name, p)) in self.tools.layouts.iter().enumerate() {
            ui.horizontal(|ui| {
                if ui.button(name).clicked() {
                    load = Some(p.clone());
                    ui.close_menu();
                }
                if ui.small_button("×").on_hover_text("移除此布局").clicked() {
                    drop = Some(i);
                }
            });
        }
        if let Some(p) = load {
            self.restore_layout(p);
        }
        if let Some(i) = drop {
            self.tools.layouts.remove(i);
            self.save_user_state();
        }
        ui.add(
            TextEdit::singleline(&mut self.tools.name)
                .desired_width(145.)
                .hint_text("新布局名称"),
        );
        let name = truncate_chars(self.tools.name.trim(), 32);
        if ui
            .add_enabled(
                !name.is_empty(),
                egui::Button::new("保存当前布局（同名更新）"),
            )
            .clicked()
        {
            self.tools.layouts.retain(|(n, _)| n != &name);
            self.tools.layouts.insert(0, (name, self.snapshot_layout()));
            self.tools.layouts.truncate(24);
            self.save_user_state();
            self.tools.name.clear();
            ui.close_menu();
        }
    }
    pub(super) fn show_peek(&mut self, ctx: &egui::Context) {
        let Some(line) = self.tools.peek else {
            return;
        };
        let Some(doc) = self
            .session
            .doc(line.doc)
            .filter(|d| (line.line as usize) < d.len())
        else {
            self.tools.peek = None;
            return;
        };
        let mut open = true;
        let mut go = false;
        let mut side = false;
        let row = line.line as usize;
        let first = row.saturating_sub(100);
        let end = (row + 101).min(doc.len());
        egui::Window::new(format!("原文预览 · {}:{}", doc.short_name(), row + 1))
            .id(egui::Id::new(("peek", line)))
            .open(&mut open)
            .default_width(760.)
            .default_height(265.)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    go = ui.button("打开原文").clicked();
                    side = ui.button("固定到右侧对照").clicked();
                    ui.weak("前后各 100 行 · Esc 关闭");
                });
                let height = self.font_size + 5.;
                let mut scroll = egui::ScrollArea::both();
                if ui.data_mut(|d| d.get_temp::<LineRef>(egui::Id::new("peek-row"))) != Some(line) {
                    scroll = scroll
                        .vertical_scroll_offset((row - first).saturating_sub(5) as f32 * height);
                    ui.data_mut(|d| d.insert_temp(egui::Id::new("peek-row"), line));
                }
                scroll.show_rows(ui, height, end - first, |ui, range| {
                    for i in range {
                        let n = first + i;
                        let text = doc.line_text(n);
                        let r = ui.selectable_label(
                            n == row,
                            RichText::new(format!(
                                "{:>7}    {}",
                                n + 1,
                                truncate_chars(&text, 4096)
                            ))
                            .monospace(),
                        );
                        if r.double_clicked() {
                            self.tools.peek = Some(LineRef::new(line.doc, n));
                        }
                    }
                });
            });
        if side {
            let root = self
                .session
                .roots()
                .iter()
                .copied()
                .find(|&v| {
                    self.session.view(v).is_some_and(|n| {
                        matches!(n.base,Base::Doc(id) if id==line.doc) && n.filters.is_all()
                    })
                })
                .or_else(|| self.session.create_doc_view(line.doc));
            if let Some(v) = root {
                if self.focus_reading {
                    self.toggle_focus_reading();
                }
                self.place_side(v);
                self.side_selected = Some(line);
                self.side_scroll = self
                    .session
                    .row_index_of(v, line)
                    .map(log_view::Scroll::Row);
            }
        }
        if go {
            self.activate_doc_line(line.doc, line.line);
        }
        if go || side || !open {
            self.tools.peek = None;
        }
    }
}
impl NeoLogApp {
    fn swap_panes(&mut self) {
        let (Some(&a), Some(b)) = (self.active.last(), self.side_view) else {
            return;
        };
        let (ar, br) = (self.top_row, self.side_top);
        let (l, r) = (self.selected, self.side_selected);
        self.set_active_path(self.session.view_path(b));
        self.place_side(a);
        self.pending_scroll = Some(log_view::Scroll::Row(br));
        self.side_scroll = Some(log_view::Scroll::Row(ar));
        self.selected = r;
        self.side_selected = l;
        self.details.side = !self.details.side;
        self.tools.split.maximized = None;
    }
    pub(super) fn pane_header(&mut self, ui: &mut Ui, right: bool) {
        let Some(v) = (if right {
            self.side_view
        } else {
            self.active.last().copied()
        }) else {
            return;
        };
        let title = self
            .session
            .view(v)
            .map_or("", |n| n.title.as_str())
            .to_owned();
        let mut maximize = false;
        let mut swap = false;
        let mut sync = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.;
            let name = format!(
                "{}  {}",
                if right { "B" } else { "A" },
                truncate_chars(&title, if ui.available_width() < 390. { 7 } else { 18 })
            );
            let r = ui
                .add(
                    egui::Label::new(RichText::new(name).strong().color(
                        if self.details.side == right {
                            theme::p().accent_strong
                        } else {
                            theme::p().dim
                        },
                    ))
                    .sense(egui::Sense::click()),
                )
                .on_hover_text(format!("{title} · 双击最大化或还原"));
            maximize = r.double_clicked()
                || ui
                    .small_button(if self.tools.split.maximized.is_some() {
                        "还原"
                    } else {
                        "□"
                    })
                    .clicked();
            if right {
                if ui.small_button("查找/过滤").clicked() {
                    self.tools.split.tools = !self.tools.split.tools;
                }
                ui.menu_button(if self.side_sync { "同步" } else { "独立" }, |ui| {
                    if ui.selectable_label(!self.side_sync, "独立滚动").clicked() {
                        self.side_sync = false;
                        ui.close_menu();
                    }
                    for (mode, text) in [
                        (Sync::Auto, "自动"),
                        (Sync::Line, "原始行号"),
                        (Sync::Time, "校准时间"),
                        (Sync::Id, "关联 ID"),
                        (Sync::Ratio, "滚动比例"),
                    ] {
                        if ui
                            .selectable_label(self.side_sync && self.tools.split.mode == mode, text)
                            .clicked()
                        {
                            self.tools.split.mode = mode;
                            self.side_sync = true;
                            sync = true;
                            ui.close_menu();
                        }
                    }
                });
                if ui.small_button("×").on_hover_text("关闭对照").clicked() {
                    self.side_view = None;
                    self.tools.split = Default::default();
                }
            } else if ui.small_button("⇄ 交换").clicked() {
                swap = true;
            }
        });
        if maximize {
            self.tools.split.maximized = if self.tools.split.maximized.is_some() {
                None
            } else {
                Some(right)
            };
        }
        if swap {
            self.swap_panes();
        }
        if sync {
            if let Some(&main) = self.active.last() {
                self.align_split(main, self.top_row, v, true);
            }
        }
        if right && self.tools.split.tools {
            let t = &mut self.tools.split;
            let mut filter = false;
            ui.horizontal_wrapped(|ui| {
                let width = (ui.available_width() - 106.).max(65.) * 0.5;
                let r = ui.add(
                    TextEdit::singleline(&mut t.find)
                        .desired_width(width)
                        .hint_text("右侧查找"),
                );
                if r.changed() {
                    t.search = None;
                    t.matcher = SearchMatcher::build(&t.find, Default::default())
                        .ok()
                        .flatten();
                }
                let prev = ui.small_button("↑").clicked();
                if prev
                    || ui.small_button("↓").clicked()
                    || r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
                {
                    if let Some(m) = t.matcher.clone() {
                        let s = self.session.clone();
                        let n = s.visible_len(v);
                        let start = self
                            .side_selected
                            .and_then(|l| s.row_index_of(v, l))
                            .unwrap_or(self.side_top);
                        t.search = Some(crate::jobs::Job::start(move |c| {
                            for step in 1..=n {
                                if c.cancelled() {
                                    break;
                                }
                                let i = if prev {
                                    (start + n - step) % n
                                } else {
                                    (start + step) % n
                                };
                                if s.line_ref(v, i)
                                    .is_some_and(|l| m.is_match(&s.line_text(l)))
                                {
                                    return Some(i);
                                }
                            }
                            None
                        }));
                    }
                }
                let r = ui.add(
                    TextEdit::singleline(&mut t.query)
                        .desired_width(width)
                        .hint_text("右侧过滤"),
                );
                filter = ui.small_button("过滤").clicked()
                    || r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            });
            if filter {
                let q = t.query.clone();
                self.start_edit(Edit::Fork(v, q, true));
            }
        }
        if right {
            if let Some(result) = self
                .tools
                .split
                .search
                .as_ref()
                .and_then(|j| j.poll(ui.ctx()))
            {
                self.tools.split.search = None;
                if let Ok(Some(i)) = result {
                    self.side_selected = self.session.line_ref(v, i);
                    self.side_scroll = Some(log_view::Scroll::Row(i));
                } else {
                    self.status = "右侧查找无匹配".into();
                }
            }
        }
    }
    pub(super) fn align_split(&mut self, from: ViewId, row: usize, to: ViewId, right: bool) {
        let s = &self.session;
        let last = s.visible_len(to).saturating_sub(1);
        let Some(l) = s.line_ref(from, row) else {
            return;
        };
        self.tools.split.correlation = None;
        let target = match self.tools.split.mode {
            Sync::Auto => sync_row(s, from, row, to),
            Sync::Time => s.line_time(l).map_or(row, |t| row_at_time(s, to, t)),
            Sync::Line => s.row_index_of(to, l).unwrap_or_else(|| {
                let mut lo = 0;
                let mut hi = s.visible_len(to);
                while lo < hi {
                    let m = (lo + hi) / 2;
                    if s.line_ref(to, m).is_some_and(|a| a.line < l.line) {
                        lo = m + 1;
                    } else {
                        hi = m;
                    }
                }
                lo
            }),
            Sync::Ratio => ((row as f64 * last as f64)
                / s.visible_len(from).saturating_sub(1).max(1) as f64)
                .round() as usize,
            Sync::Id => {
                let s = s.clone();
                let ids = neolog_core::correlation_ids(s.plugin_for(l.doc), &s.line_text(l));
                if ids.is_empty() {
                    return;
                }
                let rev = s.rows_rev(to);
                self.tools.split.correlation = Some((
                    to,
                    right,
                    rev,
                    crate::jobs::Job::start(move |c| {
                        (0..s.visible_len(to)).find(|&i| {
                            if c.cancelled() {
                                return true;
                            }
                            s.line_ref(to, i).is_some_and(|lr| {
                                neolog_core::correlation_ids(s.plugin_for(lr.doc), &s.line_text(lr))
                                    .iter()
                                    .any(|x| ids.iter().any(|id| id.value == x.value))
                            })
                        })
                    }),
                ));
                return;
            }
        }
        .min(last);
        if right {
            self.side_scroll = Some(log_view::Scroll::Row(target));
        } else {
            self.pending_scroll = Some(log_view::Scroll::Row(target));
        }
    }
    pub(super) fn split_frame(&mut self, ctx: &egui::Context) {
        let pair = self.active.last().copied().zip(self.side_view);
        let t = &mut self.tools.split;
        if t.pair != pair {
            t.pair = pair;
            t.correlation = None;
            t.search = None;
            if pair.is_none() {
                t.maximized = None;
            }
        }
        if !self.side_sync {
            t.correlation = None;
        }
        if let Some((v, right, rev, job)) = &t.correlation {
            if let Some(result) = job.poll(ctx) {
                if let Ok(Some(row)) = result {
                    if self.session.rows_rev(*v) == *rev {
                        if *right {
                            self.side_scroll = Some(log_view::Scroll::Row(row));
                        } else {
                            self.pending_scroll = Some(log_view::Scroll::Row(row));
                        }
                    }
                }
                t.correlation = None;
            }
        }
    }
}
