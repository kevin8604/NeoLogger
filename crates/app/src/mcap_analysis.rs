use eframe::egui::{self, pos2, vec2, Color32, Rect, RichText, Sense, Ui};
use std::sync::Arc;

use neolog_core::{
    clock_bias, clock_points, detect_anomalies, events, format_ts, series, topic_timing, DocId,
    LineRef, McapAnomaly, McapAnomalyKind, McapAnomalyRules, McapClock, McapClockPoint, McapEvent,
    McapSeries, McapTiming, McapTopic, Session, Severity,
};

use crate::{chart, theme};

const COLORS: [Color32; 8] = [
    Color32::from_rgb(91, 141, 239),
    Color32::from_rgb(224, 163, 92),
    Color32::from_rgb(63, 191, 159),
    Color32::from_rgb(186, 133, 240),
    Color32::from_rgb(224, 108, 117),
    Color32::from_rgb(86, 182, 194),
    Color32::from_rgb(201, 180, 88),
    Color32::from_rgb(125, 140, 255),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Curves,
    Frequency,
    Correlation,
    Clock,
    Anomalies,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SeriesKey {
    topic: String,
    field: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DatasetKey {
    doc: DocId,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct CurvesKey {
    dataset: DatasetKey,
    clock: McapClock,
    selected: Vec<SeriesKey>,
}

#[derive(Clone, Debug, PartialEq)]
struct TimingKey {
    dataset: DatasetKey,
    clock: McapClock,
    topic: String,
    late_factor: String,
}

#[derive(Clone, Debug, PartialEq)]
struct CorrelationKey {
    dataset: DatasetKey,
    clock: McapClock,
    topics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct ClockKey {
    dataset: DatasetKey,
    topic: String,
}

#[derive(Clone, Debug, PartialEq)]
struct AnomaliesKey {
    curves: CurvesKey,
    rule_min: String,
    rule_max: String,
    rule_rate: String,
    rule_gap_ms: String,
    rule_stuck: String,
    rule_factor: String,
}

struct Dataset {
    key: DatasetKey,
    topics: Vec<McapTopic>,
    curves_key: Option<CurvesKey>,
    plot_key: Option<CurvesKey>,
    series: Vec<McapSeries>,
    plot: Arc<Vec<chart::PlotSeries>>,
    timing_key: Option<TimingKey>,
    timing: Option<McapTiming>,
    frequency_plot: Arc<Vec<chart::PlotSeries>>,
    correlation_key: Option<CorrelationKey>,
    correlation_events: Vec<McapEvent>,
    clock_key: Option<ClockKey>,
    clock_points: Vec<McapClockPoint>,
    clock_summary: neolog_core::McapBiasSummary,
    clock_plot: Arc<Vec<chart::PlotSeries>>,
    anomalies_key: Option<AnomaliesKey>,
    anomalies: Vec<McapAnomaly>,
}

#[derive(Default)]
struct CorrelationState {
    center: Option<usize>,
    center_line: Option<usize>,
    view: Option<(i64, i64)>,
}

#[derive(Clone)]
pub struct Bookmark {
    doc: DocId,
    tab: Tab,
    clock: McapClock,
    selected: Vec<SeriesKey>,
    topic: String,
    field: String,
    timing_topic: String,
    correlation_topics: Vec<String>,
    view: Option<(i64, i64)>,
    range: Option<(i64, i64)>,
    cursor: Option<(i64, usize)>,
}

pub enum AnalysisAction {
    Drop(crate::mcap_tree::Curves),
    Jump(LineRef),
    OpenRange {
        doc: DocId,
        start: i64,
        end: i64,
        topics: Vec<String>,
        clock: McapClock,
    },
}

#[derive(Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Debug)]
pub enum Dock {
    #[default]
    Bottom,
    Right,
    Float,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct PanelLayout {
    mode: Dock,
    bottom: u16,
    right: u16,
    width: u16,
    height: u16,
}
impl Default for PanelLayout {
    fn default() -> Self {
        Self {
            mode: Dock::Bottom,
            bottom: 304,
            right: 430,
            width: 980,
            height: 720,
        }
    }
}

pub struct AnalysisState {
    pub layout: PanelLayout,
    expanded: bool,
    plot_height: f32,
    open: bool,
    doc: Option<DocId>,
    tab: Tab,
    clock: McapClock,
    topic: String,
    field: String,
    selected: Vec<SeriesKey>,
    threshold: String,
    normalize: bool,
    show_legend: bool,
    curve: chart::ChartState,
    timing_topic: String,
    late_factor: String,
    frequency: chart::ChartState,
    correlation_topics: Vec<String>,
    correlation_window_ms: String,
    correlation: CorrelationState,
    bias_threshold_ms: String,
    bias: chart::ChartState,
    rule_min: String,
    rule_max: String,
    rule_rate: String,
    rule_gap_ms: String,
    rule_stuck: String,
    rule_factor: String,
    data: Option<Dataset>,
    last_log_line: Option<LineRef>,
    needs_seed: bool,
}

impl Default for AnalysisState {
    fn default() -> Self {
        Self {
            open: false,
            layout: PanelLayout::default(),
            expanded: false,
            plot_height: 330.,
            doc: None,
            tab: Tab::Curves,
            clock: McapClock::HeaderStamp,
            topic: String::new(),
            field: String::new(),
            selected: Vec::new(),
            threshold: String::new(),
            normalize: false,
            show_legend: true,
            curve: chart::ChartState::default(),
            timing_topic: String::new(),
            late_factor: "2.0".to_string(),
            frequency: chart::ChartState::default(),
            correlation_topics: Vec::new(),
            correlation_window_ms: "50".to_string(),
            correlation: CorrelationState::default(),
            bias_threshold_ms: "100".to_string(),
            bias: chart::ChartState::default(),
            rule_min: String::new(),
            rule_max: String::new(),
            rule_rate: String::new(),
            rule_gap_ms: "1000".to_string(),
            rule_stuck: "3".to_string(),
            rule_factor: "3.0".to_string(),
            data: None,
            last_log_line: None,
            needs_seed: false,
        }
    }
}

impl AnalysisState {
    pub fn with_layout(layout: PanelLayout) -> Self {
        Self {
            layout,
            ..Self::default()
        }
    }
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn collapse(&mut self) {
        self.open = false;
        self.expanded = false;
    }
    pub fn reveal_log(&mut self) {
        self.expanded = false;
        if self.layout.mode == Dock::Float {
            self.open = false;
        }
    }
    pub fn open_for(&mut self, doc: DocId) {
        if self.doc != Some(doc) {
            self.doc = Some(doc);
            self.selected.clear();
            self.correlation_topics.clear();
            self.topic.clear();
            self.field.clear();
            self.timing_topic.clear();
            self.curve = chart::ChartState::default();
            self.frequency = chart::ChartState::default();
            self.bias = chart::ChartState::default();
            self.correlation = CorrelationState::default();
            self.data = None;
            self.last_log_line = None;
            self.needs_seed = true;
        }
        self.open = true;
    }

    pub fn open_fields(
        &mut self,
        request: crate::mcap_tree::Curves,
        add: bool,
        anomalies: bool,
    ) -> String {
        if request.fields.is_empty() {
            return "请选择数值属性".into();
        }
        self.open_for(request.doc);
        self.needs_seed = false;
        self.tab = if anomalies {
            Tab::Anomalies
        } else {
            Tab::Curves
        };
        if !add {
            self.selected.clear();
            self.curve = chart::ChartState::default();
            self.last_log_line = None;
        }
        for (topic, field) in request.fields {
            let key = SeriesKey { topic, field };
            if !self.selected.contains(&key) {
                if self.selected.len() >= COLORS.len() {
                    return "最多同时显示 8 条曲线".into();
                }
                self.selected.push(key.clone());
            }
            self.topic = key.topic;
            self.field = key.field;
        }
        self.timing_topic = self.topic.clone();
        if self.correlation_topics.is_empty() {
            self.correlation_topics.push(self.topic.clone());
        }
        format!("已选择 {} 条曲线", self.selected.len())
    }

    pub fn bookmark(&self) -> Option<Bookmark> {
        if !self.open {
            return None;
        }
        let plot = match self.tab {
            Tab::Frequency => &self.frequency,
            Tab::Clock => &self.bias,
            _ => &self.curve,
        };
        Some(Bookmark {
            doc: self.doc?,
            tab: self.tab,
            clock: self.clock,
            selected: self.selected.clone(),
            topic: self.topic.clone(),
            field: self.field.clone(),
            timing_topic: self.timing_topic.clone(),
            correlation_topics: self.correlation_topics.clone(),
            view: if self.tab == Tab::Correlation {
                self.correlation.view
            } else {
                plot.view
            },
            range: plot.selection,
            cursor: plot.cursor_ns.zip(plot.cursor_line),
        })
    }

    pub fn restore(&mut self, bookmark: Option<Bookmark>, selected: Option<LineRef>) {
        let Some(b) = bookmark else {
            self.collapse();
            return;
        };
        self.open_for(b.doc);
        self.set_clock(b.clock);
        self.needs_seed = false;
        self.tab = b.tab;
        self.topic = b.topic;
        self.field = b.field;
        self.timing_topic = b.timing_topic;
        self.selected = b.selected;
        self.correlation_topics = b.correlation_topics;
        self.last_log_line = selected;
        if b.tab == Tab::Correlation {
            self.correlation.view = b.view;
            return;
        }
        let plot = match b.tab {
            Tab::Frequency => &mut self.frequency,
            Tab::Clock => &mut self.bias,
            _ => &mut self.curve,
        };
        plot.view = b.view;
        plot.selection = b.range;
        if let Some((time, line)) = b.cursor {
            plot.set_cursor(time, line);
        } else {
            plot.clear_cursor();
        }
    }

    fn set_clock(&mut self, clock: McapClock) {
        if self.clock == clock {
            return;
        }
        self.clock = clock;
        self.curve = chart::ChartState::default();
        self.frequency = chart::ChartState::default();
        self.bias = chart::ChartState::default();
        self.correlation.center = None;
        self.correlation.view = None;
        self.last_log_line = None;
    }

    pub fn invalidate_doc_anchors(&mut self, doc: DocId) {
        if self.doc != Some(doc) {
            return;
        }
        self.curve = chart::ChartState::default();
        self.frequency = chart::ChartState::default();
        self.bias = chart::ChartState::default();
        self.correlation = CorrelationState::default();
        self.last_log_line = None;
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        session: &Session,
        selected_line: Option<LineRef>,
    ) -> Vec<AnalysisAction> {
        if !self.open {
            return Vec::new();
        }
        let mut actions = Vec::new();
        let area = ctx.available_rect();
        // Avoid a second right-hand pane squeezing the log out of narrow windows.
        // The preferred docking side is restored when there is room again.
        let narrow = self.layout.mode == Dock::Right && area.width() < 740.;
        let mode = if narrow {
            Dock::Bottom
        } else {
            self.layout.mode
        };
        let previous = self.layout;
        let expanded = self.expanded;
        let mut close = false;
        let mut content = |ui: &mut Ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .selectable_label(false, "MCAP 分析")
                    .on_hover_text("双击最大化或还原")
                    .double_clicked()
                {
                    self.expanded = !expanded;
                }
                for (dock, label) in [
                    (Dock::Bottom, "底部"),
                    (Dock::Right, "右侧"),
                    (Dock::Float, "浮窗"),
                ] {
                    if ui.selectable_label(mode == dock, label).clicked() {
                        self.layout.mode = dock;
                        self.expanded = false;
                    }
                }
                if ui
                    .small_button(if expanded { "还原" } else { "最大化" })
                    .clicked()
                {
                    self.expanded = !expanded;
                }
                close = ui.small_button("收起").on_hover_text("F7").clicked();
                if narrow && !expanded {
                    ui.weak("宽度不足，暂靠底部");
                }
            });
            let compact = !expanded && mode != Dock::Float;
            self.plot_height = if compact {
                (ui.available_height() - 117.).clamp(110., 360.)
            } else {
                (ui.available_height() - 230.).clamp(170., 650.)
            };
            egui::ScrollArea::both()
                .id_salt("analysis-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.clip_rect().width().max(240.) - 12.);
                    ui.horizontal_wrapped(|ui| {
                        self.doc_selector(ui, session);
                        for (tab, label) in [
                            (Tab::Curves, "时序曲线"),
                            (Tab::Frequency, "频率诊断"),
                            (Tab::Correlation, "跨 Topic 关联"),
                            (Tab::Clock, "时间偏差"),
                            (Tab::Anomalies, "规则异常"),
                        ] {
                            if ui.selectable_label(self.tab == tab, label).clicked() {
                                self.tab = tab;
                            }
                        }
                    });
                    self.ensure_data(session);
                    self.sync_log_cursor(session, selected_line);
                    match self.tab {
                        Tab::Curves => self.curves(ui, session, &mut actions),
                        Tab::Frequency => self.frequency_view(ui, session, &mut actions),
                        Tab::Correlation => self.correlation_view(ui, session, &mut actions),
                        Tab::Clock => self.clock_view(ui, session, &mut actions),
                        Tab::Anomalies => self.anomalies_view(ui, session, &mut actions),
                    }
                });
        };
        let response = if expanded {
            egui::Window::new("分析最大化")
                .title_bar(false)
                .fixed_rect(area.shrink(8f32.min(area.width().min(area.height()).max(0.) / 4.)))
                .movable(false)
                .resizable(false)
                .show(ctx, &mut content)
                .map(|w| w.response)
        } else {
            match mode {
                Dock::Bottom => {
                    let max = (area.height() * 0.55).max(1.);
                    Some(
                        egui::TopBottomPanel::bottom("analysis-bottom")
                            .resizable(true)
                            .default_height((previous.bottom as f32).min(max))
                            .height_range(120f32.min(max)..=max)
                            .show(ctx, &mut content)
                            .response,
                    )
                }
                Dock::Right => {
                    let max = (area.width() * 0.48).max(1.);
                    Some(
                        egui::SidePanel::right("analysis-right")
                            .resizable(true)
                            .default_width((previous.right as f32).min(max))
                            .width_range(300f32.min(max)..=max)
                            .show(ctx, &mut content)
                            .response,
                    )
                }
                Dock::Float => egui::Window::new("MCAP 分析工作台")
                    .title_bar(false)
                    .default_size([
                        previous.width.clamp(320, 4000) as f32,
                        previous.height.clamp(180, 3000) as f32,
                    ])
                    .min_size([290., 160.])
                    .show(ctx, &mut content)
                    .map(|w| w.response),
            }
        };
        if let Some(response) = response {
            if !expanded && !narrow && !ctx.input(|i| i.pointer.any_down()) {
                match mode {
                    Dock::Bottom => self.layout.bottom = response.rect.height().round() as u16,
                    Dock::Right => self.layout.right = response.rect.width().round() as u16,
                    Dock::Float => {
                        self.layout.width = (response.rect.width()
                            - 2. * ctx.style().spacing.window_margin.left)
                            .round() as u16;
                        self.layout.height = (response.rect.height()
                            - 2. * ctx.style().spacing.window_margin.top)
                            .round() as u16;
                    }
                }
            }
            if response
                .dnd_hover_payload::<crate::mcap_tree::Curves>()
                .is_some()
            {
                ctx.layer_painter(response.layer_id).rect_stroke(
                    response.rect,
                    5.,
                    egui::Stroke::new(2.0_f32, theme::p().accent),
                );
            }
            if let Some(payload) = response.dnd_release_payload::<crate::mcap_tree::Curves>() {
                actions.push(AnalysisAction::Drop((*payload).clone()));
            }
        }
        if close {
            self.collapse();
        }
        actions
    }

    fn doc_selector(&mut self, ui: &mut Ui, session: &Session) {
        let docs: Vec<(DocId, String)> = session
            .docs()
            .iter()
            .filter(|doc| doc.mcap().is_some())
            .map(|doc| (doc.id, doc.short_name()))
            .collect();
        if docs.is_empty() {
            self.open = false;
            return;
        }
        let mut switched = None;
        egui::ComboBox::from_id_salt("mcap-analysis-doc")
            .selected_text(
                docs.iter()
                    .find(|(id, _)| Some(*id) == self.doc)
                    .map(|(_, name)| name.as_str())
                    .unwrap_or("选择 MCAP"),
            )
            .width(280.0)
            .show_ui(ui, |ui| {
                for (id, name) in &docs {
                    if ui.selectable_label(Some(*id) == self.doc, name).clicked() {
                        switched = Some(*id);
                    }
                }
            });
        if let Some(doc) = switched {
            self.open_for(doc);
        }
        if self.doc.is_none() {
            self.open_for(docs[0].0);
        }
        self.ensure_dataset(session);
        if self.needs_seed {
            self.seed_selection(session);
            self.needs_seed = false;
        }
    }

    fn seed_selection(&mut self, session: &Session) {
        let Some(doc) = self.doc.and_then(|id| session.doc(id)) else {
            return;
        };
        let Some(bag) = doc.bag() else {
            return;
        };
        let topics = &bag.catalog().topics;
        if let Some(topic) = topics.first() {
            self.topic = topic.name.clone();
            self.timing_topic = topic.name.clone();
        }
        for topic in topics {
            if let Some(prop) = topic.props.iter().find(|prop| prop.numeric) {
                self.topic = topic.name.clone();
                self.field = prop.path.clone();
                self.selected.push(SeriesKey {
                    topic: topic.name.clone(),
                    field: prop.path.clone(),
                });
                break;
            }
        }
        for topic in topics.iter().take(3) {
            self.correlation_topics.push(topic.name.clone());
        }
    }

    fn sync_log_cursor(&mut self, session: &Session, selected_line: Option<LineRef>) {
        let Some(line) = selected_line else {
            return;
        };
        if self.last_log_line == Some(line) {
            return;
        }
        self.last_log_line = Some(line);
        let Some(doc) = self.doc.and_then(|id| session.doc(id)) else {
            return;
        };
        if doc.id != line.doc {
            return;
        }
        let Some(bag) = doc.bag() else {
            return;
        };
        if line.line as usize >= bag.len() {
            return;
        }
        let time = bag.clock_time(line.line as usize, self.clock);
        self.curve.set_cursor(time, line.line as usize);
        self.frequency.set_cursor(time, line.line as usize);
        self.bias.set_cursor(time, line.line as usize);
        if let Some(data) = &self.data {
            if let Some(index) = data
                .correlation_events
                .iter()
                .position(|event| event.line == line.line as usize)
            {
                self.correlation.center = Some(index);
                self.correlation.center_line = Some(line.line as usize);
            }
        }
    }

    fn curves(&mut self, ui: &mut Ui, session: &Session, actions: &mut Vec<AnalysisAction>) {
        self.ensure_data(session);
        if self.expanded || self.layout.mode == Dock::Float || self.selected.is_empty() {
            self.series_controls(ui);
        } else {
            ui.collapsing(format!("曲线设置 ({})", self.selected.len()), |ui| {
                self.series_controls(ui)
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("时间轴");
            egui::ComboBox::from_id_salt("mcap-analysis-clock")
                .selected_text(clock_label(self.clock))
                .show_ui(ui, |ui| {
                    for clock in [
                        McapClock::HeaderStamp,
                        McapClock::LogTime,
                        McapClock::PublishTime,
                    ] {
                        if ui
                            .selectable_label(self.clock == clock, clock_label(clock))
                            .clicked()
                        {
                            self.set_clock(clock);
                        }
                    }
                });
            ui.checkbox(&mut self.normalize, "各曲线独立归一化");
            ui.checkbox(&mut self.show_legend, "图例");
            ui.label("阈值");
            ui.add(egui::TextEdit::singleline(&mut self.threshold).desired_width(80.0));
            if ui.small_button("重置缩放").clicked() {
                self.curve.reset_view();
            }
            if ui.small_button("缩小").clicked() {
                self.curve.zoom_out();
            }
        });
        if self.show_legend {
            ui.horizontal_wrapped(|ui| {
                let selected = self.selected.clone();
                for (index, key) in selected.iter().enumerate() {
                    ui.label(
                        RichText::new(format!("{} · {}", key.topic, key.field))
                            .color(COLORS[index % COLORS.len()])
                            .size(11.0),
                    );
                }
            });
        }
        let options = chart::PlotOptions {
            threshold: parse_optional_f64(&self.threshold),
            normalize: self.normalize,
            height: self.plot_height,
        };
        let action = self
            .data
            .as_ref()
            .and_then(|data| chart::show_shared(ui, &data.plot, &mut self.curve, options));
        if let Some(chart::PlotAction::Jump(line)) = action {
            if let Some(doc) = self.doc {
                actions.push(AnalysisAction::Jump(LineRef {
                    doc,
                    line: line as u32,
                }));
            }
        }
        if let Some((start, end)) = self.curve.selection {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "已框选 {} → {}（{:.3}s）",
                    format_ts(start),
                    format_ts(end),
                    (end - start) as f64 / 1e9
                ));
                if ui.button("生成该时段全部消息视图").clicked() {
                    if let Some(doc) = self.doc {
                        actions.push(AnalysisAction::OpenRange {
                            doc,
                            start,
                            end,
                            topics: Vec::new(),
                            clock: self.clock,
                        });
                    }
                }
                if ui.small_button("清除").clicked() {
                    self.curve.selection = None;
                }
            });
        }
        ui.label(
            RichText::new("滚轮缩放 · 拖拽平移 · Shift+拖拽框选 · 单击曲线跳回日志")
                .size(10.5)
                .color(theme::p().faint),
        );
        let _ = session;
    }

    fn series_controls(&mut self, ui: &mut Ui) {
        let topics: Vec<String> = self
            .data
            .as_ref()
            .map(|data| data.topics.iter().map(|topic| topic.name.clone()).collect())
            .unwrap_or_default();
        if topics.is_empty() {
            ui.label(RichText::new("这个 MCAP 没有 Topic").color(theme::p().dim));
            return;
        }
        if !topics.iter().any(|topic| topic == &self.topic) {
            self.topic = topics[0].clone();
        }
        let fields: Vec<String> = self
            .data
            .as_ref()
            .and_then(|data| data.topics.iter().find(|topic| topic.name == self.topic))
            .map(|topic| {
                topic
                    .props
                    .iter()
                    .filter(|prop| prop.numeric)
                    .map(|prop| prop.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        if !fields.iter().any(|field| field == &self.field) {
            self.field = fields.first().cloned().unwrap_or_default();
        }
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("mcap-analysis-series-topic")
                .selected_text(&self.topic)
                .width(260.0)
                .show_ui(ui, |ui| {
                    for topic in &topics {
                        if ui.selectable_label(&self.topic == topic, topic).clicked() {
                            let field = first_numeric_field(
                                self.data
                                    .as_ref()
                                    .map(|data| data.topics.as_slice())
                                    .unwrap_or(&[]),
                                topic,
                            );
                            self.topic = topic.clone();
                            self.field = field.unwrap_or_default();
                        }
                    }
                });
            egui::ComboBox::from_id_salt("mcap-analysis-series-field")
                .selected_text(if self.field.is_empty() {
                    "无数值字段"
                } else {
                    &self.field
                })
                .width(220.0)
                .show_ui(ui, |ui| {
                    for field in &fields {
                        if ui.selectable_label(&self.field == field, field).clicked() {
                            self.field = field.clone();
                        }
                    }
                });
            if ui
                .button("添加曲线")
                .on_hover_text("最多同时显示 8 条")
                .clicked()
                && !self.field.is_empty()
                && self.selected.len() < 8
            {
                let key = SeriesKey {
                    topic: self.topic.clone(),
                    field: self.field.clone(),
                };
                if !self.selected.contains(&key) {
                    self.selected.push(key);
                }
            }
        });
        let mut remove = None;
        for (index, key) in self.selected.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("●").color(COLORS[index % COLORS.len()]));
                ui.label(RichText::new(format!("{} · {}", key.topic, key.field)).size(11.5));
                if ui.small_button("移除").clicked() {
                    remove = Some(index);
                }
            });
        }
        if let Some(index) = remove {
            self.selected.remove(index);
        }
    }

    fn frequency_view(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        actions: &mut Vec<AnalysisAction>,
    ) {
        let topics: Vec<String> = self
            .data
            .as_ref()
            .map(|data| data.topics.iter().map(|topic| topic.name.clone()).collect())
            .unwrap_or_default();
        if !topics.iter().any(|topic| topic == &self.timing_topic) {
            self.timing_topic = topics.first().cloned().unwrap_or_default();
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Topic");
            egui::ComboBox::from_id_salt("mcap-frequency-topic")
                .selected_text(&self.timing_topic)
                .width(300.0)
                .show_ui(ui, |ui| {
                    for topic in &topics {
                        if ui
                            .selectable_label(&self.timing_topic == topic, topic)
                            .clicked()
                        {
                            self.timing_topic = topic.clone();
                            self.frequency.reset_view();
                            self.frequency.clear_cursor();
                        }
                    }
                });
            ui.label("迟到倍数");
            ui.add(egui::TextEdit::singleline(&mut self.late_factor).desired_width(55.0));
            ui.label("时间轴");
            egui::ComboBox::from_id_salt("mcap-frequency-clock")
                .selected_text(clock_label(self.clock))
                .show_ui(ui, |ui| {
                    for clock in [
                        McapClock::HeaderStamp,
                        McapClock::LogTime,
                        McapClock::PublishTime,
                    ] {
                        if ui
                            .selectable_label(self.clock == clock, clock_label(clock))
                            .clicked()
                        {
                            self.set_clock(clock);
                        }
                    }
                });
        });
        if parse_optional_f64(&self.late_factor).is_some_and(|value| value < 1.0) {
            ui.label(
                RichText::new("迟到倍数必须是大于等于 1 的有限数值")
                    .color(theme::ink(Severity::Error.color())),
            );
            return;
        }
        self.ensure_data(session);
        let Some(timing) = self.data.as_ref().and_then(|data| data.timing.as_ref()) else {
            ui.label(RichText::new("没有可用的消息时间戳").color(theme::p().dim));
            return;
        };
        ui.horizontal_wrapped(|ui| {
            metric(
                ui,
                "周期估计 P50",
                timing.p50_ns.map(|ns| format_duration(ns as i64)),
            );
            metric(
                ui,
                "P95 间隔",
                timing.p95_ns.map(|ns| format_duration(ns as i64)),
            );
            metric(
                ui,
                "P99 间隔",
                timing.p99_ns.map(|ns| format_duration(ns as i64)),
            );
            metric(ui, "最大间隙", Some(format_duration(timing.max_gap_ns)));
            metric(
                ui,
                "最长连续迟到",
                Some(format!("{} 次", timing.max_late_run)),
            );
        });
        let options = chart::PlotOptions {
            threshold: None,
            normalize: false,
            height: self.plot_height,
        };
        if let Some(chart::PlotAction::Jump(line)) = self.data.as_ref().and_then(|data| {
            chart::show_shared(ui, &data.frequency_plot, &mut self.frequency, options)
        }) {
            if let Some(doc) = self.doc {
                actions.push(AnalysisAction::Jump(LineRef {
                    doc,
                    line: line as u32,
                }));
            }
        }
        ui.label(
            RichText::new("实际频率（Hz），按相邻消息间隔计算")
                .size(10.5)
                .color(theme::p().faint),
        );
        ui.separator();
        ui.label(RichText::new("最大间隔 / 迟到点（点击跳转）").strong());
        let mut late: Vec<_> = timing.points.iter().filter(|point| point.late).collect();
        late.sort_by_key(|point| std::cmp::Reverse(point.interval_ns));
        egui::ScrollArea::vertical()
            .max_height(150.0)
            .show(ui, |ui| {
                for point in late.into_iter().take(30) {
                    if ui
                        .selectable_label(
                            false,
                            format!(
                                "{} · {:.3}s · {:.2}Hz",
                                format_ts(point.time_ns),
                                point.interval_ns as f64 / 1e9,
                                point.hz
                            ),
                        )
                        .clicked()
                    {
                        if let Some(doc) = self.doc {
                            actions.push(AnalysisAction::Jump(LineRef {
                                doc,
                                line: point.line as u32,
                            }));
                        }
                    }
                }
            });
    }

    fn correlation_view(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        actions: &mut Vec<AnalysisAction>,
    ) {
        let topics: Vec<String> = self
            .data
            .as_ref()
            .map(|data| data.topics.iter().map(|topic| topic.name.clone()).collect())
            .unwrap_or_default();
        ui.label(RichText::new("固定 Topic（同一时间轴并列）").strong());
        egui::ScrollArea::vertical()
            .max_height(120.0)
            .show(ui, |ui| {
                for topic in topics {
                    let mut checked = self.correlation_topics.contains(&topic);
                    if ui.checkbox(&mut checked, &topic).changed() {
                        if checked && self.correlation_topics.len() < 8 {
                            self.correlation_topics.push(topic);
                        } else {
                            self.correlation_topics
                                .retain(|selected| selected != &topic);
                        }
                    }
                }
            });
        ui.horizontal_wrapped(|ui| {
            ui.label("关联窗口");
            ui.add(egui::TextEdit::singleline(&mut self.correlation_window_ms).desired_width(70.0));
            ui.label("ms");
        });
        self.ensure_data(session);
        let Some(data) = self.data.as_ref() else {
            return;
        };
        let window = parse_optional_i64(&self.correlation_window_ms)
            .filter(|value| (1..=i64::MAX / 1_000_000).contains(value))
            .unwrap_or(50)
            * 1_000_000;
        let mut clicked = None;
        correlation_timeline(
            ui,
            &data.correlation_events,
            &self.correlation_topics,
            &mut self.correlation,
            window,
            &mut clicked,
        );
        if let Some(index) = clicked {
            self.correlation.center = Some(index);
            self.correlation.center_line =
                data.correlation_events.get(index).map(|event| event.line);
            if let (Some(doc), Some(event)) = (self.doc, data.correlation_events.get(index)) {
                actions.push(AnalysisAction::Jump(LineRef {
                    doc,
                    line: event.line as u32,
                }));
            }
        }
        if let Some(center) = self
            .correlation
            .center
            .and_then(|index| data.correlation_events.get(index))
        {
            let related = related_event_indices(
                &data.correlation_events,
                self.correlation.center.unwrap(),
                window,
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "事件 {} · {} · {} · 关联 {} 条",
                    center.line + 1,
                    self.correlation_topics
                        .get(center.topic as usize)
                        .map(String::as_str)
                        .unwrap_or("Topic"),
                    format_ts(center.time_ns),
                    related.len()
                ));
                if ui.button("打开 ±窗口关联视图").clicked() {
                    if let Some(doc) = self.doc {
                        actions.push(AnalysisAction::OpenRange {
                            doc,
                            start: center.time_ns.saturating_sub(window),
                            end: center.time_ns.saturating_add(window),
                            topics: self.correlation_topics.clone(),
                            clock: self.clock,
                        });
                    }
                }
            });
            egui::ScrollArea::vertical()
                .max_height(130.0)
                .show(ui, |ui| {
                    for index in related.into_iter().take(80) {
                        if let Some(event) = data.correlation_events.get(index) {
                            if ui
                                .selectable_label(
                                    false,
                                    format!(
                                        "{} · {} · 行 {}",
                                        self.correlation_topics
                                            .get(event.topic as usize)
                                            .map(String::as_str)
                                            .unwrap_or("Topic"),
                                        format_ts(event.time_ns),
                                        event.line + 1
                                    ),
                                )
                                .clicked()
                            {
                                if let Some(doc) = self.doc {
                                    actions.push(AnalysisAction::Jump(LineRef {
                                        doc,
                                        line: event.line as u32,
                                    }));
                                }
                            }
                        }
                    }
                });
        }
    }

    fn clock_view(&mut self, ui: &mut Ui, session: &Session, actions: &mut Vec<AnalysisAction>) {
        let topics: Vec<String> = self
            .data
            .as_ref()
            .map(|data| data.topics.iter().map(|topic| topic.name.clone()).collect())
            .unwrap_or_default();
        if !topics.iter().any(|topic| topic == &self.timing_topic) {
            self.timing_topic = topics.first().cloned().unwrap_or_default();
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Topic");
            egui::ComboBox::from_id_salt("mcap-clock-topic")
                .selected_text(&self.timing_topic)
                .width(300.0)
                .show_ui(ui, |ui| {
                    for topic in &topics {
                        if ui
                            .selectable_label(&self.timing_topic == topic, topic)
                            .clicked()
                        {
                            self.timing_topic = topic.clone();
                            self.bias.reset_view();
                            self.bias.clear_cursor();
                        }
                    }
                });
            ui.label("偏差筛选");
            ui.add(egui::TextEdit::singleline(&mut self.bias_threshold_ms).desired_width(80.0));
            ui.label("ms");
        });
        if parse_optional_f64(&self.bias_threshold_ms).is_some_and(|value| value < 0.0) {
            ui.label(
                RichText::new("偏差阈值必须是非负有限数值")
                    .color(theme::ink(Severity::Error.color())),
            );
            return;
        }
        self.ensure_data(session);
        let Some(data) = self.data.as_ref() else {
            return;
        };
        let summary = data.clock_summary;
        ui.label(
            RichText::new(
                "header.stamp → log_time：数据产生到被记录；publish_time → log_time：发布到记录。二者都不等同于网络延迟。",
            )
            .size(10.5)
            .color(theme::p().faint),
        );
        ui.horizontal_wrapped(|ui| {
            metric(ui, "样本", Some(summary.samples.to_string()));
            metric(
                ui,
                "数据→记录 P50",
                summary.data_p50_ns.map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "数据→记录 P95",
                summary.data_p95_ns.map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "数据→记录 P99",
                summary.data_p99_ns.map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "发布→记录 P50",
                summary
                    .publish_p50_ns
                    .map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "发布→记录 P95",
                summary
                    .publish_p95_ns
                    .map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "发布→记录 P99",
                summary
                    .publish_p99_ns
                    .map(|ns| format!("{:.3}ms", ns / 1e6)),
            );
            metric(
                ui,
                "数据最大绝对偏差",
                Some(format!("{:.3}ms", summary.data_max_abs_ns as f64 / 1e6)),
            );
            metric(
                ui,
                "发布最大绝对偏差",
                Some(format!("{:.3}ms", summary.publish_max_abs_ns as f64 / 1e6)),
            );
            metric(ui, "负数据偏差", Some(summary.negative_data.to_string()));
            metric(ui, "负发布偏差", Some(summary.negative_publish.to_string()));
        });
        let options = chart::PlotOptions {
            threshold: parse_optional_f64(&self.bias_threshold_ms),
            normalize: false,
            height: self.plot_height,
        };
        if let Some(chart::PlotAction::Jump(line)) = self
            .data
            .as_ref()
            .and_then(|data| chart::show_shared(ui, &data.clock_plot, &mut self.bias, options))
        {
            if let Some(doc) = self.doc {
                actions.push(AnalysisAction::Jump(LineRef {
                    doc,
                    line: line as u32,
                }));
            }
        }
        ui.label(
            RichText::new("偏差曲线（ms）")
                .size(10.5)
                .color(theme::p().faint),
        );
        ui.separator();
        ui.label(RichText::new("超过阈值的时间戳（点击跳转）").strong());
        let threshold = parse_optional_f64(&self.bias_threshold_ms).unwrap_or(100.0) * 1e6;
        let mut outliers: Vec<_> = data
            .clock_points
            .iter()
            .filter(|point| {
                point
                    .data_to_log_ns
                    .is_some_and(|ns| (ns as f64).abs() > threshold)
                    || point
                        .publish_to_log_ns
                        .is_some_and(|ns| (ns as f64).abs() > threshold)
            })
            .collect();
        outliers.sort_by_key(|point| {
            std::cmp::Reverse(
                point
                    .data_to_log_ns
                    .unwrap_or(0)
                    .unsigned_abs()
                    .max(point.publish_to_log_ns.unwrap_or(0).unsigned_abs()),
            )
        });
        egui::ScrollArea::vertical()
            .max_height(210.0)
            .show(ui, |ui| {
                egui::Grid::new("mcap-clock-outliers")
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label("行");
                        ui.label("log_time");
                        ui.label("publish_time");
                        ui.label("header.stamp");
                        ui.label("数据→记录");
                        ui.label("发布→记录");
                        ui.end_row();
                        for point in outliers.into_iter().take(300) {
                            if ui
                                .selectable_label(false, (point.line + 1).to_string())
                                .clicked()
                            {
                                if let Some(doc) = self.doc {
                                    actions.push(AnalysisAction::Jump(LineRef {
                                        doc,
                                        line: point.line as u32,
                                    }));
                                }
                            }
                            ui.label(format_ts(point.log_ns));
                            ui.label(if point.publish_ns > 0 {
                                format_ts(point.publish_ns)
                            } else {
                                "-".to_string()
                            });
                            ui.label(if point.stamp_ns > 0 {
                                format_ts(point.stamp_ns)
                            } else {
                                "-".to_string()
                            });
                            ui.label(
                                point
                                    .data_to_log_ns
                                    .map(|ns| format!("{:.3}ms", ns as f64 / 1e6))
                                    .unwrap_or_else(|| "-".to_string()),
                            );
                            ui.label(
                                point
                                    .publish_to_log_ns
                                    .map(|ns| format!("{:.3}ms", ns as f64 / 1e6))
                                    .unwrap_or_else(|| "-".to_string()),
                            );
                            ui.end_row();
                        }
                    });
            });
    }

    fn anomalies_view(
        &mut self,
        ui: &mut Ui,
        session: &Session,
        actions: &mut Vec<AnalysisAction>,
    ) {
        if self.expanded || self.layout.mode == Dock::Float || self.selected.is_empty() {
            self.series_controls(ui);
        } else {
            ui.collapsing(format!("曲线设置 ({})", self.selected.len()), |ui| {
                self.series_controls(ui)
            });
        }
        ui.label(
            RichText::new("规则应用到上方已选数值字段；间隔与周期规则按 Topic 去重。")
                .size(10.5)
                .color(theme::p().faint),
        );
        egui::Grid::new("mcap-anomaly-rules")
            .num_columns(6)
            .show(ui, |ui| {
                rule_input(ui, "最小值", &mut self.rule_min);
                rule_input(ui, "最大值", &mut self.rule_max);
                rule_input(ui, "最大变化率/s", &mut self.rule_rate);
                rule_input(ui, "最大间隙 ms", &mut self.rule_gap_ms);
                rule_input(ui, "不动样本数", &mut self.rule_stuck);
                rule_input(ui, "周期突变倍数", &mut self.rule_factor);
            });
        if self.anomaly_rules().is_none() {
            ui.label(RichText::new("规则无效：请输入有限数值，最小值不大于最大值，变化率非负，间隙非负，周期倍数至少为 1").color(theme::ink(Severity::Error.color())));
            return;
        }
        self.ensure_data(session);
        let Some(data) = self.data.as_ref() else {
            return;
        };
        ui.label(
            RichText::new(format!(
                "命中 {} 项（点击跳到对应消息）",
                data.anomalies.len()
            ))
            .strong(),
        );
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("mcap-anomaly-results")
                .striped(true)
                .show(ui, |ui| {
                    ui.label("类型");
                    ui.label("Topic");
                    ui.label("字段");
                    ui.label("时间");
                    ui.label("说明");
                    ui.end_row();
                    for anomaly in data.anomalies.iter().take(1000) {
                        if ui
                            .selectable_label(
                                false,
                                RichText::new(anomaly_kind_label(anomaly.kind))
                                    .color(anomaly_color(anomaly.kind)),
                            )
                            .clicked()
                        {
                            if let Some(doc) = self.doc {
                                actions.push(AnalysisAction::Jump(LineRef {
                                    doc,
                                    line: anomaly.line as u32,
                                }));
                            }
                        }
                        ui.label(&anomaly.topic);
                        ui.label(anomaly.field.as_deref().unwrap_or("-"));
                        ui.label(format_ts(anomaly.end_ns));
                        ui.label(&anomaly.detail);
                        ui.end_row();
                    }
                });
        });
    }

    fn curves_key(&self, dataset: DatasetKey) -> CurvesKey {
        CurvesKey {
            dataset,
            clock: self.clock,
            selected: self.selected.clone(),
        }
    }

    fn ensure_dataset(&mut self, session: &Session) {
        let Some(doc_id) = self.doc else {
            self.data = None;
            return;
        };
        let Some(bag) = session.doc(doc_id).and_then(|doc| doc.bag()) else {
            self.data = None;
            return;
        };
        let key = DatasetKey {
            doc: doc_id,
            generation: bag.generation(),
        };
        if self.data.as_ref().is_some_and(|data| data.key == key) {
            return;
        }
        self.data = Some(Dataset {
            key,
            topics: bag.catalog().topics.clone(),
            curves_key: None,
            plot_key: None,
            series: Vec::new(),
            plot: Arc::new(Vec::new()),
            timing_key: None,
            timing: None,
            frequency_plot: Arc::new(Vec::new()),
            correlation_key: None,
            correlation_events: Vec::new(),
            clock_key: None,
            clock_points: Vec::new(),
            clock_summary: Default::default(),
            clock_plot: Arc::new(Vec::new()),
            anomalies_key: None,
            anomalies: Vec::new(),
        });
    }

    fn ensure_series(&mut self, session: &Session) {
        self.ensure_dataset(session);
        let dataset = self.data.as_ref().map(|data| data.key);
        let Some(dataset) = dataset else {
            return;
        };
        let key = self.curves_key(dataset);
        let Some(data) = self.data.as_mut() else {
            return;
        };
        if data.curves_key.as_ref() != Some(&key) {
            let Some(bag) = session.doc(key.dataset.doc).and_then(|doc| doc.bag()) else {
                return;
            };
            data.series = key
                .selected
                .iter()
                .map(|selected| series(bag, &selected.topic, &selected.field, key.clock))
                .collect();
            data.curves_key = Some(key.clone());
        }
        if self.tab == Tab::Curves {
            self.refresh_plot(key);
        }
    }

    fn refresh_plot(&mut self, key: CurvesKey) {
        let Some(data) = self.data.as_mut() else {
            return;
        };
        if data.plot_key.as_ref() == Some(&key) {
            return;
        }
        data.plot = Arc::new(
            data.series
                .iter()
                .enumerate()
                .map(|(index, series)| chart::PlotSeries {
                    name: format!("{} · {}", series.topic, series.field),
                    color: COLORS[index % COLORS.len()],
                    points: series
                        .points
                        .iter()
                        .map(|point| chart::PlotPoint {
                            time_ns: point.time_ns,
                            value: point.value,
                            line: point.line,
                        })
                        .collect(),
                })
                .collect(),
        );
        data.plot_key = Some(key);
    }

    fn ensure_data(&mut self, session: &Session) {
        self.ensure_dataset(session);
        let Some(data) = self.data.as_ref() else {
            return;
        };
        let dataset = data.key;
        match self.tab {
            Tab::Curves => self.ensure_series(session),
            Tab::Frequency => {
                let key = TimingKey {
                    dataset,
                    clock: self.clock,
                    topic: self.timing_topic.clone(),
                    late_factor: self.late_factor.clone(),
                };
                if self
                    .data
                    .as_ref()
                    .is_some_and(|data| data.timing_key.as_ref() == Some(&key))
                {
                    return;
                }
                let Some(bag) = session.doc(dataset.doc).and_then(|doc| doc.bag()) else {
                    return;
                };
                let late_factor = parse_optional_f64(&key.late_factor)
                    .filter(|value| *value >= 1.0)
                    .unwrap_or(2.0);
                let timing = (!key.topic.is_empty())
                    .then(|| topic_timing(bag, &key.topic, key.clock, late_factor));
                let frequency_plot = timing
                    .as_ref()
                    .map(|timing| {
                        Arc::new(vec![chart::PlotSeries {
                            name: format!("{} · Hz", timing.topic),
                            color: COLORS[1],
                            points: timing
                                .points
                                .iter()
                                .map(|point| chart::PlotPoint {
                                    time_ns: point.time_ns,
                                    value: point.hz,
                                    line: point.line,
                                })
                                .collect(),
                        }])
                    })
                    .unwrap_or_else(|| Arc::new(Vec::new()));
                let data = self.data.as_mut().unwrap();
                data.timing = timing;
                data.frequency_plot = frequency_plot;
                data.timing_key = Some(key);
            }
            Tab::Correlation => {
                let key = CorrelationKey {
                    dataset,
                    clock: self.clock,
                    topics: self.correlation_topics.clone(),
                };
                if self
                    .data
                    .as_ref()
                    .is_some_and(|data| data.correlation_key.as_ref() == Some(&key))
                {
                    return;
                }
                let Some(bag) = session.doc(dataset.doc).and_then(|doc| doc.bag()) else {
                    return;
                };
                let events = events(bag, &key.topics, key.clock);
                let center = remap_correlation_center(&events, self.correlation.center_line);
                let data = self.data.as_mut().unwrap();
                data.correlation_events = events;
                data.correlation_key = Some(key);
                self.correlation.center = center;
            }
            Tab::Clock => {
                let key = ClockKey {
                    dataset,
                    topic: self.timing_topic.clone(),
                };
                if self
                    .data
                    .as_ref()
                    .is_some_and(|data| data.clock_key.as_ref() == Some(&key))
                {
                    return;
                }
                let Some(bag) = session.doc(dataset.doc).and_then(|doc| doc.bag()) else {
                    return;
                };
                let points = clock_points(bag, Some(&key.topic));
                let summary = clock_bias(&points);
                let plot = Arc::new(vec![
                    chart::PlotSeries {
                        name: "header.stamp → log_time".to_string(),
                        color: COLORS[0],
                        points: points
                            .iter()
                            .filter_map(|point| {
                                point.data_to_log_ns.map(|ns| chart::PlotPoint {
                                    time_ns: point.order_ns,
                                    value: ns as f64 / 1e6,
                                    line: point.line,
                                })
                            })
                            .collect(),
                    },
                    chart::PlotSeries {
                        name: "publish_time → log_time".to_string(),
                        color: COLORS[1],
                        points: points
                            .iter()
                            .filter_map(|point| {
                                point.publish_to_log_ns.map(|ns| chart::PlotPoint {
                                    time_ns: point.order_ns,
                                    value: ns as f64 / 1e6,
                                    line: point.line,
                                })
                            })
                            .collect(),
                    },
                ]);
                let data = self.data.as_mut().unwrap();
                data.clock_points = points;
                data.clock_summary = summary;
                data.clock_plot = plot;
                data.clock_key = Some(key);
            }
            Tab::Anomalies => {
                self.ensure_series(session);
                let key = AnomaliesKey {
                    curves: self.curves_key(dataset),
                    rule_min: self.rule_min.clone(),
                    rule_max: self.rule_max.clone(),
                    rule_rate: self.rule_rate.clone(),
                    rule_gap_ms: self.rule_gap_ms.clone(),
                    rule_stuck: self.rule_stuck.clone(),
                    rule_factor: self.rule_factor.clone(),
                };
                if self
                    .data
                    .as_ref()
                    .is_some_and(|data| data.anomalies_key.as_ref() == Some(&key))
                {
                    return;
                }
                let Some(bag) = session.doc(dataset.doc).and_then(|doc| doc.bag()) else {
                    return;
                };
                let Some(rules) = self.anomaly_rules() else {
                    return;
                };
                let anomalies = detect_anomalies(
                    bag,
                    self.data
                        .as_ref()
                        .map(|data| data.series.as_slice())
                        .unwrap_or(&[]),
                    &rules,
                );
                let data = self.data.as_mut().unwrap();
                data.anomalies = anomalies;
                data.anomalies_key = Some(key);
            }
        }
    }

    fn anomaly_rules(&self) -> Option<McapAnomalyRules> {
        let min = optional_number(&self.rule_min, "最小值")?;
        let max = optional_number(&self.rule_max, "最大值")?;
        let rate = optional_number(&self.rule_rate, "最大变化率")?;
        let gap = optional_nonnegative_i64(&self.rule_gap_ms, "最大间隙")?;
        let stuck = if self.rule_stuck.trim().is_empty() {
            0
        } else {
            self.rule_stuck.trim().parse::<usize>().ok()?
        };
        let factor = optional_number(&self.rule_factor, "周期突变倍数")?;
        if min.zip(max).is_some_and(|(min, max)| min > max)
            || rate.is_some_and(|rate| rate < 0.0)
            || factor.is_some_and(|factor| factor < 1.0)
        {
            return None;
        }
        Some(McapAnomalyRules {
            min,
            max,
            max_rate_per_s: rate,
            max_gap_ns: gap.map(|ms| ms.saturating_mul(1_000_000)),
            stuck_samples: stuck,
            period_factor: factor.unwrap_or(3.0),
        })
    }
}

