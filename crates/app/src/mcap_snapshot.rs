//! MCAP message inspector. Only the active selection is decoded. Charts are
//! built on demand, and never share row numbers with filtered log views.
mod desk;
mod memo;
use desk::*;
mod model;
use memo::Pages;
mod state;
mod tools;
use self::tools::*;
pub(crate) use tools::HistoryExport;
mod ui;
use crate::{chart, jobs::Job, mcap_tree::Item, theme};
use eframe::egui;
use model::*;
use neolog_core::{mcap::McapBag, DocId, LineRef, McapClock, Session};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Clone, Copy)]
#[serde(default)]
pub struct Layout {
    left: f32,
    tree: f32,
    height: f32,
    hide_time: bool,
    hide_tree: bool,
    overview: bool,
}
#[derive(Default)]
pub struct Workspace {
    pub layout: Layout,
    messages: HashSet<DocId>,
    structure: Option<u64>,
    pub restored: std::collections::BTreeMap<std::path::PathBuf, Value>,
    panels: HashMap<DocId, Panel>,
}
#[derive(Default)]
pub struct Outcome {
    pub definition: Option<usize>,
    pub diagnose: bool,
    pub line: Option<usize>,
    pub bookmark: Option<usize>,
    pub query: Option<String>,
    pub export: Option<HistoryExport>,
    pub favorites_changed: bool,
    pub save: bool,
    pub checkpoint: bool,
    pub messages: bool,
}
#[derive(Default, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
enum Mode {
    #[default]
    All,
    Changes,
    Alarms,
    Bookmarks,
}
#[derive(Default, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
enum Sort {
    #[default]
    Name,
    Value,
    Delta,
}

