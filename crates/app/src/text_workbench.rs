use crate::{
    chart::{self, ChartState, PlotAction, PlotOptions, PlotPoint, PlotSeries},
    log_fields::{field_at, Action},
    theme,
};
use eframe::egui::{self, Ui};
use neolog_core::{format_ts, LineRef, Session, ViewId};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default, PartialEq, Clone, Copy)]
pub enum Tab {
    #[default]
    Results,
    Statistics,
    History,
    Chart,
}
#[derive(Default)]
pub struct Workbench {
    pub stats: crate::stats::StatsCache,
    pub note: Option<String>,
    floating: bool,
    expanded: bool,
    pub open: bool,
    pub tab: Tab,
    pub field: String,
    key: Option<(ViewId, u64, String)>,
    next: usize,
    rows: Vec<usize>,
    points: Vec<PlotPoint>,
    series: Option<Arc<Vec<PlotSeries>>>,
    chart: ChartState,
    last: Option<LineRef>,
    untimed: usize,
    fields: Vec<String>,
    sampled: Option<(ViewId, u64)>,
}
impl Workbench {
    pub fn new(prefs: &crate::config::UiPrefs) -> Self {
        let open = prefs.stats_open.unwrap_or(false);
        Self {
            open,
            tab: if open { Tab::Statistics } else { Tab::Results },
            floating: prefs.workbench_float.unwrap_or(open),
            ..Default::default()
        }
    }
    pub fn floating(&self) -> bool {
        self.floating
    }
    pub fn close(&mut self) {
        self.open = false;
        self.expanded = false;
    }
    pub fn statistics_open(&self) -> bool {
        self.open && self.tab == Tab::Statistics
    }
    pub fn history(&mut self, key: String, chart: bool) {
        self.field = key;
        self.open = true;
        self.tab = if chart { Tab::Chart } else { Tab::History };
    }
    pub fn results(&mut self) {
        self.open = true;
        self.tab = Tab::Results;
    }
    fn scan(&mut self, s: &Session, v: ViewId) -> bool {
        if self
            .key
            .as_ref()
            .is_none_or(|(id, rev, k)| *id != v || *rev != s.rows_rev(v) || k != &self.field)
        {
            self.key = Some((v, s.rows_rev(v), self.field.clone()));
            self.next = 0;
            self.rows.clear();
            self.points.clear();
            self.series = None;
            self.chart = ChartState::default();
            self.last = None;
            self.untimed = 0;
        }
        let start = Instant::now();
        while self.next < s.visible_len(v) {
            let i = self.next;
            self.next += 1;
            if let Some(val) = field_at(s, v, i, &self.field) {
                self.rows.push(i);
                if let Some(number) = val.trim().parse::<f64>().ok().filter(|n| n.is_finite()) {
                    let lr = s.line_ref(v, i).unwrap();
                    let time = s.line_time(lr).unwrap_or_else(|| {
                        self.untimed += 1;
                        0
                    });
                    self.points.push(PlotPoint {
                        line: i,
                        time_ns: time,
                        value: number,
                    });
                }
            }
            if i % 128 == 127 && start.elapsed() > Duration::from_millis(4) {
                return false;
            }
        }
        if self.series.is_none() {
            if self.untimed > 0 {
                for p in &mut self.points {
                    p.time_ns = (p.line as i64 + 1) * 1_000_000;
                }
            }
            self.series = Some(Arc::new(vec![PlotSeries {
                name: self.field.clone(),
                color: theme::p().accent_strong,
                points: std::mem::take(&mut self.points),
            }]));
        }
        true
    }
    fn content(
        &mut self,
        ui: &mut Ui,
        s: &Session,
        v: ViewId,
        selected: Option<LineRef>,
        hits: &neolog_core::RowSet,
        input: &str,
    ) -> Option<Action> {
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Results, "查找结果");
            ui.selectable_value(&mut self.tab, Tab::Statistics, "统计");
            ui.selectable_value(&mut self.tab, Tab::History, "字段历史");
            ui.selectable_value(&mut self.tab, Tab::Chart, "数值曲线");
            if ui
                .small_button(if self.floating { "停靠" } else { "浮动" })
                .clicked()
            {
                self.floating = !self.floating;
                self.expanded = false;
            }
            if ui
                .small_button(if self.expanded { "还原" } else { "最大化" })
                .clicked()
            {
                self.expanded = !self.expanded;
            }
            if ui.small_button("收起").on_hover_text("F7").clicked() {
                self.close();
            }
            if self.tab == Tab::Results {
                ui.label(format!("{} 行", hits.len())).on_hover_text(input);
                if ui.small_button("查找…").clicked() {
                    action = Some(Action::Find);
                }
                ui.add_enabled_ui(!hits.is_empty(), |ui| {
                    if ui.small_button("全部加书签").clicked() {
                        action = Some(Action::MarkAll);
                    }
                    if ui.small_button("派生视图").clicked() {
                        action = Some(Action::ResultsView);
                    }
                });
            } else if self.tab != Tab::Statistics {
                ui.add(
                    egui::TextEdit::singleline(&mut self.field)
                        .hint_text("字段路径")
                        .desired_width(136.),
                );
                ui.menu_button("字段 ▾", |ui| {
                    let key = Some((v, s.rows_rev(v)));
                    if self.sampled != key {
                        self.fields = crate::query_bar::sample_fields(s, v);
                        self.sampled = key;
                    }
                    egui::ScrollArea::vertical()
                        .max_height(180.)
                        .show(ui, |ui| {
                            for key in &self.fields {
                                if ui.selectable_label(*key == self.field, key).clicked() {
                                    self.field = key.clone();
                                    ui.close_menu();
                                }
                            }
                        });
                });
                ui.label(format!("{} 行", self.rows.len()));
                if self.tab == Tab::Chart && ui.small_button("重置缩放").clicked() {
                    self.chart.reset_view();
                }
            }
        });
        if self.tab == Tab::Statistics {
            let a = egui::ScrollArea::vertical()
                .id_salt("view-statistics")
                .auto_shrink([false, false])
                .show(ui, |ui| crate::stats::show(ui, s, v, &mut self.stats))
                .inner;
            return match a {
                Some(crate::stats::Action::Filter(q)) => Some(Action::Query(q)),
                Some(crate::stats::Action::Jump { row, note }) => {
                    self.note = Some(note);
                    Some(Action::Jump(row))
                }
                None => action,
            };
        }
        if self.tab != Tab::Results {
            if self.field.is_empty() {
                ui.weak("选择字段，或在日志详情中点击历史、曲线");
                return action;
            }
            if !self.scan(s, v) {
                ui.ctx().request_repaint();
                ui.weak(format!(
                    "正在读取字段  {} / {}",
                    self.next,
                    s.visible_len(v)
                ));
                return action;
            }
        }
        if self.tab == Tab::Chart {
            let series = self.series.as_ref().unwrap();
            if series[0].points.is_empty() {
                ui.weak("当前视图没有该字段的数值样本");
                return action;
            }
            if self.untimed > 0 {
                ui.weak("部分记录缺少时间，横轴使用视图行号（1 毫秒代表 1 行）");
            }
            if self.last != selected {
                self.last = selected;
                self.chart.clear_cursor();
                if let Some((lr, row)) = selected.and_then(|l| s.row_index_of(v, l).map(|i| (l, i)))
                {
                    self.chart.set_cursor(
                        if self.untimed > 0 {
                            (row as i64 + 1) * 1_000_000
                        } else {
                            s.line_time(lr).unwrap_or(0)
                        },
                        row,
                    );
                }
            }
            if let Some((a, b)) = self.chart.selection.filter(|_| self.untimed == 0) {
                if ui.small_button("从框选时段派生").clicked() {
                    action = Some(Action::Range(a, b));
                }
            }
            let options = PlotOptions {
                height: ui.available_height().max(70.),
                threshold: None,
                normalize: false,
            };
            if let Some(PlotAction::Jump(i)) =
                chart::show_shared(ui, series, &mut self.chart, options)
            {
                action = Some(Action::Jump(i));
            }
        } else {
            let results = self.tab == Tab::Results;
            let count = if results { hits.len() } else { self.rows.len() };
            if count == 0 {
                ui.weak(if self.tab == Tab::Results {
                    "按 Ctrl+F 输入要查找的内容"
                } else {
                    "当前视图没有该字段"
                });
            }
            let h = ui.spacing().interact_size.y.max(19.);
            egui::ScrollArea::vertical()
                .id_salt(("text-results", v, self.tab as u8))
                .auto_shrink([false, false])
                .show_rows(ui, h, count, |ui, range| {
                    for idx in range {
                        let i = if results {
                            hits.get(idx).unwrap()
                        } else {
                            self.rows[idx]
                        };
                        let Some(l) = s.line_ref(v, i) else {
                            continue;
                        };
                        let time = s.line_time(l).map(format_ts).unwrap_or_default();
                        let file = s.doc(l.doc).unwrap().short_name();
                        let field = if self.tab == Tab::History {
                            format!("{}    ", field_at(s, v, i, &self.field).unwrap_or_default())
                        } else {
                            String::new()
                        };
                        let preview: String = s.line_text(l).chars().take(320).collect();
                        let label = format!(
                            "{file}  #{}   {time}    {field}{preview}",
                            l.line as usize + 1
                        );
                        let r = ui.add_sized(
                            [ui.available_width(), h],
                            egui::Button::new(egui::RichText::new(label).monospace().size(11.))
                                .frame(false)
                                .selected(selected == Some(l))
                                .truncate(),
                        );
                        if r.double_clicked() || r.clicked() {
                            action = Some(Action::Jump(i));
                        }
                    }
                });
        }
        action
    }
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        s: &Session,
        v: ViewId,
        selected: Option<LineRef>,
        hits: &neolog_core::RowSet,
        input: &str,
    ) -> Option<Action> {
        if !self.open {
            return None;
        }
        if self.floating || self.expanded {
            let mut open = true;
            let mut window = egui::Window::new("查找与分析")
                .id(egui::Id::new(("analysis-tools", self.expanded)))
                .open(&mut open)
                .default_size(egui::vec2(600., 360.));
            if self.expanded {
                window = window
                    .fixed_rect(ctx.available_rect().shrink(12.))
                    .title_bar(false);
            }
            let action = window
                .show(ctx, |ui| self.content(ui, s, v, selected, hits, input))
                .and_then(|r| r.inner)
                .flatten();
            if !open {
                self.close();
            }
            return action;
        }
        let max = (ctx.available_rect().height() * 0.46).max(1.);
        egui::TopBottomPanel::bottom("text-workbench")
            .resizable(true)
            .height_range(96f32.min(max)..=max)
            .default_height(214f32.min(max))
            .show(ctx, |ui| self.content(ui, s, v, selected, hits, input))
            .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_statistics_preference_opens_the_shared_workbench() {
        let mut w = Workbench::new(&crate::config::UiPrefs {
            stats_open: Some(true),
            ..Default::default()
        });
        assert!(w.statistics_open() && w.floating);
        w.results();
        assert!(!w.statistics_open() && w.open);
        assert!(!Workbench::new(&Default::default()).open);
    }

    #[test]
    fn history_and_chart_keep_filtered_row_coordinates() {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let d = s.open_text(
            "request.log",
            "skip ms=2\nkeep ms=10\nkeep ms=NaN\nkeep ms=6\n",
        );
        let root = s.create_doc_view(d).unwrap();
        let v = s.fork_view(root, "keep").unwrap();
        let mut w = Workbench::default();
        w.history("ms".into(), true);
        while !w.scan(&s, v) {}
        assert_eq!(w.rows, [0, 1, 2]);
        let points = &w.series.as_ref().unwrap()[0].points;
        assert_eq!(points.len(), 2);
        assert_eq!(points[1].line, 2);
        assert_eq!(points[1].value, 6.);
        assert_eq!(s.line_ref(v, points[1].line), Some(LineRef::new(d, 3)));
        assert_eq!(points[1].time_ns, 3_000_000);
        s.update_view(v, "skip").unwrap();
        while !w.scan(&s, v) {}
        assert_eq!(w.rows, [0]);
    }
}