fn rule_input(ui: &mut Ui, label: &str, value: &mut String) {
    ui.label(label);
    ui.add(egui::TextEdit::singleline(value).desired_width(90.0));
}

fn metric(ui: &mut Ui, label: &str, value: Option<String>) {
    ui.label(RichText::new(label).size(10.0).color(theme::p().faint));
    ui.label(
        RichText::new(value.unwrap_or_else(|| "-".to_string()))
            .size(13.0)
            .color(theme::p().text),
    );
}

fn clock_label(clock: McapClock) -> &'static str {
    match clock {
        McapClock::HeaderStamp => "header.stamp（无则 log_time）",
        McapClock::LogTime => "log_time",
        McapClock::PublishTime => "publish_time（无则 log_time）",
    }
}

fn anomaly_kind_label(kind: McapAnomalyKind) -> &'static str {
    match kind {
        McapAnomalyKind::OutOfRange => "数值越界",
        McapAnomalyKind::RateSpike => "变化率突增",
        McapAnomalyKind::MessageGap => "长时间无消息",
        McapAnomalyKind::FieldStuck => "字段保持不动",
        McapAnomalyKind::PeriodJump => "周期突变",
    }
}

fn anomaly_color(kind: McapAnomalyKind) -> Color32 {
    match kind {
        McapAnomalyKind::OutOfRange | McapAnomalyKind::RateSpike => {
            theme::ink(Severity::Error.color())
        }
        McapAnomalyKind::MessageGap | McapAnomalyKind::PeriodJump => {
            theme::ink(Severity::Warn.color())
        }
        McapAnomalyKind::FieldStuck => theme::p().accent_strong,
    }
}

