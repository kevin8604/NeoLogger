use crate::ordinary::{ContextRows, Preferences, Ruler};
use chrono::{DateTime, Utc};
use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, FontFamily, FontId, Galley, Rect, Sense, Stroke, TextFormat,
};
use neolog_core::matcher::SearchMatcher;
use neolog_core::plugin::ColumnCell;
use neolog_core::style::{RowStyle, StyledSpan, TextStyle};
use neolog_core::text::word_at_char;
use neolog_core::{LineRef, Session, Severity, ViewId};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme;

pub const FONT_SIZE: f32 = 13.5;

#[derive(Clone, Copy, Debug)]
pub enum Scroll {
    End,
    Offset(f32),
    Row(usize),
}

// egui computes the visible row range before it clamps the offset. Resolve
// End against the active layout, never via a sentinel pixel coordinate.
fn scroll_area(
    ui: &egui::Ui,
    area: egui::ScrollArea,
    request: Option<Scroll>,
    content_height: f32,
    row_offset: impl FnOnce(usize) -> f32,
) -> egui::ScrollArea {
    let area = area.auto_shrink([false, false]);
    let Some(request) = request else { return area };
    let end = (content_height - ui.available_height()).max(0.);
    let offset = match request {
        Scroll::End => end,
        Scroll::Offset(y) => y,
        Scroll::Row(i) => row_offset(i),
    };
    area.vertical_scroll_offset(offset.max(0.).min(end))
}

pub struct Options<'a> {
    pub result_links: bool,
    pub prefs: &'a mut Preferences,
    pub selected: Option<LineRef>,
    pub scroll: Option<Scroll>,
    pub selection: Option<Selection>,
    pub wrap: bool,
    pub fold: bool,
    pub columns: bool,
    pub font_size: f32,
    pub find: Option<&'a SearchMatcher>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor_row: usize,
    pub anchor_byte: usize,
    pub focus_row: usize,
    pub focus_byte: usize,
}

impl Selection {
    pub fn new(row: usize, byte: usize) -> Self {
        Self {
            anchor_row: row,
            anchor_byte: byte,
            focus_row: row,
            focus_byte: byte,
        }
    }

    pub fn bounds(&self) -> ((usize, usize), (usize, usize)) {
        let anchor = (self.anchor_row, self.anchor_byte);
        let focus = (self.focus_row, self.focus_byte);
        if anchor <= focus {
            (anchor, focus)
        } else {
            (focus, anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor_row == self.focus_row && self.anchor_byte == self.focus_byte
    }

    /// Selected byte range inside `row`, if the row is part of the selection.
    pub fn row_range(&self, row: usize) -> Option<(usize, usize)> {
        let ((start_row, start_byte), (end_row, end_byte)) = self.bounds();
        if row < start_row || row > end_row {
            return None;
        }
        let from = if row == start_row { start_byte } else { 0 };
        let to = if row == end_row { end_byte } else { usize::MAX };
        (from < to).then_some((from, to))
    }
}

/// Whole-line selection between two rows. `usize::MAX` marks "to end of line",
/// so the anchor can sit below the focus when the drag goes upwards.
fn line_selection(anchor_row: usize, row: usize) -> Selection {
    let (anchor_byte, focus_byte) = if row >= anchor_row {
        (0, usize::MAX)
    } else {
        (usize::MAX, 0)
    };
    Selection {
        anchor_row,
        anchor_byte,
        focus_row: row,
        focus_byte,
    }
}

/// Whether the current drag gesture grabbed text or whole lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragMode {
    Text,
    Lines,
}

fn drag_key(ui: &egui::Ui) -> egui::Id {
    ui.id().with("log-drag-mode")
}

fn begin_drag(ui: &egui::Ui, mode: DragMode) {
    ui.data_mut(|data| data.insert_temp(drag_key(ui), mode));
}

/// Cached drag mode survives across rows and frames; cleared on release.
fn active_drag(ui: &egui::Ui) -> Option<DragMode> {
    if ui.input(|input| input.pointer.any_released()) {
        ui.data_mut(|data| data.remove::<DragMode>(drag_key(ui)));
        return None;
    }
    if !ui.input(|input| input.pointer.primary_down()) {
        return None;
    }
    ui.data(|data| data.get_temp::<DragMode>(drag_key(ui)))
}

/// Drags are owned by the row where they started, so each row checks the global
/// pointer and extends the selection once the pointer enters its rect.
fn extend_drag(
    ui: &egui::Ui,
    rect: Rect,
    idx: usize,
    out: &mut Response,
    byte_at: impl Fn(egui::Pos2) -> usize,
) {
    let Some(mode) = active_drag(ui) else {
        return;
    };
    let Some(selection) = out.selection else {
        return;
    };
    let Some(pointer) = ui.input(|input| input.pointer.interact_pos()) else {
        return;
    };
    if pointer.y < rect.top() || pointer.y >= rect.bottom() {
        return;
    }
    out.selection = Some(match mode {
        DragMode::Lines => line_selection(selection.anchor_row, idx),
        DragMode::Text => Selection {
            focus_row: idx,
            focus_byte: byte_at(pointer),
            ..selection
        },
    });
}

/// Scrolls while a selection drag hovers the viewport edges, so ranges longer
/// than the screen can be selected without releasing the button.
fn auto_scroll_drag(ui: &egui::Ui, out: &Response) {
    if out.selection.is_none() || !ui.input(|input| input.pointer.primary_down()) {
        return;
    }
    if ui
        .data(|data| data.get_temp::<DragMode>(drag_key(ui)))
        .is_none()
    {
        return;
    }
    let Some(pointer) = ui.input(|input| input.pointer.interact_pos()) else {
        return;
    };
    const EDGE: f32 = 24.0;
    const SPEED: f32 = 14.0;
    let viewport = ui.clip_rect();
    let dy = if pointer.y < viewport.top() + EDGE {
        ((viewport.top() + EDGE - pointer.y) / EDGE).min(1.0) * SPEED
    } else if pointer.y > viewport.bottom() - EDGE {
        -((pointer.y - (viewport.bottom() - EDGE)) / EDGE).min(1.0) * SPEED
    } else {
        0.0
    };
    if dy != 0.0 {
        ui.scroll_with_delta(vec2(0.0, dy));
    }
}

#[derive(Default)]
pub struct Response {
    pub selected: Option<LineRef>,
    pub toggle_bookmark: Option<LineRef>,
    pub highlight: Option<(LineRef, String)>,
    pub selection: Option<Selection>,
    /// Start row of a folded group that was clicked.
    pub toggle_fold: Option<usize>,
    /// Action picked from a row's context menu.
    pub action: Option<RowAction>,
    pub scroll_offset: f32,
    pub top_row: usize,
    pub bottom_row: usize,
    pub viewport_height: f32,
    pub bottom: bool,
    pub retry_end: bool,
    pub filtered: bool,
    search_result: bool,
    numbers: bool,
    delta: bool,
}

/// Row commands offered by the log context menu. The view only describes the
/// intent; the app owns clipboard, filters and highlight rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    Case(crate::app::cases::Tool, LineRef),
    Calibrate(LineRef),
    Note(LineRef),
    Anchor(LineRef, usize),
    Measure,
    ClearAnchors,
    Color(LineRef, String),
    CopyLine(LineRef),
    Context(LineRef, usize, usize),
    ClearContext,
    Original(LineRef),
    Jump(usize),
    Append(String, crate::query_bar::Join),
    CopyText(String),
    InspectPayload(LineRef),
    Details(LineRef),
    ToggleBookmark(LineRef),
    Highlight {
        line: LineRef,
        word: String,
        row_bg: bool,
    },
    FilterWord(String),
    FilterLevel(Severity),
    FilterModule(String),
    ExcludeWord(String),
    ExcludeLevel(Severity),
    ExcludeModule(String),
    Correlate {
        key: String,
        value: String,
    },
    /// Choose a time window, clock and source scope.
    TimeWindow(LineRef),
    GlobalSearch(String),
    ToggleFold(usize),
}

/// Prefix layout for soft wrap: visual line counts per logical row. Rebuilt only
/// when the view, session revision or wrap width changes.
#[derive(Default)]
pub struct WrapCache {
    pending: Option<(
        (ViewId, u64, usize, bool),
        crate::jobs::Job<(Vec<u32>, Vec<u64>)>,
    )>,
    cancelled: Option<(ViewId, u64, usize, bool)>,
    generation: Option<u64>,
    key: Option<(ViewId, u64, usize, bool)>,
    counts: Vec<u32>,
    prefix: Vec<u64>,
}

impl WrapCache {
    fn ready(
        &mut self,
        ui: &mut egui::Ui,
        s: &Session,
        v: ViewId,
        cols: usize,
        context: &ContextRows,
        message: bool,
    ) -> bool {
        let key = (v, context.generation, cols, message);
        if self.key == Some(key) {
            self.pending = None;
            return true;
        }
        if self.cancelled == Some(key) {
            return false;
        }
        let len = context.len(s, v);
        if self
            .key
            .is_some_and(|(id, _, c, m)| id == v && c == cols && m == message)
            && self
                .generation
                .is_some_and(|old| s.appended_after(v) == Some((old, self.counts.len())))
            && len == s.visible_len(v)
            && len.saturating_sub(self.counts.len()) < 4096
        {
            self.extend(s, v, cols, context, message);
            self.key = Some(key);
        } else if len < crate::jobs::LARGE {
            self.pending = None;
            self.ensure(s, v, cols, context, message);
        } else {
            if self.pending.as_ref().is_none_or(|(k, _)| *k != key) {
                let mut snapshot = s.clone();
                let cx = context.clone();
                self.pending = Some((
                    key,
                    crate::jobs::Job::start(move |token| {
                        snapshot.set_scan_control(Some(token));
                        let mut cache = WrapCache::default();
                        cache.ensure(&snapshot, v, cols, &cx, message);
                        (cache.counts, cache.prefix)
                    }),
                ));
            }
            match self.pending.as_ref().unwrap().1.poll(ui.ctx()) {
                Some(Ok((counts, prefix))) => {
                    self.pending = None;
                    self.counts = counts;
                    self.prefix = prefix;
                    self.key = Some(key);
                }
                res => {
                    if res.is_some() || ui.small_button("正在计算换行 · 取消").clicked() {
                        self.pending = None;
                        self.cancelled = Some(key);
                    }
                    return false;
                }
            }
        }
        self.generation = Some(s.rows_rev(v));
        true
    }
    fn ensure(
        &mut self,
        session: &Session,
        view: ViewId,
        cols: usize,
        context: &ContextRows,
        message: bool,
    ) {
        let key = (view, context.generation, cols, message);
        let rows = context.len(session, view);
        if self.key == Some(key) && self.prefix.len() == rows + 1 {
            return;
        }
        self.counts.clear();
        self.counts.reserve(rows);
        self.prefix.clear();
        self.prefix.reserve(rows + 1);
        self.prefix.push(0);
        self.extend(session, view, cols, context, message);
        self.key = Some(key);
    }