#[derive(Default)]
struct Cache<K, T> {
    key: Option<K>,
    job: Option<Job<T>>,
    data: Option<Arc<T>>,
    error: Option<String>,
}
impl<K: PartialEq, T: Send + 'static> Cache<K, T> {
    fn get(&mut self, ui: &egui::Ui, key: K, start: impl FnOnce() -> Job<T>) -> Option<Arc<T>> {
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key);
            self.data = None;
            self.error = None;
            self.job = Some(start());
        }
        if let Some(result) = self.job.as_ref().and_then(|j| j.poll(ui.ctx())) {
            self.job = None;
            match result {
                Ok(v) => self.data = Some(Arc::new(v)),
                Err(e) => self.error = Some(e),
            }
        }
        self.data.clone()
    }
    fn status(&self, ui: &mut egui::Ui, text: &str) {
        if let Some(j) = &self.job {
            ui.weak(j.label(text));
        }
        if let Some(e) = &self.error {
            ui.label(e);
        }
    }
}
type DetailSeries = ((i64, i64), Arc<Vec<chart::PlotSeries>>);
#[derive(Default)]
struct Data {
    visuals: ui::visual::Runtime,
    desk: DeskCache,
    copy: Option<Job<Result<String, String>>>,
    copy_error: Option<String>,
    definition_revision: u64,
    index: Cache<(u64, McapClock, u64), Index>,
    snapshot: Cache<SnapshotKey, Snapshot>,
    history: Cache<Vec<Field>, Arc<History>>,
    preview: Arc<std::sync::Mutex<Option<Arc<History>>>>,
    detail: Option<DetailSeries>,
    moved: Option<(u32, f64)>,
    alarms: Cache<(u64, u64), Vec<u32>>,
    page: Cache<(Field, usize), Vec<Reading>>,
    focus_table: Option<u32>,
    ticks: Option<Ticks>,
    bookmarks: Cache<u64, Vec<u32>>,
    chart: chart::ChartState,
    table: Option<TableOrder>,
    cursor: Option<u32>,
}
#[derive(Default)]
struct TableOrder {
    search: String,
    changed_only: bool,
    sort: Sort,
    reverse: bool,
    rows: Arc<Vec<ui::AttrRow>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Panel {
    visuals: ui::visual::Options,
    desk: Desk,
    clock: McapClock,
    #[serde(skip)]
    data: Data,
    anchors: [Option<Anchor>; 2],
    hold: bool,
    list: bool,
    #[serde(skip)]
    picker: String,
    #[serde(skip)]
    rule: Option<Field>,
    #[serde(skip)]
    zoom: Option<(i64, i64)>,
    pages: Pages,
    tree_mode: bool,
    folded: HashSet<String>,
    node: String,
    row: u32,
    line: Option<usize>,
    align: Align,
    mode: Mode,
    #[serde(skip)]
    reveal: bool,
    tree_search: String,
    collapsed: HashSet<String>,
    favorites_only: bool,
    search: String,
    changed_only: bool,
    pinned: HashSet<Field>,
    sort: Sort,
    reverse: bool,
    fields: Vec<Field>,
    #[serde(skip)]
    last_click: Option<Field>,
    #[serde(skip)]
    carry: Option<String>,
    #[serde(with = "state::rules")]
    limits: Limits,
    #[serde(skip)]
    revision: u64,
    gap_ms: u64,
    stale_ms: u64,
    mini: bool,
    max: bool,
    normalize: bool,
}
struct Frame<'a> {
    ix: &'a Index,
    b: &'a McapBag,
    s: &'a Session,
    id: DocId,
    snap: Option<&'a Snapshot>,
    hist: Option<&'a History>,
    filtered: Option<&'a [u32]>,
}
impl Workspace {
    pub fn reveal_node(&mut self, doc: DocId, node: &str) {
        self.enable(doc, true);
        if let Some(p) = self.panels.get_mut(&doc) {
            p.node = node.into();
            p.mode = Mode::All;
            p.anchors = [None, None];
            p.reveal = true;
            p.max = false;
        }
    }
    pub fn new(json: Option<&str>) -> Self {
        Self {
            layout: json
                .and_then(|v| serde_json::from_str(v).ok())
                .unwrap_or_default(),
            ..Default::default()
        }
    }
    pub fn retain(&mut self, s: &Session) {
        if self.structure.replace(s.structure_rev()) == Some(s.structure_rev()) {
            return;
        }
        // Session retains bag documents for its history views even after closing
        // the file tab. Only open roots need a timeline and chart cache.
        let open: HashSet<DocId> = s
            .roots()
            .iter()
            .filter_map(|&root| {
                if let neolog_core::Base::Doc(id) = s.view(root)?.base {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        let live = |id: &DocId| open.contains(id) && s.doc(*id).and_then(|d| d.bag()).is_some();
        self.panels.retain(|id, _| live(id));
        self.messages.retain(live);
    }
    pub fn enabled(&self, id: DocId) -> bool {
        !self.messages.contains(&id)
    }
    pub fn enable(&mut self, id: DocId, on: bool) {
        if on {
            self.messages.remove(&id);
        } else {
            self.messages.insert(id);
        }
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        s: &Session,
        id: DocId,
        line: Option<usize>,
        favorites: &mut Vec<Item>,
    ) -> Outcome {
        let mut out = Outcome::default();
        let panel = self.panels.entry(id).or_insert_with(|| Panel {
            gap_ms: 1000,
            stale_ms: 1000,
            normalize: true,
            ..Default::default()
        });
        let old = self.layout;
        ui.push_id(("snapshot", id), |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4., 2.);
            ui.spacing_mut().button_padding.x = 4.;
            panel.show(ui, (s, id), line, favorites, &mut self.layout, &mut out);
        });
        out.save |= old.hide_tree != self.layout.hide_tree
            || old.hide_time != self.layout.hide_time
            || old.overview != self.layout.overview;
        out
    }
}
impl Panel {
    fn show(
        &mut self,
        ui: &mut egui::Ui,
        (s, id): (&Session, DocId),
        line: Option<usize>,
        favorites: &mut Vec<Item>,
        layout: &mut Layout,
        out: &mut Outcome,
    ) {
        let doc = s.doc(id).unwrap();
        let b = doc.bag().unwrap();
        let clock = self.clock;
        let key = (
            b.generation(),
            clock,
            if clock == McapClock::HeaderStamp {
                b.definition_revision()
            } else {
                0
            },
        );
        if self.data.index.key != Some(key) {
            self.zoom = if self.data.index.key.is_some_and(|k| k.1 != clock) {
                None
            } else {
                self.data.chart.view.or(self.zoom)
            };
            self.data = Data::default();
            self.reveal = true;
        }
        let revision = b.definition_revision();
        if self.data.definition_revision != revision {
            self.zoom = self.data.chart.view.or(self.zoom);
            self.data = Data {
                definition_revision: revision,
                index: std::mem::take(&mut self.data.index),
                ..Default::default()
            };
        }
        if let Some(done) = self.data.copy.as_ref().and_then(|j| j.poll(ui.ctx())) {
            self.data.copy = None;
            match done.and_then(|r| r) {
                Ok(text) => ui.ctx().copy_text(text),
                Err(e) => self.data.copy_error = Some(e),
            }
        }
        let Some(ix) = self.data.index.get(ui, key, || {
            let doc = doc.clone();
            Job::start(move |ctl| Index::with_clock(doc.bag().unwrap(), clock, &ctl))
        }) else {
            self.data.index.status(ui, "正在整理时间轴");
            if clock != McapClock::LogTime && ui.button("返回录制时间").clicked() {
                self.clock = McapClock::LogTime;
                out.save = true;
            }
            return;
        };
        if ix.all.is_empty() {
            ui.label("没有可查看的消息");
            out.messages = ui.button("查看原始记录").clicked();
            return;
        }
        if let Some(r) = line.or(self.line).and_then(|l| ix.row(b, l)) {
            if self.row != r {
                self.row = r;
                self.reveal = true;
                self.mode = Mode::All;
            }
        }
        self.row = self.row.min((ix.all.len() - 1) as u32);
        if !ix.nodes.contains_key(&self.node) {
            self.node = ix.streams[ix.owner[self.row as usize] as usize]
                .node
                .clone();
        }
        self.fields.retain(|f| ix.stream(f).is_some());
        if self.fields.is_empty() && self.carry.is_none() && self.mode == Mode::Changes && self.hold
        {
            self.mode = Mode::All;
            self.hold = false;
        }
        self.anchors.iter_mut().for_each(|a| {
            if a.is_some_and(|v| v.row(&ix, b).is_none()) {
                *a = None;
            }
        });
        let pair = self.pair(&ix, b);
        let now = ui.input(|i| i.time);
        if self.data.moved.is_none_or(|(r, _)| r != self.row) {
            self.data.moved = Some((self.row, now));
        }
        let fast = ui.input(|i| i.pointer.primary_down())
            && self.data.moved.is_some_and(|(_, t)| now - t < 0.10);
        if fast {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(105));
        }
        let key = SnapshotKey {
            folded: self.tree_mode && self.search.is_empty() && !self.changed_only,
            fast,
            node: self.node.clone(),
            row: pair.map_or(self.row, |(_, b)| b),
            baseline: pair.map(|(a, _)| a),
            mode: self.align,
            revision: self.revision,
        };
        if self.data.snapshot.key.as_ref() != Some(&key) {
            self.data.table = None;
        }
        let snap = self.data.snapshot.get(ui, key.clone(), || {
            let (doc, ix, pins, limits) = (
                doc.clone(),
                ix.clone(),
                self.pinned.clone(),
                self.limits.clone(),
            );
            let mut pages = self.pages.clone();
            if self.tree_mode
                && self.search.is_empty()
                && !self.changed_only
                && self.pinned.is_empty()
                && self.limits.is_empty()
            {
                for path in &self.folded {
                    pages.insert(path.clone(), usize::MAX);
                }
            }
            Job::start(move |ctl| {
                Snapshot::paged(
                    &ix,
                    doc.bag().unwrap(),
                    Inspection {
                        node: &key.node,
                        row: key.row,
                        mode: key.mode,
                        baseline: key.baseline,
                        limits: &limits,
                        pins: &pins,
                    },
                    &ctl,
                    &pages,
                    fast,
                )
            })
        });
        if let Some(snap) = &snap {
            if let Some(name) = self.carry.take() {
                if let Some(cell) = snap
                    .cells
                    .iter()
                    .find(|c| c.field.node == self.node && c.field.name == name)
                {
                    self.fields = vec![cell.field.clone()];
                }
            }
        }
        let hist = if self.fields.is_empty() {
            self.data.history = Cache::default();
            self.data.preview = Default::default();
            self.data.detail = None;
            self.data.page = Cache::default();
            self.data.chart = Default::default();
            self.max = false;
            None
        } else {
            if self.data.history.key.as_ref() != Some(&self.fields) {
                self.data.page = Default::default();
                self.data.preview = Default::default();
                self.data.detail = None;
                let view = self.zoom.take().or(self.data.chart.view);
                self.data.chart = Default::default();
                self.data.chart.view = view.filter(|&(a, bound)| {
                    bound >= ix.time(b, 0) && a <= ix.time(b, ix.all.len() as u32 - 1)
                });
                self.data.cursor = Some(self.row);
                self.data.focus_table = None;
            }
            self.data.history.get(ui, self.fields.clone(), || {
                let p = theme::p();
                let colors = [
                    p.accent_strong,
                    p.bookmark,
                    p.ok,
                    egui::Color32::from_rgb(174, 122, 236),
                    egui::Color32::from_rgb(46, 176, 190),
                ];
                let fields: Vec<_> = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (f.clone(), colors[i % colors.len()]))
                    .collect();
                let (doc, ix) = (doc.clone(), ix.clone());
                let preview = (self.row, self.data.preview.clone());
                Job::start(move |ctl| {
                    History::progress(&ix, doc.bag().unwrap(), &fields, &ctl, Some(preview))
                })
            })
        };
        let hist = if let Some(h) = hist {
            if self.data.preview.lock().unwrap().take().is_some() {
                self.data.detail = None;
            }
            Some((*h).clone())
        } else {
            self.data.preview.lock().unwrap().clone()
        };
        let marks = if layout.overview || self.mode == Mode::Bookmarks {
            self.data.bookmarks.get(ui, s.bookmark_rev(), || {
                let (doc, ix, marks) = (doc.clone(), ix.clone(), s.bookmark_list(id));
                Job::start(move |_| {
                    let mut v: Vec<_> = marks
                        .into_iter()
                        .filter_map(|l| ix.row(doc.bag().unwrap(), l as usize))
                        .collect();
                    v.sort_unstable();
                    v
                })
            })
        } else {
            None
        };
        if !layout.overview {
            self.data.ticks = None;
        }
        if self.limits.is_empty() && !layout.overview && self.mode != Mode::Alarms {
            self.data.alarms = Cache::default();
        }
        let alarms = if layout.overview || self.mode == Mode::Alarms || !self.limits.is_empty() {
            self.data.alarms.get(ui, (self.gap_ms, self.revision), || {
                let (doc, ix, gap, limits) =
                    (doc.clone(), ix.clone(), self.gap_ms, self.limits.clone());
                Job::start(move |ctl| alarms(&ix, doc.bag().unwrap(), gap, &limits, &ctl))
            })
        } else {
            None
        };
        let filtered = match self.mode {
            Mode::Bookmarks => marks,
            Mode::Alarms => alarms,
            _ => None,
        };
        let f = Frame {
            ix: &ix,
            b,
            s,
            id,
            snap: snap.as_deref(),
            hist: hist.as_deref(),
            filtered: filtered.as_deref().map(Vec::as_slice),
        };
        let selected = self.row;
        self.paint(ui, &f, favorites, layout, out);
        self.workbench(ui, &f, ix.clone(), layout, out);
        self.visual_windows(ui, &f, ix.clone());
        if selected != self.row
            || self.data.history.key.as_deref().unwrap_or_default() != self.fields
            || self.data.snapshot.key.as_ref().is_some_and(|k| {
                k.node != self.node
                    || k.mode != self.align
                    || k.revision != self.revision
                    || k.baseline != self.pair(&ix, b).map(|v| v.0)
            })
        {
            ui.ctx().request_repaint();
        }
        self.line = Some(ix.all[self.row as usize] as usize);
        out.line = self.line;
    }
}

#[cfg(all(test, feature = "mcap-bench"))]
mod perf;
#[cfg(test)]
mod tests;