fn remap_correlation_center(current: &[McapEvent], center_line: Option<usize>) -> Option<usize> {
    current
        .iter()
        .position(|event| Some(event.line) == center_line)
}

fn related_event_indices(events: &[McapEvent], center: usize, window_ns: i64) -> Vec<usize> {
    let Some(center) = events.get(center) else {
        return Vec::new();
    };
    let start = center.time_ns.saturating_sub(window_ns);
    let end = center.time_ns.saturating_add(window_ns);
    events
        .iter()
        .enumerate()
        .filter(|(_, event)| start <= event.time_ns && event.time_ns < end)
        .map(|(index, _)| index)
        .collect()
}

fn visible_event_indices(
    events: &[McapEvent],
    start: i64,
    end: i64,
    lanes: usize,
    pixels: usize,
    center: Option<usize>,
) -> Vec<usize> {
    let first = events.partition_point(|event| event.time_ns < start);
    let last = events.partition_point(|event| event.time_ns < end);
    let mut visible = Vec::new();
    let mut buckets = vec![None::<usize>; lanes];
    for index in first..last {
        let lane = (events[index].topic as usize).min(lanes.saturating_sub(1));
        let bucket = (((events[index].time_ns as i128 - start as i128) * pixels as i128)
            / (end as i128 - start as i128).max(1))
        .clamp(0, pixels.saturating_sub(1) as i128) as usize;
        if buckets[lane] != Some(bucket) {
            visible.push(index);
            buckets[lane] = Some(bucket);
        }
    }
    if let Some(center) = center.filter(|index| {
        events
            .get(*index)
            .is_some_and(|event| start <= event.time_ns && event.time_ns < end)
    }) {
        if !visible.contains(&center) {
            visible.push(center);
        }
    }
    visible
}