    fn extend(
        &mut self,
        session: &Session,
        view: ViewId,
        cols: usize,
        context: &ContextRows,
        message: bool,
    ) {
        for idx in self.counts.len()..context.len(session, view) {
            if idx % 1024 == 0 && session.scan_cancelled() {
                break;
            }
            let count = context
                .line(session, view, idx)
                .map(|lr| {
                    let text = session.line_text(lr);
                    if message {
                        if let Some(c) = session.plugin_for(lr.doc).columns(&text) {
                            return wrap_count(&c.message.text, cols);
                        }
                    }
                    wrap_count(&text, cols)
                })
                .unwrap_or(1);
            self.counts.push(count as u32);
            let total = self.prefix.last().copied().unwrap_or(0) + count as u64;
            self.prefix.push(total);
        }
    }

    fn visual_offset(&self, row: usize, row_h: f32) -> f32 {
        self.prefix.get(row).copied().unwrap_or(0) as f32 * row_h
    }

    fn total_visual(&self) -> u64 {
        self.prefix.last().copied().unwrap_or(0)
    }

    fn row_at_visual(&self, visual: u64) -> usize {
        self.prefix
            .partition_point(|&start| start <= visual)
            .saturating_sub(1)
    }

    fn count(&self, row: usize) -> usize {
        self.counts.get(row).copied().unwrap_or(1) as usize
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FoldBadge {
    pub stack: bool,
    pub group: usize,
    pub len: usize,
    pub expanded: bool,
}

#[derive(Clone, Copy)]
struct FoldGroup {
    visual: usize,
    stack: bool,
    start: usize,
    len: usize,
}

#[derive(Clone, Copy)]
struct FoldEntry {
    stack: bool,
    row: usize,
    group: usize,
    len: usize,
    expanded: bool,
}

/// Consecutive rows whose text normalizes to the same template are folded into
/// one row with a `×N` badge. Only rebuilt when the view or its rows change.
#[derive(Default)]
pub struct FoldCache {
    pending: Option<((ViewId, u64, [bool; 3]), crate::jobs::Job<Vec<FoldGroup>>)>,
    cancelled: Option<(ViewId, u64, [bool; 3])>,
    pub context: ContextRows,
    ruler: Ruler,
    key: Option<(ViewId, u64, [bool; 3])>,
    groups: Vec<FoldGroup>,
    count: usize,
    total: usize,
    expand_next: Option<bool>,
    expanded: BTreeSet<usize>,
}

impl FoldCache {
    fn ready(&mut self, ui: &mut egui::Ui, s: &Session, v: ViewId, p: &Preferences) -> bool {
        let key = (
            v,
            self.context.generation,
            [p.stacks, p.repeats, p.templates],
        );
        if self.key == Some(key) || self.context.len(s, v) < crate::jobs::LARGE {
            self.pending = None;
            self.ensure(s, v, p);
            return true;
        }
        if self.cancelled == Some(key) {
            return false;
        }
        if self.pending.as_ref().is_none_or(|(k, _)| *k != key) {
            let mut snapshot = s.clone();
            let context = self.context.clone();
            let prefs = p.clone();
            self.pending = Some((
                key,
                crate::jobs::Job::start(move |token| {
                    snapshot.set_scan_control(Some(token));
                    let mut cache = FoldCache {
                        context,
                        ..Default::default()
                    };
                    cache.ensure(&snapshot, v, &prefs);
                    cache.groups
                }),
            ));
        }
        match self.pending.as_ref().unwrap().1.poll(ui.ctx()) {
            Some(Ok(groups)) => {
                self.pending = None;
                if self.key.is_none_or(|k| k.0 != v || k.2 != key.2) {
                    self.expanded.clear();
                }
                self.groups = groups;
                self.key = Some(key);
                self.total = self.context.len(s, v);
                self.rebuild_entries();
                true
            }
            result => {
                if result.is_some() || ui.small_button("正在计算折叠 · 取消").clicked() {
                    self.pending = None;
                    self.cancelled = Some(key);
                }
                false
            }
        }
    }
    pub fn all(&mut self, expanded: bool) {
        self.expand_next = Some(expanded);
    }
    fn ensure(&mut self, s: &Session, v: ViewId, p: &Preferences) {
        let key = (
            v,
            self.context.generation,
            [p.stacks, p.repeats, p.templates],
        );
        if self.key == Some(key) {
            if self.expand_next.is_some() {
                self.rebuild_entries();
            }
            return;
        }
        if self.key.is_none_or(|old| old.0 != v || old.2 != key.2) {
            self.expanded.clear();
        }
        self.key = Some(key);
        self.groups.clear();
        let rows = self.context.len(s, v);
        self.total = rows;
        let mut row = 0;
        let mut prev = String::new();
        let mut prev_template = String::new();
        let mut cur = String::new();
        let mut last = None;
        while row < rows {
            if s.scan_cancelled() {
                return;
            }
            let Some(lr) = self.context.line(s, v, row) else {
                break;
            };
            let doc = s.doc(lr.doc).unwrap();
            let mut len = 1;
            let start = lr.line as usize;
            if p.stacks && doc.bag().is_none() && self.context.resolve(row).1.is_none() {
                let (_, end) = doc.event_bounds(start);
                while start + len < end
                    && self.context.resolve(row + len).1.is_none()
                    && self.context.line(s, v, row + len) == Some(LineRef::new(lr.doc, start + len))
                {
                    len += 1;
                }
            }
            let stack = len > 1;
            let extra = self.context.resolve(row).1.is_some();
            if !stack && !extra && (p.templates || p.repeats) {
                let text = s.line_text(lr);
                if p.templates {
                    template_into(&text, &mut cur);
                }
                let exact = prev.as_str() == &*text;
                if last == Some(lr.doc)
                    && ((p.repeats && exact) || (p.templates && !exact && cur == prev_template))
                {
                    if let Some(g) = self
                        .groups
                        .last_mut()
                        .filter(|g| g.start + g.len == row && !g.stack)
                    {
                        g.len += 1;
                    } else {
                        self.groups.push(FoldGroup {
                            start: row - 1,
                            len: 2,
                            stack: false,
                            visual: 0,
                        });
                    }
                    prev.clear();
                    prev.push_str(&text);
                    row += 1;
                    continue;
                }
                prev.clear();
                prev.push_str(&text);
                std::mem::swap(&mut prev_template, &mut cur);
                last = Some(lr.doc);
            } else {
                last = None;
            }
            if stack {
                self.groups.push(FoldGroup {
                    start: row,
                    len,
                    stack: true,
                    visual: 0,
                });
            }
            row += len;
        }
        self.rebuild_entries();
    }

    // Logically ungrouped rows are implicit. visual stores the number of
    // displayed rows before each group so both directions are binary searches.
    fn rebuild_entries(&mut self) {
        if let Some(all) = self.expand_next.take() {
            self.expanded.clear();
            if all {
                self.expanded.extend(self.groups.iter().map(|g| g.start));
            }
        }
        let mut hidden = 0;
        for g in &mut self.groups {
            g.visual = g.start - hidden;
            if !self.expanded.contains(&g.start) {
                hidden += g.len - 1;
            }
        }
        self.count = self.total - hidden;
    }
    fn entry(&self, i: usize) -> FoldEntry {
        let mut row = i;
        if let Some(pos) = self
            .groups
            .partition_point(|g| g.visual <= i)
            .checked_sub(1)
        {
            let g = &self.groups[pos];
            let expanded = self.expanded.contains(&g.start);
            row = g.start + (i - g.visual);
            if i == g.visual {
                return FoldEntry {
                    row,
                    group: row,
                    len: g.len,
                    stack: g.stack,
                    expanded,
                };
            }
            if !expanded {
                row += g.len - 1;
            }
        }
        FoldEntry {
            row,
            group: row,
            len: 1,
            stack: false,
            expanded: false,
        }
    }
    pub fn toggle(&mut self, group: usize) {
        if !self.expanded.remove(&group) {
            self.expanded.insert(group);
        }
        self.rebuild_entries();
    }

    fn entry_of_row(&self, row: usize) -> usize {
        let Some(i) = self
            .groups
            .partition_point(|g| g.start <= row)
            .checked_sub(1)
        else {
            return row;
        };
        let g = &self.groups[i];
        let span = row - g.start;
        g.visual
            + if self.expanded.contains(&g.start) {
                span
            } else {
                span.saturating_sub(g.len - 1)
            }
    }
}

const COLUMN_LEVEL_CHARS: usize = 5;
const COLUMN_MODULE_MIN: usize = 6;
const COLUMN_MODULE_MAX: usize = 18;

/// Width of the module column and the date format, derived from the view once
/// per revision. Plugins split rows; the cache only measures their modules.
#[derive(Default)]
pub struct ColumnsCache {
    state: crate::columns::State,
    key: Option<(ViewId, u64)>,
    level_chars: usize,
    module_chars: usize,
    span_days: bool,
}

impl ColumnsCache {
    fn ensure(&mut self, session: &Session, view: ViewId) {
        let key = (view, session.rows_rev(view));
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        let rows = session.visible_len(view);
        let mut level_chars = COLUMN_LEVEL_CHARS;
        let mut module_chars = COLUMN_MODULE_MIN;
        let step = (rows / 1500).max(1);
        let mut row = 0usize;
        while row < rows {
            if let Some(lr) = session.line_ref(view, row) {
                let text: &str = &session.line_text(lr);
                if let Some(columns) = session.plugin_for(lr.doc).columns(text) {
                    if let Some(level) = columns.level {
                        level_chars = level_chars.max(level.text.width());
                    }
                    if let Some(module) = columns.module {
                        module_chars = module_chars.max(module.text.width());
                    }
                }
            }
            row += step;
        }
        self.level_chars = level_chars.clamp(COLUMN_LEVEL_CHARS, 9);
        self.module_chars = module_chars.clamp(COLUMN_MODULE_MIN, COLUMN_MODULE_MAX);
        self.span_days = session.time_range(view).is_some_and(|(start, end)| {
            start.div_euclid(neolog_core::time::NS_PER_DAY)
                != end.div_euclid(neolog_core::time::NS_PER_DAY)
        });
    }
}

/// Style, highlight spans and the finished galley for rows that were on screen
/// recently. Keyed by physical line, so tab switches reuse entries; the whole
/// cache is dropped when the session, font size or find query changes.
#[derive(Default)]
pub struct RowCache {
    rows_key: Option<(ViewId, u64)>,
    key: Option<(u64, u32, Option<u64>)>,
    frame: u64,
    rows: HashMap<LineRef, RowPaint>,
    galleys: HashMap<LineRef, CachedGalley>,
}

/// Frames an unused entry survives; a fast scroll touches a sliding window of
/// rows, so a few frames of slack keep it from re-decorating the same lines.
const ROW_CACHE_AGE: u64 = 8;
const ROW_CACHE_MAX_ROWS: usize = 2048;
const ROW_CACHE_MAX_GALLEYS: usize = 1024;

struct RowPaint {
    style: RowStyle,
    base_color: Color32,
    spans: Vec<StyledSpan>,
    frame: u64,
}

struct CachedGalley {
    galley: Arc<Galley>,
    frame: u64,
}

impl RowCache {
    fn begin(&mut self, session: &Session, font_size: f32, find: Option<&SearchMatcher>) {
        self.frame = self.frame.wrapping_add(1);
        let key = (
            session.highlight_rev(),
            font_size.to_bits(),
            find.map(SearchMatcher::key),
        );
        if self.key != Some(key) {
            self.key = Some(key);
            self.rows.clear();
            self.galleys.clear();
        }
        let frame = self.frame;
        if self.rows.len() > ROW_CACHE_MAX_ROWS {
            self.rows
                .retain(|_, paint| paint.frame + ROW_CACHE_AGE >= frame);
        }
        if self.galleys.len() > ROW_CACHE_MAX_GALLEYS {
            self.galleys
                .retain(|_, cached| cached.frame + ROW_CACHE_AGE >= frame);
        }
    }

    fn paint(&mut self, session: &Session, lr: LineRef, find: Option<&SearchMatcher>) -> &RowPaint {
        let frame = self.frame;
        let paint = self
            .rows
            .entry(lr)
            .or_insert_with(|| build_row_paint(session, lr, find));
        paint.frame = frame;
        paint
    }

    /// Style, base color and a cached full-line galley for scrolling modes.
    fn row(
        &mut self,
        ui: &egui::Ui,
        session: &Session,
        lr: LineRef,
        find: Option<&SearchMatcher>,
        font_size: f32,
    ) -> (RowStyle, Color32, Arc<Galley>) {
        let frame = self.frame;
        let paint = self
            .rows
            .entry(lr)
            .or_insert_with(|| build_row_paint(session, lr, find));
        paint.frame = frame;
        if let Some(cached) = self.galleys.get_mut(&lr) {
            cached.frame = frame;
            return (paint.style, paint.base_color, cached.galley.clone());
        }
        let text: &str = &session.line_text(lr);
        let job = styled_job(
            text,
            paint.base_color,
            paint.style.bold,
            &paint.spans,
            font_size,
        );
        let galley = ui.fonts(|fonts| fonts.layout_job(job));
        self.galleys.insert(
            lr,
            CachedGalley {
                galley: galley.clone(),
                frame,
            },
        );
        (paint.style, paint.base_color, galley)
    }
}

fn build_row_paint(session: &Session, lr: LineRef, find: Option<&SearchMatcher>) -> RowPaint {
    let text: &str = &session.line_text(lr);
    let plugin = session.plugin_for(lr.doc);
    let severity = plugin.severity(text);
    let mut style = plugin.row_style(text);
    let mut spans = Vec::new();
    plugin.decorate(text, &mut spans);
    theme::apply_level_colors(severity, &mut style, &mut spans);
    for rule in session.rules_for(lr) {
        if rule.is_match(text) {
            rule.collect_spans(text, &mut spans);
            if let Some(bg) = rule.row_bg {
                style.bg = Some(bg);
            }
        }
    }
    if let Some(needle) = find {
        append_find_spans(text, needle, &mut spans);
    }
    for span in &mut spans {
        span.start = floor_boundary(text, span.start);
        span.end = floor_boundary(text, span.end);
    }
    let base_color = style.fg.map(theme::ink).unwrap_or(theme::p().text);
    RowPaint {
        style,
        base_color,
        spans,
        frame: 0,
    }
}

struct CellHit<'a> {
    rect: Rect,
    text_pos: egui::Pos2,
    text: &'a str,
    range: (usize, usize),
    galley: Arc<Galley>,
}

fn template_into(text: &str, out: &mut String) {
    out.clear();
    let mut digit = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            if !digit {
                out.push('#');
            }
            digit = true;
        } else {
            digit = false;
            out.push(ch.to_ascii_lowercase());
        }
    }
}