fn nearest_event_on_lane(
    events: &[McapEvent],
    visible: &[usize],
    lane: usize,
    pos: egui::Pos2,
    lane_y: f32,
    x_for: impl Fn(i64) -> f32,
    center: Option<usize>,
) -> Option<usize> {
    let mut best = None;
    let mut best_distance = 10.0f32;
    for &index in visible {
        let event = events.get(index)?;
        if event.topic as usize != lane {
            continue;
        }
        let dx = x_for(event.time_ns) - pos.x;
        let dy = lane_y - pos.y;
        let distance = dx.hypot(dy);
        if distance < best_distance || (distance == best_distance && center == Some(index)) {
            best_distance = distance;
            best = Some(index);
        }
    }
    best
}

fn correlation_timeline(
    ui: &mut Ui,
    events: &[McapEvent],
    topics: &[String],
    state: &mut CorrelationState,
    window_ns: i64,
    clicked: &mut Option<usize>,
) {
    let lanes = topics.len().max(1);
    let height = (lanes as f32 * 34.0 + 34.0).clamp(90.0, 300.0);
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width().max(320.0), height),
        Sense::click_and_drag(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, egui::Rounding::same(7.0), theme::p().surface_high);
    let gutter = 112.0;
    let plot = Rect::from_min_max(
        pos2(rect.left() + gutter, rect.top() + 8.0),
        pos2(rect.right() - 8.0, rect.bottom() - 22.0),
    );
    if events.is_empty() || plot.width() <= 1.0 {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "没有可关联的事件",
            egui::FontId::default(),
            theme::p().dim,
        );
        return;
    }
    let first = events.first().unwrap().time_ns;
    let last = events.last().unwrap().time_ns;
    let full = (first.max(last.saturating_sub(1)), last);
    let mut view = state.view.unwrap_or(full);
    if view.0 >= view.1 {
        view = full;
    }
    if response.hovered() {
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if scroll.abs() > 0.1 {
            let span = (view.1 - view.0).max(1) as f64;
            let factor = if scroll > 0.0 { 0.82 } else { 1.22 };
            let center = view.0.saturating_add(view.1) / 2;
            let next = (span * factor) as i64;
            view = (
                center.saturating_sub(next / 2),
                center.saturating_add(next / 2),
            );
        }
    }
    if response.dragged() {
        let dx = response.drag_delta().x;
        let span = (view.1 - view.0).max(1) as f64;
        let shift = -(dx as f64 / plot.width() as f64 * span) as i64;
        view = (view.0.saturating_add(shift), view.1.saturating_add(shift));
    }
    state.view = Some(view);
    let x_for = |time: i64| {
        let ratio = (time.saturating_sub(view.0) as f64 / (view.1 - view.0).max(1) as f64) as f32;
        plot.left() + ratio * plot.width()
    };
    for lane in 0..lanes {
        let y = plot.top()
            + lane as f32 * (plot.height() / lanes as f32)
            + plot.height() / lanes as f32 / 2.0;
        painter.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            egui::Stroke::new(1.0_f32, theme::p().border),
        );
        painter.text(
            pos2(rect.left() + 6.0, y),
            egui::Align2::LEFT_CENTER,
            topics.get(lane).cloned().unwrap_or_default(),
            egui::FontId::proportional(10.0),
            theme::p().dim,
        );
    }
    let center_time = state
        .center
        .and_then(|index| events.get(index))
        .map(|event| event.time_ns);
    let visible = visible_event_indices(
        events,
        view.0,
        view.1,
        lanes,
        plot.width() as usize,
        state.center,
    );
    let window = center_time.map(|time| {
        (
            time.saturating_sub(window_ns),
            time.saturating_add(window_ns),
        )
    });
    for &index in &visible {
        let event = &events[index];
        let lane = (event.topic as usize).min(lanes.saturating_sub(1));
        let y = plot.top()
            + lane as f32 * (plot.height() / lanes as f32)
            + plot.height() / lanes as f32 / 2.0;
        let x = x_for(event.time_ns);
        let color = event_color(event.severity);
        if window.is_some_and(|(start, end)| start <= event.time_ns && event.time_ns < end) {
            painter.circle_filled(pos2(x, y), 7.0, color.gamma_multiply(0.28));
        }
        painter.circle_filled(pos2(x, y), 3.2, color);
    }
    if let Some(center_time) = center_time {
        let x = x_for(center_time);
        painter.line_segment(
            [pos2(x, plot.top()), pos2(x, plot.bottom())],
            egui::Stroke::new(1.5_f32, theme::p().accent_strong),
        );
    }
    painter.text(
        pos2(plot.left(), rect.bottom() - 12.0),
        egui::Align2::LEFT_CENTER,
        format_ts(view.0),
        egui::FontId::proportional(10.0),
        theme::p().faint,
    );
    painter.text(
        pos2(plot.right(), rect.bottom() - 12.0),
        egui::Align2::RIGHT_CENTER,
        format_ts(view.1),
        egui::FontId::proportional(10.0),
        theme::p().faint,
    );
    if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            if plot.contains(pos) {
                let lane_height = plot.height() / lanes as f32;
                let lane = (((pos.y - plot.top()) / lane_height) as usize).min(lanes - 1);
                let lane_y = plot.top() + lane as f32 * lane_height + lane_height / 2.0;
                *clicked = nearest_event_on_lane(
                    &events,
                    &visible,
                    lane,
                    pos,
                    lane_y,
                    x_for,
                    state.center,
                );
            }
        }
    }
}