pub fn row_height(ctx: &egui::Context, font_size: f32) -> f32 {
    ctx.fonts(|fonts| fonts.row_height(&FontId::monospace(font_size))) + 2.0
}

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    session: &Session,
    view: ViewId,
    mut opts: Options<'_>,
    wrap_cache: &mut WrapCache,
    fold_cache: &mut FoldCache,
    columns_cache: &mut ColumnsCache,
    row_cache: &mut RowCache,
) -> Response {
    fold_cache.context.ensure(session, view);
    let context = &fold_cache.context;
    let total = context.len(session, view);
    if let Some(Scroll::Row(row)) = opts.scroll {
        opts.scroll = Some(Scroll::Row(context.display(row)));
    }
    let area = ui.available_rect_before_wrap();
    let ruler = opts.prefs.ruler
        && area.width() > 110.
        && session
            .view_docs(view)
            .iter()
            .any(|&id| session.doc(id).is_some_and(|d| d.bag().is_none()));
    if ruler {
        ui.set_width(area.width() - 10.);
    }

    let font_size = opts.font_size.clamp(8.0, 32.0);
    let font = FontId::monospace(font_size);
    let char_w = ui.fonts(|fonts| fonts.glyph_width(&font, 'M'));
    let row_h = row_height(ui.ctx(), font_size)
        + match opts.prefs.density {
            -1 => -1.5,
            1 => 4.,
            _ => 0.,
        };
    let digits = session
        .view_docs(view)
        .iter()
        .filter_map(|&id| session.doc(id))
        .map(|d| d.len())
        .max()
        .unwrap_or(total)
        .to_string()
        .len()
        .max(3);
    let gutter_w = if context.filtered { 14. } else { 0. }
        + 6.0
        + 16.0
        + char_w
            * ((if opts.prefs.line_numbers { digits } else { 0 })
                + if opts.prefs.delta { 12 } else { 0 }) as f32
        + 10.0;
    let find = opts.find;
    let rows_key = Some((view, session.rows_rev(view)));
    if row_cache.rows_key != rows_key {
        row_cache.rows_key = rows_key;
        row_cache.key = None;
    }
    row_cache.begin(session, font_size, find);

    let mut out = Response {
        numbers: opts.prefs.line_numbers,
        delta: opts.prefs.delta,
        filtered: context.filtered,
        search_result: opts.result_links
            || session
                .view_path(view)
                .first()
                .and_then(|&v| session.view(v))
                .is_some_and(|v| v.filters.order.is_some()),
        selected: opts.selected,
        selection: opts.selection,
        ..Default::default()
    };

    ui.spacing_mut().item_spacing.y = 0.0;
    if !opts.fold {
        fold_cache.pending = None;
        fold_cache.cancelled = None;
    }
    if !opts.wrap && !opts.columns {
        wrap_cache.pending = None;
        wrap_cache.cancelled = None;
    }
    if opts.wrap {
        let cols = (((ui.available_width() - gutter_w - 24.).max(char_w * 8.) / char_w).floor()
            as usize)
            .max(8);
        opts.wrap = wrap_cache.ready(ui, session, view, cols, context, false);
    }
    if opts.fold {
        opts.fold = fold_cache.ready(ui, session, view, opts.prefs);
    }
    let context = &fold_cache.context;
    if opts.fold {
        if let Some(Scroll::Row(row)) = opts.scroll {
            if row < total {
                let e = fold_cache.entry(fold_cache.entry_of_row(row));
                if e.row < row && !e.expanded {
                    fold_cache.toggle(e.group);
                }
            }
        }
        let context = &fold_cache.context;
        let scroll = scroll_area(
            ui,
            egui::ScrollArea::both(),
            opts.scroll,
            fold_cache.count as f32 * row_h,
            |row| fold_cache.entry_of_row(row) as f32 * row_h,
        );
        let output = scroll.show_rows(ui, row_h, fold_cache.count, |ui, range| {
            for idx in range {
                let entry = fold_cache.entry(idx);
                let badge = (entry.len > 1 && entry.row == entry.group).then_some(FoldBadge {
                    stack: entry.stack,
                    group: entry.group,
                    len: entry.len,
                    expanded: entry.expanded,
                });
                draw_row(
                    ui, session, view, context, entry.row, idx, row_h, gutter_w, font_size, find,
                    badge, row_cache, &mut out,
                );
            }
            auto_scroll_drag(ui, &out);
        });
        out.scroll_offset = output.state.offset.y;
        out.top_row = fold_cache
            .entry(((out.scroll_offset / row_h) as usize).min(fold_cache.count.saturating_sub(1)))
            .row;
        let last = (((out.scroll_offset + output.inner_rect.height()) / row_h).ceil() as usize)
            .saturating_sub(1);
        out.bottom_row = fold_cache
            .entry(last.min(fold_cache.count.saturating_sub(1)))
            .row;
        out.viewport_height = output.inner_rect.height();
        out.bottom = out.scroll_offset + out.viewport_height + 2. >= output.content_size.y;
    } else if opts.wrap {
        let wrap_width = (ui.available_width() - gutter_w - 24.0).max(char_w * 8.0);
        let cols = ((wrap_width / char_w).floor() as usize).max(8);

        let scroll = scroll_area(
            ui,
            egui::ScrollArea::vertical(),
            opts.scroll,
            wrap_cache.total_visual() as f32 * row_h,
            |row| wrap_cache.visual_offset(row, row_h),
        );
        let output = scroll.show_viewport(ui, |ui, viewport| {
            draw_wrapped(
                ui, session, view, context, row_h, gutter_w, cols, viewport, wrap_cache, row_cache,
                font_size, find, &mut out,
            );
            auto_scroll_drag(ui, &out);
        });
        out.scroll_offset = output.state.offset.y;
        out.top_row = wrap_cache.row_at_visual((out.scroll_offset / row_h) as u64);
        let last = (((out.scroll_offset + output.inner_rect.height()) / row_h).ceil() as usize)
            .saturating_sub(1);
        out.bottom_row = wrap_cache
            .row_at_visual(last as u64)
            .min(total.saturating_sub(1));
        out.viewport_height = output.inner_rect.height();
        out.bottom = out.scroll_offset + out.viewport_height + 2. >= output.content_size.y;
    } else if opts.columns {
        columns_cache.ensure(session, view);
        let mut layout = columns_cache.state.header(
            ui,
            session,
            view,
            &mut opts.prefs.columns,
            gutter_w,
            char_w,
            columns_cache.level_chars,
            columns_cache.module_chars,
            columns_cache.span_days,
        );
        if let Some(cols) = layout.wrap_cols {
            if !wrap_cache.ready(ui, session, view, cols, context, true) {
                layout.wrap_cols = None;
            }
        } else {
            wrap_cache.pending = None;
        }
        let offset = |i: usize| {
            if layout.wrap_cols.is_some() {
                wrap_cache.visual_offset(i, row_h)
            } else {
                i as f32 * row_h
            }
        };
        let row = |y: f32| {
            if layout.wrap_cols.is_some() {
                wrap_cache.row_at_visual((y / row_h) as u64)
            } else {
                (y / row_h) as usize
            }
        };
        let scroll = scroll_area(
            ui,
            egui::ScrollArea::vertical(),
            opts.scroll,
            offset(total),
            offset,
        );
        let output = scroll.show_viewport(ui, |ui, viewport| {
            let width = ui.available_width().max(1.);
            ui.set_min_size(vec2(width, offset(total)));
            let origin = ui.min_rect().min;
            for idx in row(viewport.top())..total {
                let y = offset(idx);
                if y > viewport.bottom() {
                    break;
                }
                let height = if layout.wrap_cols.is_some() {
                    wrap_cache.count(idx) as f32 * row_h
                } else {
                    row_h
                };
                let rect = Rect::from_min_size(origin + vec2(0., y), vec2(width, height));
                ui.push_id(("column-row", idx), |ui| {
                    draw_columns_row(
                        ui,
                        session,
                        view,
                        context,
                        idx,
                        rect,
                        row_h,
                        gutter_w,
                        &layout,
                        columns_cache.span_days,
                        font_size,
                        find,
                        row_cache,
                        &mut out,
                    );
                });
            }
            auto_scroll_drag(ui, &out);
        });
        out.scroll_offset = output.state.offset.y;
        out.viewport_height = output.inner_rect.height();
        out.top_row = row(out.scroll_offset).min(total.saturating_sub(1));
        out.bottom_row = row((out.scroll_offset + out.viewport_height - 1.).max(0.))
            .min(total.saturating_sub(1));
        out.bottom = out.scroll_offset + out.viewport_height + 2. >= output.content_size.y;
    } else {
        let scroll = scroll_area(
            ui,
            egui::ScrollArea::both(),
            opts.scroll,
            total as f32 * row_h,
            |row| row as f32 * row_h,
        );
        let output = scroll.show_rows(ui, row_h, total, |ui, range| {
            for idx in range {
                draw_row(
                    ui, session, view, context, idx, idx, row_h, gutter_w, font_size, find, None,
                    row_cache, &mut out,
                );
            }
            auto_scroll_drag(ui, &out);
        });
        out.scroll_offset = output.state.offset.y;
        out.top_row = (out.scroll_offset / row_h) as usize;
        let last = (((out.scroll_offset + output.inner_rect.height()) / row_h).ceil() as usize)
            .saturating_sub(1);
        out.bottom_row = last.min(total.saturating_sub(1));
        out.viewport_height = output.inner_rect.height();
        out.bottom = out.scroll_offset + out.viewport_height + 2. >= output.content_size.y;
    }
    // While a large layout builds, the fallback has a different height.
    // Resolve End again once the actual visual rows become available.
    out.retry_end = matches!(opts.scroll, Some(Scroll::End))
        && (fold_cache.pending.is_some() || wrap_cache.pending.is_some())
        && !ui.input(|i| i.raw_scroll_delta.y != 0. || i.pointer.primary_down());
    let base = |i| {
        fold_cache
            .context
            .resolve(i)
            .0
            .min(session.visible_len(view).saturating_sub(1))
    };
    out.top_row = base(out.top_row);
    out.bottom_row = base(out.bottom_row);
    if ruler {
        let rect = Rect::from_min_max(pos2(area.right() - 9., area.top()), area.right_bottom());
        if let Some(i) = fold_cache.ruler.show(
            ui,
            rect,
            session,
            view,
            find,
            opts.prefs,
            (out.top_row, out.bottom_row),
        ) {
            out.action = Some(RowAction::Jump(i));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn gutter(
    ui: &egui::Ui,
    resp: &egui::Response,
    rect: Rect,
    width: f32,
    context: &ContextRows,
    view: ViewId,
    row: usize,
    lr: LineRef,
    out: &mut Response,
) -> bool {
    if context.filtered {
        if context.resolve(row).1.is_some() {
            ui.painter()
                .rect_filled(rect, 0., theme::p().bg.gamma_multiply(0.48));
        } else {
            let button =
                Rect::from_min_size(rect.min + vec2(22., 0.), vec2(14., rect.height().min(22.)));
            let open = context.expanded(view, lr);
            ui.painter().text(
                button.center(),
                Align2::CENTER_CENTER,
                if open { "▾" } else { "▸" },
                FontId::proportional(13.),
                theme::p().accent_strong,
            );
            if ui
                .interact(button, resp.id.with("context"), Sense::click())
                .on_hover_text("展开前后 5 行 · 右键日志选择范围")
                .clicked()
            {
                out.action = Some(RowAction::Context(
                    lr,
                    if open { 0 } else { 5 },
                    if open { 0 } else { 5 },
                ));
                return true;
            }
        }
    }
    if resp.double_clicked()
        && resp.interact_pointer_pos().is_some_and(|pos| {
            pos.x >= rect.left() + 22. && (out.search_result || pos.x < rect.left() + width)
        })
    {
        out.action = Some(RowAction::Original(lr));
        return true;
    }
    false
}

fn menu_button(ui: &mut egui::Ui, icon: char, label: &str, enabled: bool) -> bool {
    ui.add_enabled(enabled, egui::Button::new(theme::marked(icon, label)))
        .clicked()
}

fn short_label(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[allow(clippy::too_many_arguments)]
fn row_context_menu(
    ui: &mut egui::Ui,
    resp: &egui::Response,
    session: &Session,
    lr: LineRef,
    idx: usize,
    text: &str,
    pointer_word: Option<String>,
    fold: Option<FoldBadge>,
    selection: Option<Selection>,
    out: &mut Response,
) {
    let seed = resp.id.with("row-menu-word");
    if resp.secondary_clicked() {
        out.selected = Some(lr);
        ui.data_mut(|data| data.insert_temp(seed, pointer_word));
    }
    let word: Option<String> = ui
        .data(|data| data.get_temp::<Option<String>>(seed))
        .flatten();
    resp.context_menu(|ui| {
        ui.set_min_width(190.0);
        let selected_text = selection.and_then(|sel| {
            if sel.is_empty() {
                return None;
            }
            let (from, to) = sel.row_range(idx)?;
            let from = floor_boundary(text, from.min(text.len()));
            let to = floor_boundary(text, to.min(text.len()));
            (from < to).then(|| text[from..to].to_string())
        });
        let plugin = session.plugin_for(lr.doc);
        let severity = plugin.severity(text);
        let module = plugin
            .module(text)
            .map(str::trim)
            .filter(|module| !module.is_empty())
            .map(str::to_string);
        let marked = session.is_bookmarked(lr);

        if session.doc(lr.doc).is_some_and(|d| d.bag().is_none()) {
            if menu_button(ui, theme::ICON_GOTO, "定位到原文件", true) {
                out.action = Some(RowAction::Original(lr));
                ui.close_menu();
            }
            if out.filtered {
                ui.menu_button("原地展开上下文", |ui| {
                    for n in [5, 10, 20, 50] {
                        ui.horizontal(|ui| {
                            for (text, a, b) in [
                                (format!("前 {n}"), n, 0),
                                (format!("±{n} 行"), n, n),
                                (format!("后 {n}"), 0, n),
                            ] {
                                if ui.button(text).clicked() {
                                    out.action = Some(RowAction::Context(lr, a, b));
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                    if ui.button("收起全部上下文").clicked() {
                        out.action = Some(RowAction::ClearContext);
                        ui.close_menu();
                    }
                });
            }
        }
        if session.doc(lr.doc).is_some_and(|d| d.bag().is_none())
            && ui.button("字段详情与对比    F8").clicked()
        {
            out.action = Some(RowAction::Details(lr));
            ui.close_menu();
        }
        if ui.button("编辑书签笔记    Ctrl+Shift+B").clicked() {
            out.action = Some(RowAction::Note(lr));
            ui.close_menu();
        }
        ui.menu_button("故障分析", |ui| {
            use crate::app::cases::Tool;
            for (label, tool) in [
                ("提取所有文件前后日志    Ctrl+Shift+I", Tool::Window),
                ("与正常视图对比", Tool::Compare),
                ("调用链与耗时    Ctrl+Shift+J", Tool::Trace),
                ("联动 MCAP 属性与曲线    Ctrl+Shift+M", Tool::Link),
                ("组合异常规则", Tool::Rules),
                ("导出排障报告", Tool::Report),
            ] {
                if ui.button(label).clicked() {
                    out.action = Some(RowAction::Case(tool, lr));
                    ui.close_menu()
                }
            }
        });
        ui.menu_button("时间测量", |ui| {
            if ui.button("文件时间校准…").clicked() {
                out.action = Some(RowAction::Calibrate(lr));
                ui.close_menu();
            }
            for (i, name) in ["设为起点 A", "设为终点 B"].iter().enumerate() {
                if ui
                    .add_enabled(session.line_time(lr).is_some(), egui::Button::new(*name))
                    .clicked()
                {
                    out.action = Some(RowAction::Anchor(lr, i));
                    ui.close_menu();
                }
            }
            if ui.button("提取 A 与 B 之间的日志").clicked() {
                out.action = Some(RowAction::Measure);
                ui.close_menu();
            }
            if ui.button("清除时间锚点").clicked() {
                out.action = Some(RowAction::ClearAnchors);
                ui.close_menu();
            }
        });
        if let Some(term) = selected_text.as_ref().or(word.as_ref()) {
            if ui.button("自动分色高亮    Ctrl+H").clicked() {
                out.action = Some(RowAction::Color(lr, term.clone()));
                ui.close_menu();
            }
            ui.menu_button("追加到过滤栏", |ui| {
                use crate::query_bar::Join::*;
                for (label, op) in [("同时包含 AND", And), ("任一命中 OR", Or), ("排除", Not)]
                {
                    if ui.button(label).clicked() {
                        out.action = Some(RowAction::Append(term.clone(), op));
                        ui.close_menu();
                    }
                }
            });
        }
        if menu_button(ui, theme::ICON_COPY, "复制整条事件", true) {
            out.action = Some(RowAction::CopyLine(lr));
            ui.close_menu();
        }
        if let Some(selected) = selected_text {
            if menu_button(ui, theme::ICON_COPY, "复制选中内容", true) {
                out.action = Some(RowAction::CopyText(selected));
                ui.close_menu();
            }
        }
        if let Some(word) = &word {
            if menu_button(
                ui,
                theme::ICON_COPY,
                &format!("复制 \"{}\"", short_label(word, 20)),
                true,
            ) {
                out.action = Some(RowAction::CopyText(word.clone()));
                ui.close_menu();
            }
        }

        if session
            .doc(lr.doc)
            .and_then(|doc| doc.bag())
            .and_then(|bag| bag.payload_kind(lr.line as usize))
            .is_some()
        {
            ui.separator();
            if menu_button(ui, theme::ICON_INFO, "消息详情与对比    F8", true) {
                out.action = Some(RowAction::Details(lr));
                ui.close_menu();
            }
            if menu_button(ui, theme::ICON_INFO, "检视原始载荷…", true) {
                out.action = Some(RowAction::InspectPayload(lr));
                ui.close_menu();
            }
        }

        ui.separator();
        let bookmark = if marked {
            "移除书签"
        } else {
            "添加书签"
        };
        if menu_button(ui, theme::ICON_BOOKMARK, bookmark, true) {
            out.action = Some(RowAction::ToggleBookmark(lr));
            ui.close_menu();
        }
        if let Some(word) = &word {
            if menu_button(ui, theme::ICON_HIGHLIGHT, "高亮这个词…", true) {
                out.action = Some(RowAction::Highlight {
                    line: lr,
                    word: word.clone(),
                    row_bg: false,
                });
                ui.close_menu();
            }
        }

        ui.separator();
        if let Some(word) = &word {
            if menu_button(
                ui,
                theme::ICON_FILTER,
                &format!("筛选包含 \"{}\"", short_label(word, 18)),
                true,
            ) {
                out.action = Some(RowAction::FilterWord(word.clone()));
                ui.close_menu();
            }
            if menu_button(
                ui,
                theme::ICON_CLEAR,
                &format!("排除 \"{}\"", short_label(word, 18)),
                true,
            ) {
                out.action = Some(RowAction::ExcludeWord(word.clone()));
                ui.close_menu();
            }
        }
        if let Some(severity) = severity {
            if menu_button(
                ui,
                theme::ICON_FILTER,
                &format!("只显示 {} 级", severity.label()),
                true,
            ) {
                out.action = Some(RowAction::FilterLevel(severity));
                ui.close_menu();
            }
            if menu_button(
                ui,
                theme::ICON_CLEAR,
                &format!("排除 {} 级", severity.label()),
                true,
            ) {
                out.action = Some(RowAction::ExcludeLevel(severity));
                ui.close_menu();
            }
        }
        if let Some(module) = &module {
            if menu_button(
                ui,
                theme::ICON_FILTER,
                &format!("只显示模块 {}", short_label(module, 16)),
                true,
            ) {
                out.action = Some(RowAction::FilterModule(module.clone()));
                ui.close_menu();
            }
            if menu_button(
                ui,
                theme::ICON_CLEAR,
                &format!("排除模块 {}", short_label(module, 16)),
                true,
            ) {
                out.action = Some(RowAction::ExcludeModule(module.clone()));
                ui.close_menu();
            }
        }
        let stamp = session
            .doc(lr.doc)
            .and_then(|doc| doc.time_at(lr.line as usize));
        if stamp.is_some() {
            let label = "时间关联…";
            if menu_button(ui, theme::ICON_COMPARE, label, true) {
                out.action = Some(RowAction::TimeWindow(lr));
                ui.close_menu();
            }
        }
        let ids = neolog_core::correlation_ids(plugin, text);
        if !ids.is_empty() {
            ui.separator();
            for id in ids {
                let label = format!("串起 {}={}", id.key, short_label(&id.value, 18));
                if menu_button(ui, theme::ICON_LINK, &label, true) {
                    out.action = Some(RowAction::Correlate {
                        key: id.key,
                        value: id.value,
                    });
                    ui.close_menu();
                }
            }
        }
        if let Some(word) = &word {
            if menu_button(ui, theme::ICON_GLOBAL, "在全部文件中搜索该词", true) {
                out.action = Some(RowAction::GlobalSearch(word.clone()));
                ui.close_menu();
            }
        }

        if let Some(fold) = fold.filter(|fold| fold.len > 1) {
            ui.separator();
            let label = if fold.expanded {
                format!("收起这 {} 行", fold.len)
            } else {
                format!("展开这 {} 行", fold.len)
            };
            if menu_button(ui, theme::ICON_FOLD, &label, true) {
                out.action = Some(RowAction::ToggleFold(fold.group));
                ui.close_menu();
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    ui: &mut egui::Ui,
    session: &Session,
    view: ViewId,
    context: &ContextRows,
    idx: usize,
    visible_idx: usize,
    row_h: f32,
    gutter_w: f32,
    font_size: f32,
    find: Option<&SearchMatcher>,
    fold: Option<FoldBadge>,
    row_cache: &mut RowCache,
    out: &mut Response,
) {
    let Some(lr) = context.line(session, view, idx) else {
        return;
    };
    let text: &str = &session.line_text(lr);
    let (row_style, base_color, galley) = row_cache.row(ui, session, lr, find, font_size);

    let width = (gutter_w + galley.size().x + if fold.is_some() { 130. } else { 24. })
        .max(ui.available_width());
    let (rect, resp) = ui.allocate_exact_size(vec2(width, row_h), Sense::click_and_drag());

    let stripe = if visible_idx % 2 == 0 {
        theme::p().row_even
    } else {
        theme::p().row_odd
    };
    let bg = row_style.bg.map(theme::color).unwrap_or(stripe);
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, bg);

    if out.selected == Some(lr) {
        painter.rect_filled(rect, 0.0, theme::p().selected_row);
    } else if resp.hovered() {
        painter.rect_filled(rect, 0.0, theme::p().hover);
    }

    painter.rect_filled(
        egui::Rect::from_min_size(rect.left_top(), vec2(3.0, row_h)),
        egui::Rounding {
            nw: 0.0,
            sw: 0.0,
            ne: 1.5,
            se: 1.5,
        },
        theme::doc_color(lr.doc),
    );

    let bookmark_center = pos2(rect.left() + 15.0, rect.center().y);
    if session.is_bookmarked(lr) {
        painter.circle_stroke(
            bookmark_center,
            6.5,
            Stroke::new(1.0_f32, theme::p().bookmark.gamma_multiply(0.35)),
        );
        painter.circle_filled(
            bookmark_center,
            3.5,
            session
                .note(lr)
                .and_then(|n| n.color)
                .map(theme::color)
                .unwrap_or(theme::p().bookmark),
        );
    } else if resp.hovered() {
        painter.circle_stroke(
            bookmark_center,
            4.0,
            Stroke::new(1.0_f32, theme::p().border),
        );
    }

    painter.line_segment(
        [
            pos2(rect.left() + gutter_w - 4.0, rect.top()),
            pos2(rect.left() + gutter_w - 4.0, rect.bottom()),
        ],
        Stroke::new(1.0_f32, theme::p().border_soft),
    );

    painter.text(
        pos2(rect.left() + gutter_w - 8.0, rect.center().y),
        Align2::RIGHT_CENTER,
        {
            let number = if out.numbers {
                (lr.line as usize + 1).to_string()
            } else {
                String::new()
            };
            if out.delta {
                let prev = idx
                    .checked_sub(1)
                    .and_then(|i| context.line(session, view, i));
                format!("{}  {number}", crate::columns::delta(session, lr, prev))
            } else {
                number
            }
        },
        FontId::monospace(font_size - 1.0),
        if out.selected == Some(lr) {
            theme::p().accent_strong
        } else {
            theme::p().faint
        },
    );

    let text_pos = pos2(rect.left() + gutter_w, rect.top() + 1.0);

    let font = FontId::monospace(font_size);
    if let Some(sel) = out.selection {
        if let Some((from, to)) = sel.row_range(idx) {
            let from = floor_boundary(text, from.min(text.len()));
            let to = floor_boundary(text, to.min(text.len()));
            let whole_line = from == 0 && to >= text.len();
            if whole_line || from < to {
                let x0 = if whole_line {
                    0.0
                } else {
                    text_width(ui, &text[..from], &font, base_color)
                };
                let x1 = if whole_line {
                    (rect.right() - text_pos.x - 8.0).max(x0 + 6.0)
                } else {
                    text_width(ui, &text[..to], &font, base_color)
                };
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(text_pos.x + x0, rect.top() + 1.0),
                        pos2(text_pos.x + x1, rect.bottom() - 1.0),
                    ),
                    0.0,
                    theme::p().selection,
                );
            }
        }
    }
    painter.galley(text_pos, galley.clone(), base_color);

    let mut badge_clicked = false;
    if let Some(fold) = fold {
        let label = if fold.expanded {
            format!("- {}", fold.len)
        } else {
            if fold.stack {
                format!("堆栈 {} 行", fold.len)
            } else {
                format!("×{}", fold.len)
            }
        };
        let badge_font = FontId::monospace(font_size - 1.0);
        let badge_galley = ui.fonts(|fonts| {
            fonts.layout_no_wrap(label, badge_font, Color32::from_rgb(244, 222, 150))
        });
        let badge_pos = pos2(
            text_pos.x + galley.size().x + 12.0,
            rect.top() + (row_h - badge_galley.size().y) * 0.5,
        );
        let badge_rect = Rect::from_min_size(
            badge_pos - vec2(5.0, 2.0),
            badge_galley.size() + vec2(10.0, 4.0),
        );
        painter.rect_filled(
            badge_rect,
            3.0,
            Color32::from_rgba_unmultiplied(96, 78, 24, 220),
        );
        painter.galley(badge_pos, badge_galley, Color32::from_rgb(244, 222, 150));
        let hint = if fold.expanded {
            format!("收起这 {} 行", fold.len)
        } else {
            format!("展开这 {} 行", fold.len)
        };
        let badge_resp = ui
            .interact(
                badge_rect,
                ui.id().with(("fold-badge", fold.group)),
                Sense::click(),
            )
            .on_hover_text(hint);
        if badge_resp.clicked() {
            out.toggle_fold = Some(fold.group);
            badge_clicked = true;
        }
    }
    if gutter(ui, &resp, rect, gutter_w, context, view, idx, lr, out) || badge_clicked {
        return;
    }

    if resp.clicked() || resp.double_clicked() {
        out.selected = Some(lr);
    }
    let gutter_cut = rect.left() + gutter_w;
    let byte_at = |pointer: egui::Pos2| -> usize {
        if pointer.x <= text_pos.x {
            return 0;
        }
        let local = vec2(pointer.x - text_pos.x, pointer.y - text_pos.y);
        let char_idx = galley.cursor_from_pos(local).ccursor.index;
        byte_of_char(text, char_idx)
    };
    if let Some(pointer) = resp.interact_pointer_pos() {
        let in_text = pointer.x > gutter_cut;
        if resp.clicked() && pointer.x < rect.left() + 6.0 + 16.0 {
            out.toggle_bookmark = Some(lr);
        }
        if resp.double_clicked() && in_text {
            let local = vec2(pointer.x - text_pos.x, pointer.y - text_pos.y);
            let char_idx = galley.cursor_from_pos(local).ccursor.index;
            if let Some(word) = word_at_char(text, char_idx) {
                out.highlight = Some((lr, word.to_string()));
            }
        }
        if resp.drag_started() {
            let origin = ui
                .input(|input| input.pointer.press_origin())
                .unwrap_or(pointer);
            if origin.x <= gutter_cut {
                begin_drag(ui, DragMode::Lines);
                out.selection = Some(line_selection(idx, idx));
            } else if in_text {
                begin_drag(ui, DragMode::Text);
                out.selection = Some(Selection::new(idx, byte_at(origin)));
            }
        }
        if resp.triple_clicked() && in_text {
            out.selection = Some(line_selection(idx, idx));
        } else if resp.clicked() && !resp.double_clicked() && !resp.triple_clicked() {
            let shift = ui.input(|input| input.modifiers.shift);
            if shift {
                let anchor = out
                    .selection
                    .map(|sel| (sel.anchor_row, sel.anchor_byte))
                    .unwrap_or((idx, byte_at(pointer)));
                out.selection = Some(Selection {
                    anchor_row: anchor.0,
                    anchor_byte: anchor.1,
                    focus_row: idx,
                    focus_byte: byte_at(pointer),
                });
            } else if pointer.x > rect.left() + 6.0 + 16.0 && pointer.x <= gutter_cut {
                out.selection = Some(line_selection(idx, idx));
            } else if in_text {
                out.selection = None;
            }
        }
    }
    extend_drag(ui, rect, idx, out, byte_at);
    let menu_word = resp
        .interact_pointer_pos()
        .and_then(|pointer| {
            (pointer.x > rect.left() + gutter_w).then(|| {
                let local = vec2(pointer.x - text_pos.x, pointer.y - text_pos.y);
                let char_idx = galley.cursor_from_pos(local).ccursor.index;
                word_at_char(text, char_idx).map(str::to_string)
            })
        })
        .flatten();
    row_context_menu(
        ui,
        &resp,
        session,
        lr,
        idx,
        text,
        menu_word,
        fold,
        out.selection,
        out,
    );
}

fn time_text(session: &Session, lr: LineRef, span_days: bool) -> Option<String> {
    let nanos = session.line_time(lr)?;
    if nanos == 0 {
        return None;
    }
    let pattern = if span_days {
        "%m-%d %H:%M:%S%.3f"
    } else {
        "%H:%M:%S%.3f"
    };
    Some(
        DateTime::<Utc>::from_timestamp_nanos(nanos)
            .format(pattern)
            .to_string(),
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_columns_row(
    ui: &mut egui::Ui,
    session: &Session,
    view: ViewId,
    context: &ContextRows,
    idx: usize,
    rect: Rect,
    row_h: f32,
    gutter_w: f32,
    layout: &crate::columns::Layout,
    span_days: bool,
    font_size: f32,
    find: Option<&SearchMatcher>,
    row_cache: &mut RowCache,
    out: &mut Response,
) {
    let Some(lr) = context.line(session, view, idx) else {
        return;
    };
    let text: &str = &session.line_text(lr);
    let paint = row_cache.paint(session, lr, find);
    let row_style = paint.style;
    let base_color = paint.base_color;
    let spans = paint.spans.as_slice();

    let resp = ui.interact(rect, ui.id().with("row"), Sense::click_and_drag());

    let stripe = if idx % 2 == 0 {
        theme::p().row_even
    } else {
        theme::p().row_odd
    };
    let bg = row_style.bg.map(theme::color).unwrap_or(stripe);
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, bg);

    if out.selected == Some(lr) {
        painter.rect_filled(rect, 0.0, theme::p().selected_row);
    } else if resp.hovered() {
        painter.rect_filled(rect, 0.0, theme::p().hover);
    }

    painter.rect_filled(
        egui::Rect::from_min_size(rect.left_top(), vec2(3.0, row_h)),
        egui::Rounding {
            nw: 0.0,
            sw: 0.0,
            ne: 1.5,
            se: 1.5,
        },
        theme::doc_color(lr.doc),
    );

    let bookmark_center = pos2(rect.left() + 15.0, rect.center().y);
    if session.is_bookmarked(lr) {
        painter.circle_stroke(
            bookmark_center,
            6.5,
            Stroke::new(1.0_f32, theme::p().bookmark.gamma_multiply(0.35)),
        );
        painter.circle_filled(
            bookmark_center,
            3.5,
            session
                .note(lr)
                .and_then(|n| n.color)
                .map(theme::color)
                .unwrap_or(theme::p().bookmark),
        );
    } else if resp.hovered() {
        painter.circle_stroke(
            bookmark_center,
            4.0,
            Stroke::new(1.0_f32, theme::p().border),
        );
    }

    painter.line_segment(
        [
            pos2(rect.left() + gutter_w - 4.0, rect.top()),
            pos2(rect.left() + gutter_w - 4.0, rect.bottom()),
        ],
        Stroke::new(1.0_f32, theme::p().border_soft),
    );

    painter.text(
        pos2(rect.left() + gutter_w - 8.0, rect.center().y),
        Align2::RIGHT_CENTER,
        {
            let number = if out.numbers {
                (lr.line as usize + 1).to_string()
            } else {
                String::new()
            };
            if out.delta {
                let prev = idx
                    .checked_sub(1)
                    .and_then(|i| context.line(session, view, i));
                format!("{}  {number}", crate::columns::delta(session, lr, prev))
            } else {
                number
            }
        },
        FontId::monospace(font_size - 1.0),
        if out.selected == Some(lr) {
            theme::p().accent_strong
        } else {
            theme::p().faint
        },
    );

    use crate::columns::Kind;
    let mut hits = Vec::new();
    let plugin = session.plugin_for(lr.doc);
    let columns = plugin.columns(text);
    let fallback = ColumnCell::sliced(text, (0, text.len()));
    let msg = columns.as_ref().map_or(&fallback, |c| &c.message);
    let segments = layout
        .wrap_cols
        .map(|n| wrap_segments(&msg.text, n))
        .unwrap_or_else(|| vec![(0, msg.text.len())]);
    let pieces: Vec<_> = segments
        .iter()
        .map(|&(a, b)| ColumnCell {
            text: (&msg.text[a..b]).into(),
            range: msg.range.map(|(start, _)| (start + a, start + b)),
        })
        .collect();
    let mut message_x = rect.right();
    let top = Rect::from_min_size(rect.min, vec2(rect.width(), row_h));
    for cell in &layout.cells {
        let (x, right) = (cell.x, cell.right.min(rect.right()));
        if right <= cell.clip.max(x) || x >= rect.right() {
            continue;
        }
        let clip = Rect::from_min_max(
            pos2(cell.clip.max(x), rect.top()),
            pos2(right, rect.bottom()),
        );
        match &cell.kind {
            Kind::Level | Kind::Module => {
                let level = cell.kind == Kind::Level;
                if let Some(c) = columns.as_ref().and_then(|c| {
                    if level {
                        c.level.as_ref()
                    } else {
                        c.module.as_ref()
                    }
                }) {
                    let color = if level {
                        Severity::parse(c.text.trim())
                            .map(|s| theme::ink(s.color()))
                            .unwrap_or(theme::p().dim)
                    } else {
                        theme::p().dim
                    };
                    draw_cell(
                        ui,
                        c,
                        x,
                        right,
                        cell.clip,
                        top,
                        font_size,
                        color,
                        level,
                        spans,
                        out.selection,
                        idx,
                        &mut hits,
                    );
                }
            }
            Kind::Message => {
                message_x = x;
                for (j, piece) in pieces.iter().enumerate() {
                    let part = top.translate(vec2(0., j as f32 * row_h));
                    if part.intersects(ui.clip_rect()) {
                        draw_cell(
                            ui,
                            piece,
                            x,
                            right,
                            cell.clip,
                            part,
                            font_size,
                            base_color,
                            row_style.bold,
                            spans,
                            out.selection,
                            idx,
                            &mut hits,
                        );
                    }
                }
            }
            k => {
                let value = match k {
                    Kind::Time => time_text(session, lr, span_days).unwrap_or_default(),
                    Kind::Source => session
                        .doc(lr.doc)
                        .map(|d| d.short_name())
                        .unwrap_or_default(),
                    Kind::Delta => crate::columns::delta(
                        session,
                        lr,
                        idx.checked_sub(1)
                            .and_then(|i| context.line(session, view, i)),
                    ),
                    Kind::Field(key) => plugin.field(text, key).unwrap_or_default(),
                    _ => unreachable!(),
                };
                ui.painter_at(clip).text(
                    pos2(x, top.center().y),
                    Align2::LEFT_CENTER,
                    &value,
                    FontId::monospace(font_size - 1.),
                    theme::p().dim,
                );
                if resp.hover_pos().is_some_and(|pos| clip.contains(pos)) && !value.is_empty() {
                    resp.clone().on_hover_text(value);
                }
            }
        }
    }
    if gutter(ui, &resp, rect, gutter_w, context, view, idx, lr, out) {
        return;
    }
    if resp.clicked() || resp.double_clicked() {
        out.selected = Some(lr);
    }
    let gutter_cut = rect.left() + gutter_w;
    let byte_at = |pointer: egui::Pos2| -> usize {
        hits.iter()
            .find(|hit| hit.rect.contains(pointer))
            .map(|hit| {
                let local = vec2(pointer.x - hit.text_pos.x, pointer.y - hit.text_pos.y);
                let char_idx = hit.galley.cursor_from_pos(local).ccursor.index;
                let (start, end) = hit.range;
                start + byte_of_char(hit.text, char_idx).min(end - start)
            })
            .unwrap_or_else(|| {
                if pointer.x <= message_x {
                    0
                } else {
                    text.len()
                }
            })
    };
    let mut menu_word = None;
    if let Some(pointer) = resp.interact_pointer_pos() {
        if resp.clicked() && pointer.x < rect.left() + 6.0 + 16.0 {
            out.toggle_bookmark = Some(lr);
        }
        if let Some(hit) = hits.iter().find(|hit| hit.rect.contains(pointer)) {
            let local = vec2(pointer.x - hit.text_pos.x, pointer.y - hit.text_pos.y);
            let char_idx = hit.galley.cursor_from_pos(local).ccursor.index;
            let global_char = text[..hit.range.0].chars().count() + char_idx;
            if resp.double_clicked() {
                if let Some(word) = word_at_char(text, global_char) {
                    out.highlight = Some((lr, word.to_string()));
                }
            }
            if resp.secondary_clicked() {
                menu_word = word_at_char(text, global_char).map(str::to_string);
            }
        }
        if resp.drag_started() {
            let origin = ui
                .input(|input| input.pointer.press_origin())
                .unwrap_or(pointer);
            if origin.x <= gutter_cut {
                begin_drag(ui, DragMode::Lines);
                out.selection = Some(line_selection(idx, idx));
            } else {
                begin_drag(ui, DragMode::Text);
                out.selection = Some(Selection::new(idx, byte_at(origin)));
            }
        }
        if resp.triple_clicked() && pointer.x > gutter_cut {
            out.selection = Some(line_selection(idx, idx));
        } else if resp.clicked() && !resp.double_clicked() && !resp.triple_clicked() {
            let shift = ui.input(|input| input.modifiers.shift);
            if shift {
                let anchor = out
                    .selection
                    .map(|sel| (sel.anchor_row, sel.anchor_byte))
                    .unwrap_or((idx, byte_at(pointer)));
                out.selection = Some(Selection {
                    anchor_row: anchor.0,
                    anchor_byte: anchor.1,
                    focus_row: idx,
                    focus_byte: byte_at(pointer),
                });
            } else if pointer.x > rect.left() + 6.0 + 16.0 && pointer.x <= gutter_cut {
                out.selection = Some(line_selection(idx, idx));
            } else if pointer.x > gutter_cut {
                out.selection = None;
            }
        }
    }
    extend_drag(ui, rect, idx, out, byte_at);
    row_context_menu(
        ui,
        &resp,
        session,
        lr,
        idx,
        text,
        menu_word,
        None,
        out.selection,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_cell<'a, 'b>(
    ui: &egui::Ui,
    cell: &'b ColumnCell<'a>,
    x: f32,
    right: f32,
    min_x: f32,
    rect: Rect,
    font_size: f32,
    base_color: Color32,
    bold: bool,
    spans: &[StyledSpan],
    selection: Option<Selection>,
    row: usize,
    hits: &mut Vec<CellHit<'b>>,
) {
    if x >= right {
        return;
    }
    let clip = Rect::from_min_max(
        pos2(x.max(min_x), rect.top() + 1.0),
        pos2(right, rect.bottom() - 1.0),
    );
    if clip.width() <= 0.0 {
        return;
    }
    let painter = ui.painter().with_clip_rect(clip);
    let font = FontId::monospace(font_size);
    let text = cell.text.as_ref();

    if let (Some((start, end)), Some(sel)) = (cell.range, selection) {
        if let Some((from, to)) = sel.row_range(row) {
            let from = floor_boundary(text, from.clamp(start, end) - start);
            let to = floor_boundary(text, to.clamp(start, end) - start);
            if from < to {
                let x0 = text_width(ui, &text[..from], &font, base_color);
                let x1 = text_width(ui, &text[..to], &font, base_color);
                painter.rect_filled(
                    Rect::from_min_max(pos2(x + x0, clip.top()), pos2(x + x1, clip.bottom())),
                    0.0,
                    theme::p().selection,
                );
            }
        }
    }

    let mut local = Vec::new();
    if let Some((start, end)) = cell.range {
        for span in spans {
            if let Some(mapped) = span_in_slice(text, start, end, span) {
                local.push(mapped);
            }
        }
    }
    let job = styled_job(text, base_color, bold, &local, font_size);
    let galley = ui.fonts(|fonts| fonts.layout_job(job));
    let text_pos = pos2(x, rect.top() + (rect.height() - galley.size().y) * 0.5);
    painter.galley(text_pos, galley.clone(), base_color);

    if let Some(range) = cell.range {
        hits.push(CellHit {
            rect: Rect::from_min_max(pos2(x.max(min_x), rect.top()), pos2(right, rect.bottom())),
            text_pos,
            text,
            range,
            galley,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped(
    ui: &mut egui::Ui,
    session: &Session,
    view: ViewId,
    context: &ContextRows,
    row_h: f32,
    gutter_w: f32,
    cols: usize,
    viewport: Rect,
    cache: &WrapCache,
    row_cache: &mut RowCache,
    font_size: f32,
    find: Option<&SearchMatcher>,
    out: &mut Response,
) {
    let total_visual = cache.total_visual();
    let content_height = total_visual as f32 * row_h;
    let width = ui.available_width();
    ui.set_min_size(vec2(width, content_height));
    let origin = ui.min_rect().min;

    let first_visual = (viewport.min.y / row_h).floor().max(0.0) as u64;
    let last_visual = (viewport.max.y / row_h).ceil().max(0.0) as u64;
    let mut row = cache.row_at_visual(first_visual);
    while row < cache.counts.len() {
        let start_visual = cache.prefix[row];
        if start_visual > last_visual {
            break;
        }
        let height = cache.count(row) as f32 * row_h;
        let rect = Rect::from_min_size(
            pos2(origin.x, origin.y + start_visual as f32 * row_h),
            vec2(width, height),
        );
        let resp = ui.interact(
            rect,
            ui.id().with(("wrap-row", row)),
            Sense::click_and_drag(),
        );
        draw_wrapped_row(
            ui, session, view, context, row, rect, &resp, row_h, gutter_w, cols, font_size, find,
            row_cache, out,
        );
        row += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_row(
    ui: &mut egui::Ui,
    session: &Session,
    view: ViewId,
    context: &ContextRows,
    idx: usize,
    rect: Rect,
    resp: &egui::Response,
    row_h: f32,
    gutter_w: f32,
    cols: usize,
    font_size: f32,
    find: Option<&SearchMatcher>,
    row_cache: &mut RowCache,
    out: &mut Response,
) {
    let Some(lr) = context.line(session, view, idx) else {
        return;
    };
    let text: &str = &session.line_text(lr);
    let paint = row_cache.paint(session, lr, find);
    let row_style = paint.style;
    let base_color = paint.base_color;
    let spans = paint.spans.as_slice();

    let stripe = if idx % 2 == 0 {
        theme::p().row_even
    } else {
        theme::p().row_odd
    };
    let bg = row_style.bg.map(theme::color).unwrap_or(stripe);
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, bg);
    if out.selected == Some(lr) {
        painter.rect_filled(rect, 0.0, theme::p().selected_row);
    } else if resp.hovered() {
        painter.rect_filled(rect, 0.0, theme::p().hover);
    }
    painter.rect_filled(
        Rect::from_min_size(rect.left_top(), vec2(3.0, rect.height())),
        egui::Rounding {
            nw: 0.0,
            sw: 0.0,
            ne: 1.5,
            se: 1.5,
        },
        theme::doc_color(lr.doc),
    );

    let bookmark_center = pos2(rect.left() + 15.0, rect.top() + row_h * 0.5);
    if session.is_bookmarked(lr) {
        painter.circle_stroke(
            bookmark_center,
            6.5,
            Stroke::new(1.0_f32, theme::p().bookmark.gamma_multiply(0.35)),
        );
        painter.circle_filled(
            bookmark_center,
            3.5,
            session
                .note(lr)
                .and_then(|n| n.color)
                .map(theme::color)
                .unwrap_or(theme::p().bookmark),
        );
    } else if resp.hovered() {
        painter.circle_stroke(
            bookmark_center,
            4.0,
            Stroke::new(1.0_f32, theme::p().border),
        );
    }

    painter.line_segment(
        [
            pos2(rect.left() + gutter_w - 4.0, rect.top()),
            pos2(rect.left() + gutter_w - 4.0, rect.bottom()),
        ],
        Stroke::new(1.0_f32, theme::p().border_soft),
    );

    painter.text(
        pos2(rect.left() + gutter_w - 8.0, rect.top() + row_h * 0.5),
        Align2::RIGHT_CENTER,
        {
            let number = if out.numbers {
                (lr.line as usize + 1).to_string()
            } else {
                String::new()
            };
            if out.delta {
                let prev = idx
                    .checked_sub(1)
                    .and_then(|i| context.line(session, view, i));
                format!("{}  {number}", crate::columns::delta(session, lr, prev))
            } else {
                number
            }
        },
        FontId::monospace(font_size - 1.0),
        if out.selected == Some(lr) {
            theme::p().accent_strong
        } else {
            theme::p().faint
        },
    );

    let segments = wrap_segments(text, cols);
    let font = FontId::monospace(font_size);
    let selection = out.selection;
    let mut galleys = Vec::with_capacity(segments.len());
    for (seg, (start, end)) in segments.iter().copied().enumerate() {
        let y = rect.top() + seg as f32 * row_h + 1.0;
        let text_pos = pos2(rect.left() + gutter_w, y);
        if let Some(sel) = selection {
            if let Some((from, to)) = sel.row_range(idx) {
                let from = floor_boundary(text, from.clamp(start, end));
                let to = floor_boundary(text, to.clamp(start, end));
                if from < to {
                    let x0 = text_width(ui, &text[start..from], &font, base_color);
                    let x1 = text_width(ui, &text[start..to], &font, base_color);
                    painter.rect_filled(
                        Rect::from_min_max(
                            pos2(text_pos.x + x0, y),
                            pos2(text_pos.x + x1, y + row_h - 2.0),
                        ),
                        0.0,
                        theme::p().selection,
                    );
                }
            }
        }
        let mut local = Vec::new();
        let segment = &text[start..end];
        for span in spans {
            if let Some(mapped) = span_in_slice(segment, start, end, span) {
                local.push(mapped);
            }
        }
        let job = styled_job(segment, base_color, row_style.bold, &local, font_size);
        let galley = ui.fonts(|fonts| fonts.layout_job(job));
        painter.galley(text_pos, galley.clone(), base_color);
        galleys.push((text_pos, galley, start, end));
    }

    if resp.clicked() || resp.double_clicked() {
        out.selected = Some(lr);
    }
    let gutter_cut = rect.left() + gutter_w;
    if gutter(ui, resp, rect, gutter_w, context, view, idx, lr, out) {
        return;
    }
    let byte_at = |pointer: egui::Pos2| -> usize {
        if pointer.x <= gutter_cut || galleys.is_empty() {
            return 0;
        }
        let seg_idx =
            (((pointer.y - rect.top()) / row_h).floor().max(0.0) as usize).min(galleys.len() - 1);
        let (seg_pos, galley, seg_start, seg_end) = &galleys[seg_idx];
        let local = vec2(pointer.x - seg_pos.x, pointer.y - seg_pos.y);
        let char_idx = galley.cursor_from_pos(local).ccursor.index;
        seg_start + byte_of_char(&text[*seg_start..*seg_end], char_idx)
    };
    let mut menu_word = None;
    if let Some(pointer) = resp.interact_pointer_pos() {
        if resp.clicked() && pointer.x < rect.left() + 6.0 + 16.0 {
            out.toggle_bookmark = Some(lr);
        }
        if pointer.x > gutter_cut && !galleys.is_empty() {
            let seg_idx =
                (((pointer.y - rect.top()) / row_h).floor() as usize).min(galleys.len() - 1);
            let (text_pos, galley, seg_start, _) = &galleys[seg_idx];
            let local = vec2(pointer.x - text_pos.x, pointer.y - text_pos.y);
            let char_idx = galley.cursor_from_pos(local).ccursor.index;
            let global_char = text[..*seg_start].chars().count() + char_idx;
            if resp.double_clicked() {
                if let Some(word) = word_at_char(text, global_char) {
                    out.highlight = Some((lr, word.to_string()));
                }
            }
            if resp.secondary_clicked() {
                menu_word = word_at_char(text, global_char).map(str::to_string);
            }
        }
        if resp.drag_started() {
            let origin = ui
                .input(|input| input.pointer.press_origin())
                .unwrap_or(pointer);
            if origin.x <= gutter_cut {
                begin_drag(ui, DragMode::Lines);
                out.selection = Some(line_selection(idx, idx));
            } else {
                begin_drag(ui, DragMode::Text);
                out.selection = Some(Selection::new(idx, byte_at(origin)));
            }
        }
        if resp.triple_clicked() && pointer.x > gutter_cut {
            out.selection = Some(line_selection(idx, idx));
        } else if resp.clicked() && !resp.double_clicked() && !resp.triple_clicked() {
            let shift = ui.input(|input| input.modifiers.shift);
            if shift {
                let anchor = out
                    .selection
                    .map(|sel| (sel.anchor_row, sel.anchor_byte))
                    .unwrap_or((idx, byte_at(pointer)));
                out.selection = Some(Selection {
                    anchor_row: anchor.0,
                    anchor_byte: anchor.1,
                    focus_row: idx,
                    focus_byte: byte_at(pointer),
                });
            } else if pointer.x > rect.left() + 6.0 + 16.0 && pointer.x <= gutter_cut {
                out.selection = Some(line_selection(idx, idx));
            } else if pointer.x > gutter_cut {
                out.selection = None;
            }
        }
    }
    extend_drag(ui, rect, idx, out, byte_at);
    row_context_menu(
        ui,
        resp,
        session,
        lr,
        idx,
        text,
        menu_word,
        None,
        out.selection,
        out,
    );
}

fn text_width(ui: &egui::Ui, text: &str, font: &FontId, color: Color32) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    ui.fonts(|fonts| {
        fonts
            .layout_no_wrap(text.to_string(), font.clone(), color)
            .size()
            .x
    })
}

fn char_cells(ch: char) -> usize {
    ch.width().unwrap_or(0)
}

fn wrap_segments(text: &str, cols: usize) -> Vec<(usize, usize)> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut width = 0usize;
    for (idx, ch) in text.char_indices() {
        let cells = char_cells(ch);
        if width > 0 && width + cells > cols {
            segments.push((start, idx));
            start = idx;
            width = 0;
        }
        width += cells;
    }
    segments.push((start, text.len()));
    segments
}

fn wrap_count(text: &str, cols: usize) -> usize {
    if text.is_empty() {
        return 1;
    }
    let mut lines = 1usize;
    let mut width = 0usize;
    for ch in text.chars() {
        let cells = char_cells(ch);
        if width > 0 && width + cells > cols {
            lines += 1;
            width = 0;
        }
        width += cells;
    }
    lines
}

fn byte_of_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

fn append_find_spans(text: &str, matcher: &SearchMatcher, out: &mut Vec<StyledSpan>) {
    let mut ranges = Vec::new();
    matcher.find_all(text, &mut ranges);
    for (start, end) in ranges {
        let style = TextStyle {
            bg: Some(theme::p().find_bg),
            ..Default::default()
        };
        if let Some(span) = StyledSpan::new(start, end, style) {
            out.push(span);
        }
    }
}

/// Builds the styled layout for one line. Spans must lie on char boundaries of
/// `text`; `RowCache` normalizes them once when it decorates a row.
fn styled_job(
    text: &str,
    base_color: Color32,
    base_bold: bool,
    spans: &[StyledSpan],
    font_size: f32,
) -> LayoutJob {
    let font = FontId::monospace(font_size);
    let bold_font = FontId::new(font_size, FontFamily::Name("mono-bold".into()));

    let mut cuts = Vec::with_capacity(spans.len() * 2 + 2);
    cuts.push(0);
    cuts.push(text.len());
    for span in spans {
        if span.start < span.end {
            cuts.push(span.start);
            cuts.push(span.end);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        let mut format = TextFormat {
            font_id: if base_bold {
                bold_font.clone()
            } else {
                font.clone()
            },
            color: base_color,
            ..Default::default()
        };
        for span in spans.iter() {
            if span.start <= start && span.end >= end {
                if let Some(fg) = span.style.fg {
                    format.color = theme::ink(fg);
                }
                if let Some(bg) = span.style.bg {
                    format.background = theme::color(bg);
                }
                if span.style.bold {
                    format.font_id = bold_font.clone();
                }
            }
        }
        job.append(&text[start..end], 0.0, format);
    }
    job
}

/// Maps a line-absolute span onto a cell or wrap slice. Spans that end before
/// the slice, or start after it, are skipped. Subtracting those offsets used
/// to overflow when the column view painted a later cell.
fn span_in_slice(
    slice: &str,
    slice_start: usize,
    slice_end: usize,
    span: &StyledSpan,
) -> Option<StyledSpan> {
    let from_abs = span.start.max(slice_start);
    let to_abs = span.end.min(slice_end);
    if from_abs >= to_abs {
        return None;
    }
    let from = floor_boundary(slice, from_abs - slice_start);
    let to = floor_boundary(slice, to_abs - slice_start);
    StyledSpan::new(from, to, span.style)
}

fn floor_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use neolog_core::matcher::SearchOptions;
    use neolog_core::plugin::PluginRegistry;
    use neolog_core::style::Rgb;
    use neolog_core::style::{HighlightRule, RuleScope, TextStyle};
    use neolog_plugins::builtin_plugins;

    fn session_with(text: &str) -> (Session, LineRef) {
        let mut session = Session::new(PluginRegistry::new(builtin_plugins()));
        let doc = session.open_text("cache.log", text);
        let view = session.create_doc_view(doc).unwrap();
        let lr = session.line_ref(view, 0).unwrap();
        (session, lr)
    }

    #[test]
    fn large_layout_uses_latest_width_and_stats_survive_unrelated_marks() {
        let n = crate::jobs::LARGE + 5;
        let (mut s, lr) = session_with(&"ERROR example message\n".repeat(n));
        let v = s.roots()[0];
        let mut wrap = WrapCache::default();
        let mut fold = FoldCache::default();
        fold.context.ensure(&s, v);
        let ctx = egui::Context::default();
        let mut stats = crate::stats::StatsCache::default();
        let mut ready = false;
        let start = std::time::Instant::now();
        let mut first = true;
        while !ready {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if first {
                        wrap.ready(ui, &s, v, 5, &fold.context, false);
                        first = false;
                    }
                    let w = wrap.ready(ui, &s, v, 80, &fold.context, false);
                    let f = fold.ready(ui, &s, v, &Preferences::default());
                    let levels = crate::stats::cached_levels(&mut stats, &s, v, ctx);
                    ready = w && f && levels.iter().sum::<usize>() == n;
                });
            });
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert_eq!(wrap.counts, vec![1; n]);
        assert_eq!(fold.total, n);
        s.toggle_bookmark(lr);
        assert_eq!(
            crate::stats::cached_levels(&mut stats, &s, v, &ctx)
                .iter()
                .sum::<usize>(),
            n
        );
    }

    #[test]
    fn span_before_a_column_cell_is_skipped() {
        let style = TextStyle {
            fg: Some(Rgb::new(200, 80, 80)),
            ..TextStyle::default()
        };
        let severity = StyledSpan::new(0, 5, style).unwrap();
        let message = "timeout while waiting";
        assert!(span_in_slice(message, 20, 20 + message.len(), &severity).is_none());

        let mapped = span_in_slice("ROR timeout", 2, 13, &severity).unwrap();
        assert_eq!((mapped.start, mapped.end), (0, 3));
    }

    #[test]
    fn paint_cache_reuses_rows_until_revision_changes() {
        let (mut session, lr) = session_with("ERROR boom\n");
        let mut cache = RowCache::default();
        cache.begin(&session, 13.5, None);
        let spans = cache.paint(&session, lr, None).spans.len();
        assert!(spans >= 1, "generic plugin decorates the severity keyword");

        cache.begin(&session, 13.5, None);
        cache.paint(&session, lr, None);
        assert_eq!(cache.rows.len(), 1);

        session.add_rule(HighlightRule::plain(
            "boom",
            RuleScope::Global,
            "boom",
            false,
            TextStyle {
                fg: Some(Rgb(1, 2, 3)),
                ..Default::default()
            },
            None,
        ));
        cache.begin(&session, 13.5, None);
        assert!(cache.rows.is_empty());
        assert!(cache.paint(&session, lr, None).spans.len() > spans);
    }

    #[test]
    fn paint_cache_tracks_find_query_and_font_size() {
        let (session, lr) = session_with("alpha beta alpha\n");
        let matcher = SearchMatcher::build("alpha", SearchOptions::default())
            .unwrap()
            .unwrap();
        let mut cache = RowCache::default();
        cache.begin(&session, 13.5, Some(&matcher));
        assert_eq!(cache.paint(&session, lr, Some(&matcher)).spans.len(), 2);

        cache.begin(&session, 13.5, None);
        assert!(cache.rows.is_empty());
        assert_eq!(cache.paint(&session, lr, None).spans.len(), 0);

        cache.begin(&session, 18.0, None);
        assert!(cache.rows.is_empty());
    }

    #[test]
    fn line_selection_covers_whole_rows_both_directions() {
        let down = line_selection(2, 4);
        for row in 2..=4 {
            assert_eq!(down.row_range(row), Some((0, usize::MAX)));
        }
        assert_eq!(down.row_range(1), None);
        assert_eq!(down.row_range(5), None);

        let up = line_selection(4, 2);
        for row in 2..=4 {
            assert_eq!(up.row_range(row), Some((0, usize::MAX)));
        }
        assert_eq!(up.row_range(1), None);
        assert_eq!(up.row_range(5), None);

        let single = line_selection(3, 3);
        assert_eq!(single.row_range(3), Some((0, usize::MAX)));
        assert!(!single.is_empty());
    }
}

#[cfg(test)]
mod reading_tests {
    use super::*;
    fn sample() -> (Session, ViewId) {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let d=s.open_text("events.log","2026-10-01 10:00:00 INFO start\n2026-10-01 10:00:01 ERROR 中文 timeout\nTraceback:\n  File \"a.py\" line 12\n2026-10-01 10:00:02 INFO retry 1\n2026-10-01 10:00:03 INFO retry 2\n");
        let v = s.create_doc_view(d).unwrap();
        (s, v)
    }
    #[test]
    fn fold_stacks_and_templates_independently() {
        let (s, v) = sample();
        let mut cache = FoldCache::default();
        cache.context.ensure(&s, v);
        let mut p = Preferences::default();
        cache.ensure(&s, v, &p);
        assert_eq!(cache.count, 3);
        assert!(cache.entry(1).stack);
        for (idx, source) in [0, 1, 4].into_iter().enumerate() {
            assert_eq!(cache.entry(idx).row, source);
            assert_eq!(cache.entry_of_row(source), idx);
        }
        cache.all(true);
        cache.ensure(&s, v, &p);
        assert_eq!(cache.count, 6);
        cache.all(false);
        cache.ensure(&s, v, &p);
        cache.toggle(1);
        assert_eq!(cache.count, 5);
        p.templates = false;
        cache.ensure(&s, v, &p);
        assert_eq!(cache.count, 4);
        p.stacks = false;
        cache.ensure(&s, v, &p);
        assert_eq!(cache.count, 6);
    }
    #[test]
    fn filtered_gutter_click_and_all_renderers() {
        let (mut s, v) = sample();
        let child = s.fork_view(v, "timeout").unwrap();
        let mut prefs = Preferences::default();
        let mut wrap = WrapCache::default();
        let mut fold = FoldCache::default();
        let mut columns = ColumnsCache::default();
        let mut rows = RowCache::default();
        let ctx = egui::Context::default();
        let pos = pos2(37., 15.);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for (mode, events) in [
            (0, vec![]),
            (0, vec![egui::Event::PointerMoved(pos), button(true)]),
            (0, vec![button(false)]),
            (1, vec![]),
            (2, vec![]),
            (3, vec![]),
        ] {
            let click = events.len() == 1;
            let mut result = None;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(440., 230.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        result = Some(show(
                            ui,
                            &s,
                            child,
                            Options {
                                result_links: false,
                                prefs: &mut prefs,
                                selected: None,
                                scroll: None,
                                selection: None,
                                wrap: mode == 1,
                                fold: mode == 2,
                                columns: mode == 3,
                                font_size: 13.,
                                find: None,
                            },
                            &mut wrap,
                            &mut fold,
                            &mut columns,
                            &mut rows,
                        ));
                    });
                },
            );
            if click {
                let Some(RowAction::Context(lr, a, b)) = result.unwrap().action else {
                    panic!("gutter did not respond")
                };
                fold.context.request(child, lr, a, b);
            }
        }
        assert_eq!(fold.context.len(&s, child), 6);
    }
}