fn event_color(level: Severity) -> Color32 {
    theme::ink(level.color())
}

fn first_numeric_field(topics: &[McapTopic], topic: &str) -> Option<String> {
    topics
        .iter()
        .find(|candidate| candidate.name == topic)?
        .props
        .iter()
        .find(|prop| prop.numeric)
        .map(|prop| prop.path.clone())
}

fn optional_number(text: &str, _label: &str) -> Option<Option<f64>> {
    if text.trim().is_empty() {
        return Some(None);
    }
    parse_optional_f64(text).map(Some)
}

fn optional_nonnegative_i64(text: &str, _label: &str) -> Option<Option<i64>> {
    if text.trim().is_empty() {
        return Some(None);
    }
    parse_optional_i64(text).map(Some)
}

fn parse_optional_f64(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn parse_optional_i64(text: &str) -> Option<i64> {
    text.trim().parse::<i64>().ok().filter(|value| *value >= 0)
}

fn format_duration(ns: i64) -> String {
    let ns = ns.max(0);
    if ns >= 60_000_000_000 {
        format!("{:.2} min", ns as f64 / 60_000_000_000.0)
    } else if ns >= 1_000_000_000 {
        format!("{:.3}s", ns as f64 / 1_000_000_000.0)
    } else if ns >= 1_000_000 {
        format!("{:.3}ms", ns as f64 / 1_000_000.0)
    } else {
        format!("{ns}ns")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neolog_core::{McapEvent, Severity};

    #[test]
    fn tree_charts_replace_append_and_restore_without_default_seeding() {
        let mut state = AnalysisState::default();
        let request = |doc, field: &str| crate::mcap_tree::Curves {
            doc,
            fields: vec![("/imu".into(), field.into())],
        };
        state.open_fields(request(1, "x"), false, false);
        state.open_fields(request(1, "y"), true, false);
        state.open_fields(request(1, "y"), true, false);
        assert!(!state.needs_seed);
        assert_eq!(state.selected.len(), 2);
        state.curve.view = Some((20, 40));
        state.curve.selection = Some((21, 30));
        state.curve.set_cursor(24, 7);
        let saved = state.bookmark();
        state.open_fields(request(2, "z"), true, true);
        assert_eq!(state.selected.len(), 1);
        assert_eq!(state.tab, Tab::Anomalies);
        state.restore(saved, None);
        assert_eq!(state.doc, Some(1));
        assert_eq!(state.tab, Tab::Curves);
        assert_eq!(state.selected.len(), 2);
        assert_eq!(state.curve.view, Some((20, 40)));
        assert_eq!(state.curve.selection, Some((21, 30)));
        assert_eq!(state.curve.cursor_line, Some(7));
        state.restore(None, None);
        assert!(!state.open);
    }

    fn empty_dataset(key: DatasetKey) -> Dataset {
        Dataset {
            key,
            topics: Vec::new(),
            curves_key: None,
            plot_key: None,
            series: Vec::new(),
            plot: Arc::new(Vec::new()),
            timing_key: None,
            timing: None,
            frequency_plot: Arc::new(Vec::new()),
            correlation_key: None,
            correlation_events: Vec::new(),
            clock_key: None,
            clock_points: Vec::new(),
            clock_summary: Default::default(),
            clock_plot: Arc::new(Vec::new()),
            anomalies_key: None,
            anomalies: Vec::new(),
        }
    }

    fn events() -> Vec<McapEvent> {
        vec![
            McapEvent {
                time_ns: 1_000_000_000,
                line: 0,
                topic: 0,
                severity: Severity::Info,
            },
            McapEvent {
                time_ns: 1_100_000_000,
                line: 1,
                topic: 1,
                severity: Severity::Warn,
            },
            McapEvent {
                time_ns: 1_400_000_000,
                line: 2,
                topic: 0,
                severity: Severity::Error,
            },
        ]
    }

    #[test]
    fn analysis_related_events_include_both_sides_of_window() {
        let all = events();
        let related = related_event_indices(&all, 1, 350_000_000);
        assert_eq!(related, vec![0, 1, 2]);
        assert_eq!(related_event_indices(&all, 0, 50_000_000), vec![0]);
        assert!(related_event_indices(&all, 99, 50_000_000).is_empty());
    }

    #[test]
    fn analysis_visible_events_are_half_open_and_bounded_by_pixel_buckets() {
        let all = events();
        let visible = visible_event_indices(&all, 1_000_000_000, 1_100_000_000, 2, 100, None);
        assert_eq!(visible, vec![0]);
        assert_eq!(
            visible_event_indices(&all, 1_100_000_000, 1_400_000_000, 2, 100, None),
            vec![1]
        );
        let dense: Vec<_> = (0..100)
            .map(|line| McapEvent {
                time_ns: line,
                line: line as usize,
                topic: 0,
                severity: Severity::Info,
            })
            .collect();
        assert_eq!(visible_event_indices(&dense, 0, 100, 1, 10, None).len(), 10);
        assert_eq!(
            visible_event_indices(&dense, 0, 100, 1, 10, Some(99)),
            vec![0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 99]
        );
    }

    #[test]
    fn analysis_clock_change_discards_the_previous_clock_selection() {
        let mut state = AnalysisState::default();
        state.curve.selection = Some((10, 20));
        state.curve.set_cursor(15, 3);
        state.frequency.set_cursor(15, 3);
        state.bias.set_cursor(15, 3);
        state.last_log_line = Some(LineRef::new(0, 3));
        state.correlation.center = Some(1);
        state.correlation.center_line = Some(3);

        state.set_clock(McapClock::PublishTime);

        assert_eq!(state.clock, McapClock::PublishTime);
        assert_eq!(state.curve.selection, None);
        assert!(state.curve.view.is_none());
        assert!(state.curve.cursor_ns.is_none());
        assert!(state.frequency.cursor_ns.is_none());
        assert!(state.bias.cursor_ns.is_none());
        assert_eq!(state.last_log_line, None);
        assert_eq!(state.correlation.center, None);
        assert_eq!(state.correlation.center_line, Some(3));
        assert_eq!(state.correlation.view, None);
    }

    #[test]
    fn analysis_rewrite_discards_physical_line_anchors() {
        let mut state = AnalysisState {
            doc: Some(7),
            ..AnalysisState::default()
        };
        state.curve.set_cursor(15, 3);
        state.frequency.set_cursor(15, 3);
        state.bias.set_cursor(15, 3);
        state.curve.selection = Some((10, 20));
        state.last_log_line = Some(LineRef::new(7, 3));
        state.correlation.center = Some(1);
        state.correlation.center_line = Some(3);

        state.invalidate_doc_anchors(8);
        assert_eq!(state.last_log_line, Some(LineRef::new(7, 3)));
        state.invalidate_doc_anchors(7);

        assert_eq!(state.last_log_line, None);
        assert!(state.curve.cursor_ns.is_none());
        assert!(state.frequency.cursor_ns.is_none());
        assert!(state.bias.cursor_ns.is_none());
        assert_eq!(state.curve.selection, None);
        assert_eq!(state.correlation.center, None);
        assert_eq!(state.correlation.center_line, None);
    }

    #[test]
    fn analysis_correlation_click_stays_on_the_clicked_lane() {
        let all = vec![
            McapEvent {
                time_ns: 1,
                line: 0,
                topic: 0,
                severity: Severity::Info,
            },
            McapEvent {
                time_ns: 1,
                line: 1,
                topic: 1,
                severity: Severity::Warn,
            },
        ];
        let visible = vec![0, 1];
        assert_eq!(
            nearest_event_on_lane(&all, &visible, 1, pos2(50.0, 70.0), 70.0, |_| 50.0, None,),
            Some(1)
        );
        assert_eq!(
            nearest_event_on_lane(&all[1..], &[0], 0, pos2(50.0, 36.0), 36.0, |_| 50.0, None,),
            None
        );
    }

    #[test]
    fn analysis_correlation_center_wins_a_same_position_click() {
        let mut all = events();
        all[1].time_ns = all[0].time_ns;
        all[1].topic = all[0].topic;
        let visible = visible_event_indices(&all, 1_000_000_000, 1_100_000_000, 2, 100, Some(1));
        assert_eq!(visible, vec![0, 1]);
        assert_eq!(
            nearest_event_on_lane(&all, &visible, 0, pos2(50.0, 36.0), 36.0, |_| 50.0, Some(1),),
            Some(1)
        );
    }

    #[test]
    fn analysis_anomaly_rules_reject_invalid_thresholds() {
        let mut state = AnalysisState::default();
        state.rule_min = "5".into();
        state.rule_max = "4".into();
        assert!(state.anomaly_rules().is_none());
        state.rule_min.clear();
        state.rule_max.clear();
        state.rule_rate = "-1".into();
        assert!(state.anomaly_rules().is_none());
        state.rule_rate.clear();
        state.rule_factor = "0.5".into();
        assert!(state.anomaly_rules().is_none());
        state.rule_factor = "3".into();
        state.rule_gap_ms = "-1".into();
        assert!(state.anomaly_rules().is_none());
    }

    #[test]
    fn analysis_plot_refreshes_after_anomaly_selection_changes() {
        let dataset = DatasetKey {
            doc: 0,
            generation: 1,
        };
        let mut state = AnalysisState::default();
        state.data = Some(empty_dataset(dataset));
        state.tab = Tab::Anomalies;
        state.data.as_mut().unwrap().series = vec![McapSeries {
            topic: "/new".into(),
            field: "value".into(),
            clock: McapClock::LogTime,
            points: vec![neolog_core::McapPoint {
                time_ns: 2,
                value: 4.0,
                line: 7,
            }],
        }];
        let key = CurvesKey {
            dataset,
            clock: McapClock::LogTime,
            selected: vec![SeriesKey {
                topic: "/new".into(),
                field: "value".into(),
            }],
        };
        state.refresh_plot(key.clone());
        let data = state.data.as_ref().unwrap();
        assert_eq!(data.plot.len(), 1);
        assert_eq!(data.plot[0].name, "/new · value");
        assert_eq!(data.plot[0].points[0].line, 7);
        assert_eq!(data.plot_key, Some(key));
    }

    #[test]
    fn analysis_page_keys_ignore_unrelated_rule_changes() {
        let dataset = DatasetKey {
            doc: 0,
            generation: 1,
        };
        let mut state = AnalysisState::default();
        let curves = state.curves_key(dataset);
        let timing = TimingKey {
            dataset,
            clock: state.clock,
            topic: state.timing_topic.clone(),
            late_factor: state.late_factor.clone(),
        };
        state.rule_min = "10".into();
        assert_eq!(state.curves_key(dataset), curves);
        assert_eq!(timing.late_factor, "2.0");
    }

    #[test]
    fn analysis_related_events_exclude_the_positive_window_endpoint() {
        let all = events();
        assert_eq!(related_event_indices(&all, 1, 300_000_000), vec![0, 1]);
        assert_eq!(related_event_indices(&all, 2, 300_000_000), vec![1, 2]);
    }

    #[test]
    fn analysis_topic_switch_uses_only_the_new_topics_numeric_fields() {
        let topics = vec![
            neolog_core::McapTopic {
                name: "/old".into(),
                schema: String::new(),
                log_like: false,
                count: 0,
                first_ns: 0,
                last_ns: 0,
                max_gap_ns: 0,
                props: vec![neolog_core::McapProp {
                    path: "old.value".into(),
                    numeric: true,
                    last: String::new(),
                    min: None,
                    max: None,
                    changes: 0,
                    count: 0,
                }],
            },
            neolog_core::McapTopic {
                name: "/new".into(),
                schema: String::new(),
                log_like: false,
                count: 0,
                first_ns: 0,
                last_ns: 0,
                max_gap_ns: 0,
                props: vec![
                    neolog_core::McapProp {
                        path: "label".into(),
                        numeric: false,
                        last: String::new(),
                        min: None,
                        max: None,
                        changes: 0,
                        count: 0,
                    },
                    neolog_core::McapProp {
                        path: "new.value".into(),
                        numeric: true,
                        last: String::new(),
                        min: None,
                        max: None,
                        changes: 0,
                        count: 0,
                    },
                ],
            },
        ];
        assert_eq!(
            first_numeric_field(&topics, "/new").as_deref(),
            Some("new.value")
        );
        assert_eq!(first_numeric_field(&topics, "/missing"), None);
    }

    #[test]
    fn analysis_correlation_center_tracks_the_physical_event_across_rebuilds() {
        let before = events();
        let after = vec![before[2], before[0]];
        assert_eq!(remap_correlation_center(&after, Some(1)), None);
        assert_eq!(remap_correlation_center(&after, Some(2)), Some(0));
        assert_eq!(remap_correlation_center(&after, Some(0)), Some(1));
        assert_eq!(remap_correlation_center(&after, None), None);
    }

    #[test]
    fn analysis_optional_numbers_reject_invalid_and_non_finite_values() {
        assert_eq!(parse_optional_f64(""), None);
        assert_eq!(parse_optional_f64(" 2.5 "), Some(2.5));
        assert_eq!(parse_optional_f64("NaN"), None);
        assert_eq!(parse_optional_i64("25"), Some(25));
        assert_eq!(parse_optional_i64("-1"), None);
    }

    #[test]
    fn analysis_duration_formats_nanoseconds_without_scientific_notation() {
        assert_eq!(format_duration(1_500_000_000), "1.500s");
        assert_eq!(format_duration(250_000_000), "250.000ms");
        assert_eq!(format_duration(999), "999ns");
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    #[test]
    fn docked_pages_keep_log_space_and_restore_state() {
        let s = crate::test_bag::session("panels");
        let ctx = egui::Context::default();
        let mut state = AnalysisState::default();
        state.open_for(0);
        for mode in [Dock::Bottom, Dock::Right, Dock::Float] {
            state.layout.mode = mode;
            for tab in [
                Tab::Curves,
                Tab::Clock,
                Tab::Frequency,
                Tab::Anomalies,
                Tab::Correlation,
            ] {
                state.tab = tab;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(960., 600.),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    state.show(ctx, &s, Some(LineRef::new(0, 1)));
                    let space = ctx.available_rect();
                    assert!(space.width() >= 470. && space.height() >= 250., "{space:?}");
                });
                assert!(state.is_open());
            }
            state.expanded = true;
            let _ = ctx.run(Default::default(), |ctx| {
                state.show(ctx, &s, None);
            });
            state.reveal_log();
            assert_eq!(state.is_open(), mode != Dock::Float);
            state.open_for(0);
        }
        let layout: PanelLayout =
            serde_json::from_str(&serde_json::to_string(&state.layout).unwrap()).unwrap();
        assert!(layout == state.layout);
    }
}
