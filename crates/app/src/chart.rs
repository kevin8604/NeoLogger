use egui::{pos2, vec2, Color32, Rect, Sense, Stroke, Ui};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlotPoint {
    pub time_ns: i64,
    pub value: f64,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub struct PlotSeries {
    pub name: String,
    pub color: Color32,
    pub points: Vec<PlotPoint>,
}

#[derive(Default)]
pub struct ChartState {
    pub view: Option<(i64, i64)>,
    pub cursor_ns: Option<i64>,
    pub cursor_line: Option<usize>,
    pub selection: Option<(i64, i64)>,
    pinned: Option<(i64, usize)>,
    last_click: Option<egui::Pos2>,
    cache: PlotCache,
}

#[derive(Default)]
struct PlotCache {
    source: Option<Arc<Vec<PlotSeries>>>,
    order: Vec<Vec<usize>>,
    full: Option<TimeAxis>,
    view_key: Option<(i128, i128, usize)>,
    sampled: Vec<Vec<PlotPoint>>,
    series_bounds: Vec<Option<(f64, f64)>>,
    visible_bounds: Option<(f64, f64)>,
    visible_times: bool,
}

impl PlotCache {
    fn prepare(&mut self, series: &Arc<Vec<PlotSeries>>, left: f32, width: f32) {
        if self
            .source
            .as_ref()
            .is_some_and(|source| Arc::ptr_eq(source, series))
        {
            return;
        }
        self.source = Some(series.clone());
        self.order = series.iter().map(time_order).collect();
        self.full = full_axis(series, left, width);
        self.view_key = None;
        self.sampled.clear();
        self.series_bounds.clear();
        self.visible_bounds = None;
        self.visible_times = false;
    }

    fn update_visible(&mut self, series: &[PlotSeries], axis: TimeAxis, max_points: usize) {
        let key = (axis.start, axis.end, max_points);
        if self.view_key == Some(key) {
            return;
        }
        self.view_key = Some(key);
        self.sampled.clear();
        self.series_bounds.clear();
        self.visible_bounds = None;
        self.visible_times = false;
        for (series, order) in series.iter().zip(&self.order) {
            let first =
                order.partition_point(|&index| (series.points[index].time_ns as i128) < axis.start);
            let last =
                order.partition_point(|&index| (series.points[index].time_ns as i128) < axis.end);
            let visible: Vec<_> = order[first..last]
                .iter()
                .map(|&index| series.points[index])
                .collect();
            if !visible.is_empty() {
                self.visible_times = true;
            }
            let mut series_bounds = None;
            for point in &visible {
                let bounds = self
                    .visible_bounds
                    .get_or_insert((point.value, point.value));
                bounds.0 = bounds.0.min(point.value);
                bounds.1 = bounds.1.max(point.value);
                let bounds = series_bounds.get_or_insert((point.value, point.value));
                bounds.0 = bounds.0.min(point.value);
                bounds.1 = bounds.1.max(point.value);
            }
            self.series_bounds.push(series_bounds);
            self.sampled
                .push(downsample_range(&visible, axis.start, axis.end, max_points));
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlotOptions {
    pub threshold: Option<f64>,
    pub normalize: bool,
    pub height: f32,
}

#[derive(Debug, PartialEq)]
pub enum PlotAction {
    Jump(usize),
    SelectRange(i64, i64),
}

impl ChartState {
    pub fn set_cursor(&mut self, time_ns: i64, line: usize) {
        self.pinned = Some((time_ns, line));
        self.cursor_ns = Some(time_ns);
        self.cursor_line = Some(line);
    }

    pub fn clear_cursor(&mut self) {
        self.pinned = None;
        self.cursor_ns = None;
        self.cursor_line = None;
    }

    pub fn reset_view(&mut self) {
        self.view = None;
    }

    pub fn zoom_out(&mut self) {
        let Some((start, end)) = self.view else {
            return;
        };
        let padding: i128 = if start == end {
            1
        } else {
            (end as i128 - start as i128 + 1) / 2
        };
        self.view = Some((
            clamp_i64(start as i128 - padding),
            clamp_i64(end as i128 + padding),
        ));
    }
}

#[derive(Clone, Copy)]
struct TimeAxis {
    start: i128,
    end: i128,
    left: f32,
    width: f32,
}

impl TimeAxis {
    fn new(start: i128, end: i128, left: f32, width: f32) -> Self {
        let width = if width.is_finite() {
            width.max(0.0)
        } else {
            0.0
        };
        Self {
            start,
            end: if end > start { end } else { start + 1 },
            left,
            width,
        }
    }

    fn x_for(&self, time_ns: i64) -> f32 {
        if self.width == 0.0 {
            return self.left;
        }
        let offset = (time_ns as i128 - self.start).max(0);
        let span = self.end - self.start;
        let ratio = offset.min(span) as f64 / span as f64;
        self.left + ratio as f32 * self.width
    }

    fn ns_for(&self, px: f32) -> i64 {
        if self.width == 0.0 || !px.is_finite() {
            return clamp_i64(self.start);
        }
        let ratio = ((px - self.left) / self.width).clamp(0.0, 1.0) as f64;
        let span = self.end - self.start;
        let offset = if ratio == 0.5 {
            span / 2
        } else {
            (span as f64 * ratio) as i128
        };
        clamp_i64((self.start + offset).min(self.end - 1))
    }
}

fn clamp_i64(value: i128) -> i64 {
    value.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[cfg(test)]
pub fn downsample(
    points: &[PlotPoint],
    start_ns: i64,
    end_ns: i64,
    max_points: usize,
) -> Vec<PlotPoint> {
    downsample_range(points, start_ns as i128, end_ns as i128, max_points)
}

fn downsample_range(
    points: &[PlotPoint],
    start_ns: i128,
    end_ns: i128,
    max_points: usize,
) -> Vec<PlotPoint> {
    if end_ns <= start_ns {
        return Vec::new();
    }
    let filtered: Vec<_> = points
        .iter()
        .copied()
        .filter(|point| {
            point.value.is_finite()
                && point.time_ns as i128 >= start_ns
                && (point.time_ns as i128) < end_ns
        })
        .collect();
    if max_points == 0 || filtered.len() <= max_points {
        return filtered;
    }
    if max_points == 1 {
        return filtered
            .into_iter()
            .min_by(|a, b| a.value.total_cmp(&b.value))
            .into_iter()
            .collect();
    }

    let bucket_count = max_points / 2;
    let span = (end_ns - start_ns) as u128;
    let mut buckets: Vec<Option<(usize, usize)>> = vec![None; bucket_count];
    for (index, point) in filtered.iter().enumerate() {
        let bucket =
            (((point.time_ns as i128 - start_ns) as u128 * bucket_count as u128) / span) as usize;
        let slot = &mut buckets[bucket.min(bucket_count - 1)];
        match *slot {
            None => *slot = Some((index, index)),
            Some((min_index, max_index)) => {
                let (min_index, max_index) = if point.value < filtered[min_index].value {
                    (index, max_index)
                } else if point.value > filtered[max_index].value {
                    (min_index, index)
                } else {
                    (min_index, max_index)
                };
                *slot = Some((min_index, max_index));
            }
        }
    }

    let mut selected: Vec<_> = buckets
        .into_iter()
        .flatten()
        .flat_map(|(min_index, max_index)| [min_index, max_index])
        .collect();
    selected.sort_unstable();
    selected.dedup();
    selected.into_iter().map(|index| filtered[index]).collect()
}

#[derive(Clone, Copy)]
struct Cursor<'a> {
    point: &'a PlotPoint,
    series: &'a PlotSeries,
}

#[derive(Clone, Copy, Default)]
struct DragState {
    active: bool,
    suppress_click: bool,
    selecting: bool,
    anchor_ns: i64,
}

const LEFT_GUTTER: f32 = 52.0;
const TOP_GUTTER: f32 = 18.0;
const BOTTOM_GUTTER: f32 = 24.0;

#[cfg(test)]
pub fn show(
    ui: &mut Ui,
    series: &[PlotSeries],
    state: &mut ChartState,
    options: PlotOptions,
) -> Option<PlotAction> {
    show_impl(ui, series, state, options, None, None)
}

pub fn show_shared(
    ui: &mut Ui,
    series: &Arc<Vec<PlotSeries>>,
    state: &mut ChartState,
    options: PlotOptions,
) -> Option<PlotAction> {
    show_impl(ui, series, state, options, Some(series), None)
}

pub struct SnapshotOverlay<'a> {
    pub gaps: &'a [Vec<u32>],
    pub labels: &'a [Vec<String>],
    pub anchors: [Option<i64>; 2],
    pub bounds: &'a [[Option<f64>; 2]],
}
pub fn show_snapshot(
    ui: &mut Ui,
    series: &Arc<Vec<PlotSeries>>,
    state: &mut ChartState,
    options: PlotOptions,
    overlay: SnapshotOverlay<'_>,
) -> Option<PlotAction> {
    show_impl(ui, series, state, options, Some(series), Some(overlay))
}

fn show_impl(
    ui: &mut Ui,
    series: &[PlotSeries],
    state: &mut ChartState,
    options: PlotOptions,
    shared: Option<&Arc<Vec<PlotSeries>>>,
    overlay: Option<SnapshotOverlay<'_>>,
) -> Option<PlotAction> {
    let labels = overlay.as_ref().map(|o| o.labels);
    let height = if options.height.is_finite() {
        options.height.max(1.0)
    } else {
        160.0
    };
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width().max(1.0), height),
        Sense::click_and_drag(),
    );
    let plot_rect = Rect::from_min_size(
        pos2(
            rect.left() + LEFT_GUTTER.min(rect.width()),
            rect.top() + TOP_GUTTER.min(rect.height()),
        ),
        vec2(
            (rect.width() - LEFT_GUTTER).max(1.0),
            (rect.height() - TOP_GUTTER - BOTTOM_GUTTER).max(1.0),
        ),
    );
    let mut cache = std::mem::take(&mut state.cache);
    if let Some(shared) = shared {
        cache.prepare(shared, plot_rect.left(), plot_rect.width());
    } else {
        cache.order = series.iter().map(time_order).collect();
        cache.full = full_axis(series, plot_rect.left(), plot_rect.width());
    }
    let visuals = ui.visuals().clone();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, visuals.panel_fill);
    painter.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0_f32, visuals.widgets.noninteractive.bg_stroke.color),
    );

    let Some(full_axis) = cache.full else {
        state.cache = PlotCache::default();
        state.clear_cursor();
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "暂无时序数据",
            egui::FontId::proportional(13.0),
            visuals.text_color(),
        );
        return None;
    };
    // Cached time bounds survive dock resize and maximize, screen coordinates do not.
    let full_axis = TimeAxis::new(
        full_axis.start,
        full_axis.end,
        plot_rect.left(),
        plot_rect.width(),
    );
    let mut axis = state
        .view
        .map(|(start, end)| axis_from_view(start, end, plot_rect))
        .unwrap_or(full_axis);
    let mut action = None;

    let scroll = if response.hovered() {
        ui.input(|input| input.smooth_scroll_delta.y)
    } else {
        0.0
    };
    if scroll != 0.0 {
        if let Some(pointer) = response.hover_pos().filter(|pos| plot_rect.contains(*pos)) {
            // The dock also scrolls. A wheel event over the plot belongs to zoom.
            ui.input_mut(|i| i.smooth_scroll_delta.y = 0.);
            let ratio = (pointer.x - plot_rect.left()) / plot_rect.width();
            let factor = (scroll * 0.002).exp().clamp(0.05, 20.0);
            axis = zoom_axis(axis, full_axis.start, full_axis.end, ratio, factor as f64);
        }
    }

    let mut drag = ui
        .data(|data| data.get_temp::<DragState>(response.id))
        .unwrap_or_default();
    let (pointer_down, shift, press_origin) = ui.input(|input| {
        (
            input.pointer.primary_down(),
            input.modifiers.shift,
            input.pointer.press_origin(),
        )
    });
    let pointer = response.interact_pointer_pos();
    if pointer_down && !drag.active {
        drag.active = true;
        drag.suppress_click = shift;
    }
    if response.drag_started_by(egui::PointerButton::Primary) {
        drag.selecting = shift || drag.suppress_click;
        drag.anchor_ns = press_origin
            .or(pointer)
            .map(|pos| axis.ns_for(pos.x))
            .unwrap_or(axis.ns_for(plot_rect.left()));
    }
    let mut dragged_selection = None;
    if drag.selecting && (response.dragged() || response.drag_stopped()) {
        if let Some(pos) = pointer {
            state.selection = selected_range(drag.anchor_ns, axis.ns_for(pos.x));
            dragged_selection = state.selection;
        }
    } else if response.dragged_by(egui::PointerButton::Primary) {
        axis = pan_axis(
            axis,
            full_axis.start,
            full_axis.end,
            response.drag_delta().x,
        );
    }
    if response.drag_stopped_by(egui::PointerButton::Primary) && drag.selecting {
        action = dragged_selection.map(|(start, end)| PlotAction::SelectRange(start, end));
    }
    let suppress_click = drag.suppress_click || drag.selecting;
    if !pointer_down {
        drag = DragState::default();
    }
    ui.data_mut(|data| {
        if drag.active {
            data.insert_temp(response.id, drag);
        } else {
            data.remove::<DragState>(response.id);
        }
    });

    let max_points = (plot_rect.width().ceil() as usize).saturating_mul(2).max(2);
    cache.update_visible(series, axis, max_points);
    let bounds = cache.visible_bounds;
    let visible_times = cache.visible_times;
    let plot_painter = painter.with_clip_rect(rect);
    draw_grid(
        &plot_painter,
        plot_rect,
        axis,
        bounds,
        options.normalize,
        &visuals,
    );
    if let Some((start, end)) = state.selection.filter(|range| range.0 < range.1) {
        let selection_rect = plot_rect.intersect(Rect::from_x_y_ranges(
            axis.x_for(start)..=axis.x_for(end),
            plot_rect.top()..=plot_rect.bottom(),
        ));
        if selection_rect.width() > 0.0 && selection_rect.height() > 0.0 {
            plot_painter.rect_filled(
                selection_rect,
                0.0,
                egui::Color32::from_rgba_unmultiplied(
                    visuals.selection.bg_fill.r(),
                    visuals.selection.bg_fill.g(),
                    visuals.selection.bg_fill.b(),
                    70,
                ),
            );
            plot_painter.rect_stroke(
                selection_rect,
                0.0,
                Stroke::new(1.0_f32, visuals.selection.stroke.color),
            );
        }
    }

    for (index, ((series, points), series_bounds)) in series
        .iter()
        .zip(&cache.sampled)
        .zip(&cache.series_bounds)
        .enumerate()
    {
        let (Some(series_bounds), Some(all_bounds)) = (*series_bounds, bounds) else {
            continue;
        };
        if let Some(limits) = overlay.as_ref().and_then(|o| o.bounds.get(index)) {
            let (low, high) = if options.normalize {
                series_bounds
            } else {
                all_bounds
            };
            for bound in limits.iter().flatten().filter(|&&v| v >= low && v <= high) {
                let ratio = plot_ratio(*bound, series_bounds, all_bounds, options.normalize);
                let y = plot_rect.bottom() - ratio as f32 * plot_rect.height();
                plot_painter.hline(
                    plot_rect.x_range(),
                    y,
                    Stroke::new(1_f32, series.color.gamma_multiply(0.6)),
                );
                plot_painter.text(
                    pos2(plot_rect.right() - 3., y),
                    egui::Align2::RIGHT_BOTTOM,
                    format!("阈值 {}", axis_value(*bound)),
                    egui::FontId::proportional(11.),
                    series.color,
                );
            }
        }
        let gaps = overlay
            .as_ref()
            .and_then(|o| o.gaps.get(index))
            .map_or(&[][..], Vec::as_slice);
        let mut start = 0;
        for end in 1..=points.len() {
            if end < points.len() {
                let before = points[end - 1].line;
                let after = points[end].line;
                if !gaps
                    .get(gaps.partition_point(|&r| r as usize <= before))
                    .is_some_and(|&r| (r as usize) < after)
                {
                    continue;
                }
            }
            let points = &points[start..end];
            start = end;
            let screen_points: Vec<_> = points
                .iter()
                .map(|point| {
                    let ratio =
                        plot_ratio(point.value, series_bounds, all_bounds, options.normalize);
                    pos2(
                        axis.x_for(point.time_ns),
                        plot_rect.bottom() - ratio as f32 * plot_rect.height(),
                    )
                })
                .collect();
            let screen_points = if labels
                .and_then(|l| l.get(index))
                .is_some_and(|l| !l.is_empty())
            {
                let mut steps = Vec::new();
                for (i, &p) in screen_points.iter().enumerate() {
                    if i > 0 {
                        steps.push(pos2(p.x, screen_points[i - 1].y))
                    }
                    steps.push(p);
                }
                steps
            } else {
                screen_points
            };
            if screen_points.len() == 1 {
                plot_painter.circle_filled(screen_points[0], 2.5, series.color);
            } else if screen_points.len() > 1 {
                plot_painter.add(egui::Shape::line(
                    screen_points,
                    Stroke::new(1.5_f32, series.color),
                ));
            }
        }
    }

    if let Some(threshold) = options.threshold.filter(|value| value.is_finite()) {
        for (index, ratio) in threshold_ratios(
            Some(threshold),
            &cache
                .series_bounds
                .iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>(),
            options.normalize,
        )
        .into_iter()
        .enumerate()
        {
            if !options.normalize && index > 0 {
                break;
            }
            if let Some(ratio) = ratio.filter(|ratio| ratio.is_finite()) {
                let y = plot_rect.bottom() - ratio.clamp(0.0, 1.0) as f32 * plot_rect.height();
                let color = egui::Color32::from_rgb(245, 183, 77);
                plot_painter.line_segment(
                    [pos2(plot_rect.left(), y), pos2(plot_rect.right(), y)],
                    Stroke::new(1.0_f32, color),
                );
                if index == 0 {
                    plot_painter.text(
                        pos2(plot_rect.right() - 4.0, y - 4.0),
                        egui::Align2::RIGHT_BOTTOM,
                        format!("阈值 {}", axis_value(threshold)),
                        egui::FontId::proportional(10.0),
                        color,
                    );
                }
            }
        }
    }

    if let Some(overlay) = &overlay {
        for (i, time) in overlay.anchors.iter().enumerate() {
            if let Some(t) = time.filter(|&t| (axis.start..axis.end).contains(&(t as i128))) {
                let x = axis.x_for(t);
                let color = if i == 0 {
                    crate::theme::p().bookmark
                } else {
                    crate::theme::p().accent_strong
                };
                plot_painter.vline(x, plot_rect.y_range(), Stroke::new(1.5_f32, color));
                plot_painter.text(
                    pos2(x, plot_rect.top()),
                    egui::Align2::CENTER_BOTTOM,
                    if i == 0 { "A" } else { "B" },
                    egui::FontId::proportional(12.),
                    color,
                );
            }
        }
    }
    let hover = response.hover_pos().filter(|pos| plot_rect.contains(*pos));
    let cursor = hover.and_then(|pos| {
        nearest_cursor_indexed(
            series,
            &cache.order,
            axis.ns_for(pos.x),
            axis.start,
            axis.end,
        )
    });
    if let Some(cursor) = cursor {
        state.cursor_ns = Some(cursor.point.time_ns);
        state.cursor_line = Some(cursor.point.line);
    } else if let Some((time_ns, line)) = state.pinned {
        state.cursor_ns = Some(time_ns);
        state.cursor_line = Some(line);
    } else {
        state.cursor_ns = None;
        state.cursor_line = None;
    }
    if let Some(time_ns) = state.cursor_ns {
        let x = axis.x_for(time_ns);
        plot_painter.line_segment(
            [pos2(x, plot_rect.top()), pos2(x, plot_rect.bottom())],
            Stroke::new(
                1.0_f32,
                egui::Color32::from_rgba_unmultiplied(
                    visuals.text_color().r(),
                    visuals.text_color().g(),
                    visuals.text_color().b(),
                    150,
                ),
            ),
        );
    }
    if !visible_times {
        painter.text(
            plot_rect.center(),
            egui::Align2::CENTER_CENTER,
            "可见范围暂无数据",
            egui::FontId::proportional(12.0),
            visuals.weak_text_color(),
        );
    }

    if axis.start == full_axis.start && axis.end == full_axis.end {
        state.view = None;
    } else {
        state.view = Some((clamp_i64(axis.start), clamp_i64(axis.end - 1)));
    }
    if response.clicked_by(egui::PointerButton::Primary) && !suppress_click {
        if let Some(pos) = pointer.filter(|pos| plot_rect.contains(*pos)) {
            if let Some(cursor) = nearest_cursor_indexed(
                series,
                &cache.order,
                axis.ns_for(pos.x),
                axis.start,
                axis.end,
            ) {
                state.set_cursor(cursor.point.time_ns, cursor.point.line);
                action = Some(PlotAction::Jump(cursor.point.line));
            }
        }
    }
    // egui counts successive clicks across widgets. Opening a chart then
    // immediately picking a sample must not be interpreted as a reset.
    if labels.is_some() && response.clicked() {
        if let Some(pos) = pointer {
            if response.double_clicked()
                && state.last_click.is_some_and(|prev| prev.distance(pos) < 6.)
            {
                state.reset_view();
                state.selection = None;
                action = None;
            }
            state.last_click = Some(pos);
        }
    }
    if let Some(cursor) = cursor {
        let t = cursor.point.time_ns;
        response.on_hover_ui(|ui| {
            ui.label(format!("{t} ns"));
            for (i, curve) in series.iter().enumerate() {
                let point = if std::ptr::eq(curve, cursor.series) {
                    *cursor.point
                } else if labels.is_some() {
                    // Inspector series are ordered by recording time. Show only
                    // coincident observations, without implying interpolation.
                    let end = curve.points.partition_point(|p| p.time_ns <= t);
                    let Some(point) = end
                        .checked_sub(1)
                        .map(|j| curve.points[j])
                        .filter(|p| p.time_ns == t)
                    else {
                        continue;
                    };
                    point
                } else {
                    continue;
                };
                let value = labels
                    .and_then(|l| l.get(i))
                    .and_then(|l| l.get(point.value as usize))
                    .cloned()
                    .unwrap_or_else(|| point.value.to_string());
                ui.colored_label(curve.color, format!("{} · {value}", curve.name));
            }
        });
    }
    state.cache = cache;
    action
}

fn axis_from_view(start: i64, end: i64, plot_rect: Rect) -> TimeAxis {
    let (mut start, mut end) = (start as i128, end as i128);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    if start == end {
        start = (start - 1).max(i64::MIN as i128);
        end = (end + 1).min(i64::MAX as i128);
    }
    TimeAxis::new(start, end + 1, plot_rect.left(), plot_rect.width())
}

fn full_axis(series: &[PlotSeries], left: f32, width: f32) -> Option<TimeAxis> {
    let (min, max) = data_bounds(series, i64::MIN as i128, i64::MAX as i128 + 1)?;
    let (start, end) = if min == max {
        let padding = (min.unsigned_abs() as i128 / 1024).max(1);
        (
            (min as i128 - padding).max(i64::MIN as i128),
            max as i128 + padding,
        )
    } else {
        (min as i128, max as i128)
    };
    Some(TimeAxis::new(start, end + 1, left, width))
}

fn data_bounds(series: &[PlotSeries], start: i128, end: i128) -> Option<(i64, i64)> {
    if end <= start {
        return None;
    }
    let mut min_time = i64::MAX;
    let mut max_time = i64::MIN;
    for series in series {
        for point in &series.points {
            let time = point.time_ns as i128;
            if !point.value.is_finite() || time < start || time >= end {
                continue;
            }
            min_time = min_time.min(point.time_ns);
            max_time = max_time.max(point.time_ns);
        }
    }
    (min_time <= max_time).then_some((min_time, max_time))
}

fn time_order(series: &PlotSeries) -> Vec<usize> {
    let mut order: Vec<_> = series
        .points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| point.value.is_finite().then_some(index))
        .collect();
    order.sort_by_key(|&index| series.points[index].time_ns);
    order
}

fn nearest_cursor_indexed<'a>(
    series: &'a [PlotSeries],
    orders: &[Vec<usize>],
    time_ns: i64,
    start: i128,
    end: i128,
) -> Option<Cursor<'a>> {
    if end <= start {
        return None;
    }
    let mut nearest: Option<(i128, usize, usize, Cursor<'a>)> = None;
    for (series_index, (series, order)) in series.iter().zip(orders).enumerate() {
        let first = order.partition_point(|&index| (series.points[index].time_ns as i128) < start);
        let last = order.partition_point(|&index| (series.points[index].time_ns as i128) < end);
        if first >= last {
            continue;
        }
        let next = first
            + order[first..last]
                .partition_point(|&index| (series.points[index].time_ns as i128) < time_ns as i128);
        for index in [next.saturating_sub(1).max(first), next.min(last - 1)] {
            let point = &series.points[order[index]];
            let distance = (point.time_ns as i128 - time_ns as i128).abs();
            let replace = nearest
                .as_ref()
                .is_none_or(|(best, best_series, best_index, _)| {
                    distance < *best
                        || (distance == *best
                            && (series_index < *best_series
                                || (series_index == *best_series && order[index] < *best_index)))
                });
            if replace {
                nearest = Some((
                    distance,
                    series_index,
                    order[index],
                    Cursor { point, series },
                ));
            }
        }
    }
    nearest.map(|(_, _, _, cursor)| cursor)
}

fn threshold_ratios(
    threshold: Option<f64>,
    bounds: &[(f64, f64)],
    normalize: bool,
) -> Vec<Option<f64>> {
    let Some(threshold) = threshold.filter(|value| value.is_finite()) else {
        return vec![None; bounds.len()];
    };
    if normalize {
        bounds
            .iter()
            .map(|&(min, max)| Some(value_ratio(threshold, min, max)))
            .collect()
    } else {
        let min = bounds.iter().map(|bounds| bounds.0).reduce(f64::min);
        let max = bounds.iter().map(|bounds| bounds.1).reduce(f64::max);
        let ratio = min
            .zip(max)
            .map(|(min, max)| value_ratio(threshold, min, max));
        vec![ratio; bounds.len()]
    }
}

fn value_ratio(value: f64, min: f64, max: f64) -> f64 {
    if min == max {
        return 0.5;
    }
    let scale = min.abs().max(max.abs());
    if scale == 0.0 || !scale.is_finite() {
        return 0.5;
    }
    let denominator = max / scale - min / scale;
    if denominator == 0.0 {
        return if value <= min { 0.0 } else { 1.0 };
    }
    ((value / scale - min / scale) / denominator).clamp(0.0, 1.0)
}

fn plot_ratio(
    value: f64,
    series_bounds: (f64, f64),
    all_bounds: (f64, f64),
    normalize: bool,
) -> f64 {
    if normalize {
        value_ratio(value, series_bounds.0, series_bounds.1)
    } else {
        value_ratio(value, all_bounds.0, all_bounds.1)
    }
}

fn zoom_axis(
    axis: TimeAxis,
    full_start: i128,
    full_end: i128,
    pointer_ratio: f32,
    factor: f64,
) -> TimeAxis {
    let full_span = (full_end - full_start).max(1);
    let span = (axis.end - axis.start).max(1);
    if !factor.is_finite() || factor <= 0.0 {
        return axis;
    }
    let new_span = (span as f64 * factor).clamp(1.0, full_span as f64) as i128;
    if new_span >= full_span {
        return TimeAxis::new(full_start, full_end, axis.left, axis.width);
    }
    let ratio = if pointer_ratio.is_finite() {
        pointer_ratio.clamp(0.0, 1.0) as f64
    } else {
        0.5
    };
    let anchor = axis.start + (span as f64 * ratio) as i128;
    let start = (anchor - (new_span as f64 * ratio) as i128).clamp(full_start, full_end - new_span);
    TimeAxis::new(start, start + new_span, axis.left, axis.width)
}

fn pan_axis(mut axis: TimeAxis, full_start: i128, full_end: i128, delta_px: f32) -> TimeAxis {
    let span = axis.end - axis.start;
    if axis.width <= 0.0 || span >= full_end - full_start || !delta_px.is_finite() {
        return axis;
    }
    let scaled = -(delta_px as f64 / axis.width as f64) * span as f64;
    let limit = span as f64 * 16.0;
    let delta = scaled.clamp(-limit, limit) as i128;
    axis.start = axis
        .start
        .saturating_add(delta)
        .clamp(full_start, full_end - span);
    axis.end = axis.start + span;
    axis
}

fn selected_range(anchor: i64, current: i64) -> Option<(i64, i64)> {
    (anchor != current).then(|| (anchor.min(current), anchor.max(current)))
}

fn draw_grid(
    painter: &egui::Painter,
    rect: Rect,
    axis: TimeAxis,
    bounds: Option<(f64, f64)>,
    normalize: bool,
    visuals: &egui::Visuals,
) {
    let grid = visuals
        .widgets
        .noninteractive
        .bg_stroke
        .color
        .gamma_multiply(0.55);
    let text = visuals.text_color();
    for index in 0..=4 {
        let ratio = index as f32 / 4.0;
        let y = rect.bottom() - ratio * rect.height();
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(1.0_f32, grid),
        );
        let value = if normalize {
            ratio as f64
        } else if let Some((min, max)) = bounds {
            let difference = max - min;
            if difference.is_finite() {
                min + difference * ratio as f64
            } else {
                min * (1.0 - ratio as f64) + max * ratio as f64
            }
        } else {
            ratio as f64
        };
        painter.text(
            pos2(rect.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            axis_value(value),
            egui::FontId::proportional(10.0),
            text,
        );
        let x = rect.left() + ratio * rect.width();
        painter.line_segment(
            [pos2(x, rect.top()), pos2(x, rect.bottom())],
            Stroke::new(1.0_f32, grid),
        );
        painter.text(
            pos2(x, rect.bottom() + 5.0),
            egui::Align2::CENTER_TOP,
            axis.ns_for(x).to_string(),
            egui::FontId::proportional(10.0),
            text,
        );
    }
}

fn axis_value(value: f64) -> String {
    let magnitude = value.abs();
    if magnitude >= 100_000.0 || (magnitude > 0.0 && magnitude < 0.001) {
        format!("{value:.2e}")
    } else {
        format!("{value:.3}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(time_ns: i64, value: f64, line: usize) -> PlotPoint {
        PlotPoint {
            time_ns,
            value,
            line,
        }
    }

    #[test]
    fn downsample_filters_the_half_open_range_without_reordering() {
        let points = vec![
            point(3, 3.0, 3),
            point(0, 0.0, 0),
            point(2, 2.0, 2),
            point(1, 1.0, 1),
        ];
        assert_eq!(
            downsample(&points, 0, 3, 0),
            vec![point(0, 0.0, 0), point(2, 2.0, 2), point(1, 1.0, 1)]
        );
        assert_eq!(downsample(&points, 3, 0, 10), Vec::new());
        assert_eq!(
            downsample(&points, i64::MIN, i64::MAX, 10),
            vec![
                point(3, 3.0, 3),
                point(0, 0.0, 0),
                point(2, 2.0, 2),
                point(1, 1.0, 1),
            ]
        );
    }

    #[test]
    fn downsample_keeps_each_pixel_bucket_minimum_and_maximum() {
        let points: Vec<_> = (0..10)
            .map(|time| point(time, time as f64, time as usize))
            .collect();
        assert_eq!(
            downsample(&points, 0, 10, 8),
            vec![
                point(0, 0.0, 0),
                point(2, 2.0, 2),
                point(3, 3.0, 3),
                point(4, 4.0, 4),
                point(5, 5.0, 5),
                point(7, 7.0, 7),
                point(8, 8.0, 8),
                point(9, 9.0, 9),
            ]
        );
    }

    #[test]
    fn downsample_preserves_spikes() {
        let mut points: Vec<_> = (0..100)
            .map(|time| point(time, 1.0, time as usize))
            .collect();
        points[50].value = 100.0;
        points[60].value = -50.0;
        let sampled = downsample(&points, 0, 100, 8);
        assert!(sampled.len() <= 8);
        assert!(sampled.contains(&point(50, 100.0, 50)));
        assert!(sampled.contains(&point(60, -50.0, 60)));
    }

    #[test]
    fn downsample_handles_empty_single_and_non_finite_points() {
        assert!(downsample(&[], 0, 10, 4).is_empty());
        let single = [point(5, 2.0, 7)];
        assert_eq!(downsample(&single, 0, 10, 4), single);
        assert_eq!(downsample(&single, 0, 10, 0), single);
        let points = [
            point(1, f64::NAN, 1),
            point(2, f64::INFINITY, 2),
            point(3, f64::NEG_INFINITY, 3),
            point(4, 4.0, 4),
        ];
        assert_eq!(downsample(&points, 0, 10, 0), vec![point(4, 4.0, 4)]);
        assert_eq!(downsample(&points, 0, 10, 1), vec![point(4, 4.0, 4)]);
    }

    #[test]
    fn downsample_handles_the_full_i64_range() {
        let points = [
            point(i64::MIN, -1.0, 0),
            point(-1, 0.0, 1),
            point(i64::MAX - 1, 1.0, 2),
            point(i64::MAX, 2.0, 3),
        ];
        let sampled = downsample(&points, i64::MIN, i64::MAX, 2);
        assert_eq!(sampled.len(), 2);
        assert!(sampled.contains(&point(i64::MIN, -1.0, 0)));
        assert!(sampled.contains(&point(i64::MAX - 1, 1.0, 2)));
    }

    #[test]
    fn time_mapping_clamps_and_round_trips() {
        let axis = TimeAxis::new(0, 100, 10.0, 200.0);
        assert_eq!(axis.x_for(25), 60.0);
        assert_eq!(axis.ns_for(60.0), 25);
        assert_eq!(axis.x_for(-10), 10.0);
        assert_eq!(axis.x_for(110), 210.0);
        assert_eq!(axis.ns_for(-10.0), 0);
        assert_eq!(axis.ns_for(300.0), 99);
        assert_eq!(TimeAxis::new(5, 5, 10.0, 200.0).ns_for(10.0), 5);
        assert_eq!(TimeAxis::new(0, 100, 10.0, 0.0).ns_for(10.0), 0);
    }

    #[test]
    fn time_mapping_handles_the_full_i64_range() {
        let axis = TimeAxis::new(i64::MIN as i128, i64::MAX as i128 + 1, 0.0, 200.0);
        assert_eq!(axis.x_for(i64::MIN), 0.0);
        assert_eq!(axis.x_for(i64::MAX - 1), 200.0);
        assert_eq!(axis.ns_for(100.0), 0);
        assert_eq!(axis.x_for(i64::MAX), 200.0);
        assert_eq!(axis.ns_for(200.0), i64::MAX);
    }

    #[test]
    fn chart_state_can_reset_and_zoom_out_without_overflow() {
        let mut state = ChartState {
            view: Some((0, 10)),
            ..Default::default()
        };
        state.zoom_out();
        assert_eq!(state.view, Some((-5, 15)));
        state.reset_view();
        assert_eq!(state.view, None);
        state.zoom_out();
        assert_eq!(state.view, None);
        state.view = Some((i64::MIN, i64::MAX));
        state.zoom_out();
        assert_eq!(state.view, Some((i64::MIN, i64::MAX)));
    }

    #[test]
    fn value_scaling_handles_constants_and_extreme_finite_ranges() {
        assert_eq!(value_ratio(5.0, 5.0, 5.0), 0.5);
        assert_eq!(value_ratio(-f64::MAX, -f64::MAX, f64::MAX), 0.0);
        assert_eq!(value_ratio(f64::MAX, -f64::MAX, f64::MAX), 1.0);
        assert_eq!(value_ratio(0.0, -f64::MAX, f64::MAX), 0.5);
        assert_eq!(value_ratio(15.0, 10.0, 20.0), 0.5);
    }

    #[test]
    fn plotting_uses_per_series_bounds_only_when_normalized() {
        assert_eq!(plot_ratio(15.0, (10.0, 20.0), (0.0, 100.0), true), 0.5);
        assert_eq!(plot_ratio(15.0, (10.0, 20.0), (0.0, 100.0), false), 0.15);
    }

    #[test]
    fn visible_bounds_ignore_non_finite_values_and_pad_single_points() {
        let series = [PlotSeries {
            name: "value".into(),
            color: Color32::WHITE,
            points: vec![
                point(0, f64::NAN, 0),
                point(10, 4.0, 1),
                point(20, f64::INFINITY, 2),
                point(30, 8.0, 3),
            ],
        }];
        assert_eq!(data_bounds(&series, 0, 100), Some((10, 30)));
        assert_eq!(data_bounds(&series, 0, 10), None);
        assert_eq!(data_bounds(&series, 0, 11), Some((10, 10)));
        assert!(data_bounds(&series, 100, 0).is_none());

        let extremes = [PlotSeries {
            name: "extreme".into(),
            color: Color32::WHITE,
            points: vec![point(i64::MAX, 1.0, 0)],
        }];
        let axis = full_axis(&extremes, 0.0, 100.0).unwrap();
        assert!(axis.start < i64::MAX as i128);
        assert!(axis.end > i64::MAX as i128);
        assert_eq!(axis.x_for(i64::MAX), 50.0);
    }

    #[test]
    fn nearest_cursor_uses_time_and_skips_non_finite_or_hidden_points() {
        let series = [
            PlotSeries {
                name: "a".into(),
                color: Color32::WHITE,
                points: vec![point(10, 1.0, 7), point(20, 2.0, 8)],
            },
            PlotSeries {
                name: "b".into(),
                color: Color32::WHITE,
                points: vec![point(19, f64::NAN, 9), point(40, 4.0, 10)],
            },
        ];
        let orders: Vec<_> = series.iter().map(time_order).collect();
        let cursor = nearest_cursor_indexed(&series, &orders, 18, 0, 100).unwrap();
        assert_eq!(cursor.point.time_ns, 20);
        assert_eq!(cursor.point.line, 8);
        assert_eq!(cursor.series.name, "a");
        assert!(nearest_cursor_indexed(&series, &orders, 18, 0, 10).is_none());
        assert!(nearest_cursor_indexed(&series, &orders, 18, 21, 100).is_some());
    }

    #[test]
    fn zoom_and_pan_keep_the_pointer_anchor_and_respect_data_bounds() {
        let axis = TimeAxis::new(0, 100, 0.0, 200.0);
        let zoomed = zoom_axis(axis, 0, 100, 0.25, 0.5);
        assert_eq!((zoomed.start, zoomed.end), (13, 63));
        assert_eq!(zoomed.ns_for(50.0), 25);
        assert_eq!(zoom_axis(axis, 0, 100, 0.5, 2.0).end, 100);
        let pannable = TimeAxis::new(20, 80, 0.0, 200.0);
        assert_eq!(pan_axis(pannable, 0, 100, 20.0).start, 14);
        assert_eq!(pan_axis(pannable, 0, 100, -200.0).end, 100);
        assert_eq!(pan_axis(pannable, 0, 100, -20.0).start, 26);
        assert_eq!(pan_axis(axis, 0, 100, 20.0).start, 0);

        let upper_edge = TimeAxis::new(i64::MAX as i128 - 100, i64::MAX as i128 - 40, 0.0, 200.0);
        let upper_panned = pan_axis(upper_edge, 0, i64::MAX as i128, -200.0);
        assert_eq!(upper_panned.end, upper_panned.start + 60);
        assert!(upper_panned.end <= i64::MAX as i128 + 1);
        let lower_edge = TimeAxis::new(i64::MIN as i128 + 40, i64::MIN as i128 + 100, 0.0, 200.0);
        let lower_panned = pan_axis(lower_edge, i64::MIN as i128, i64::MIN as i128 + 60, 200.0);
        assert_eq!(lower_panned.end, lower_panned.start + 60);
        assert!(lower_panned.start >= i64::MIN as i128);
    }

    #[test]
    fn indexed_cursor_handles_series_that_are_not_time_ordered() {
        let series = [PlotSeries {
            name: "unsorted".into(),
            color: Color32::WHITE,
            points: vec![point(50, 5.0, 0), point(10, 1.0, 1), point(40, 4.0, 2)],
        }];
        let order = time_order(&series[0]);
        let cursor = nearest_cursor_indexed(&series, &[order.clone()], 30, 0, 100).unwrap();
        assert_eq!(cursor.point.time_ns, 40);
        assert_eq!(cursor.point.line, 2);
        assert!(nearest_cursor_indexed(&series, &[order], 30, 30, 40).is_none());
    }

    #[test]
    fn normalized_thresholds_use_each_series_value_bounds() {
        let bounds = vec![(10.0, 20.0), (0.0, 100.0)];
        assert_eq!(
            threshold_ratios(Some(15.0), &bounds, true),
            vec![Some(0.5), Some(0.15)]
        );
        assert_eq!(
            threshold_ratios(Some(15.0), &bounds, false),
            vec![Some(0.15), Some(0.15)]
        );
    }

    #[test]
    fn shared_chart_frames_reuse_sampled_points_until_view_changes() {
        let series = std::sync::Arc::new(interaction_series());
        let mut cache = PlotCache::default();
        cache.prepare(&series, LEFT_GUTTER, 348.0);
        let axis = cache.full.unwrap();
        cache.update_visible(&series, axis, 696);
        let pointer = cache.sampled[0].as_ptr();
        cache.update_visible(&series, axis, 696);
        assert_eq!(cache.sampled[0].as_ptr(), pointer);
        cache.update_visible(&series, axis, 2);
        assert!(cache.sampled[0].len() <= 2);
    }

    #[test]
    fn selection_is_sorted_and_ignores_empty_drags() {
        assert_eq!(selected_range(30, 10), Some((10, 30)));
        assert_eq!(selected_range(10, 30), Some((10, 30)));
        assert_eq!(selected_range(10, 10), None);
    }

    #[test]
    fn show_handles_empty_and_extreme_single_point_data() {
        let ctx = egui::Context::default();
        let mut state = ChartState::default();
        let options = PlotOptions {
            threshold: Some(1.0),
            normalize: false,
            height: 120.0,
        };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 240.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert!(show(ui, &[], &mut state, options).is_none());
                    let series = [PlotSeries {
                        name: "extreme".into(),
                        color: Color32::WHITE,
                        points: vec![point(i64::MIN, f64::MAX, 0)],
                    }];
                    assert!(show(ui, &series, &mut state, options).is_none());
                });
            },
        );
    }

    fn interaction_series() -> Vec<PlotSeries> {
        vec![PlotSeries {
            name: "signal".into(),
            color: Color32::WHITE,
            points: (0..=100)
                .step_by(10)
                .map(|time| point(time, time as f64, 100 + time as usize / 10))
                .collect(),
        }]
    }

    fn interaction_pos(time: i64) -> egui::Pos2 {
        pos2(LEFT_GUTTER + time as f32 / 100.0 * 348.0, 57.0)
    }

    fn interaction_frame(
        ctx: &egui::Context,
        state: &mut ChartState,
        series: &[PlotSeries],
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
        time: f64,
    ) -> Option<PlotAction> {
        let mut action = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 240.0),
                )),
                events,
                modifiers,
                time: Some(time / 60.0),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        action = show(
                            ui,
                            series,
                            state,
                            PlotOptions {
                                threshold: None,
                                normalize: false,
                                height: 120.0,
                            },
                        );
                    });
            },
        );
        action
    }

    fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    #[test]
    fn externally_pinned_cursor_survives_a_frame_without_hover() {
        let ctx = egui::Context::default();
        let mut state = ChartState::default();
        let series = interaction_series();
        state.set_cursor(50, 105);
        interaction_frame(&ctx, &mut state, &series, vec![], Default::default(), 0.0);
        assert_eq!(state.cursor_ns, Some(50));
        assert_eq!(state.cursor_line, Some(105));
    }

    #[test]
    fn hover_and_click_select_the_nearest_log_line() {
        let ctx = egui::Context::default();
        let mut state = ChartState::default();
        let series = interaction_series();
        let pos = interaction_pos(50);
        interaction_frame(&ctx, &mut state, &series, vec![], Default::default(), 0.0);
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![egui::Event::PointerMoved(pos)],
            Default::default(),
            1.0,
        );
        assert_eq!(state.cursor_ns, Some(50));
        assert_eq!(state.cursor_line, Some(105));
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(pos, true)],
            Default::default(),
            2.0,
        );
        let action = interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(pos, false)],
            Default::default(),
            3.0,
        );
        assert_eq!(action, Some(PlotAction::Jump(105)));
    }

    #[test]
    fn wheel_zooms_around_the_pointer() {
        let ctx = egui::Context::default();
        let mut state = ChartState::default();
        let series = interaction_series();
        let pos = interaction_pos(25);
        interaction_frame(&ctx, &mut state, &series, vec![], Default::default(), 0.0);
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![egui::Event::PointerMoved(pos)],
            Default::default(),
            1.0,
        );
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -50.0),
                modifiers: Default::default(),
            }],
            Default::default(),
            2.0,
        );
        let (start, end) = state.view.expect("wheel should zoom in");
        assert!(end - start < 100);
        let pointer_time =
            start as f64 + (pos.x - LEFT_GUTTER) as f64 / 348.0 * (end - start + 1) as f64;
        assert!((pointer_time - 25.0).abs() < 2.0);
    }

    #[test]
    fn dragging_pans_and_shift_dragging_selects_a_range() {
        let ctx = egui::Context::default();
        let series = interaction_series();
        let mut state = ChartState {
            view: Some((20, 80)),
            ..Default::default()
        };
        let pos = interaction_pos(50);
        interaction_frame(&ctx, &mut state, &series, vec![], Default::default(), 0.0);
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(pos, true)],
            Default::default(),
            1.0,
        );
        let moved = pos + egui::vec2(30.0, 0.0);
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![egui::Event::PointerMoved(moved)],
            Default::default(),
            2.0,
        );
        assert_ne!(state.view, Some((20, 80)));
        let action = interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(moved, false)],
            Default::default(),
            3.0,
        );
        assert_eq!(action, None);

        let ctx = egui::Context::default();
        let mut state = ChartState::default();
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let start = interaction_pos(20);
        let end = interaction_pos(80);
        interaction_frame(&ctx, &mut state, &series, vec![], shift, 0.0);
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(start, true)],
            shift,
            1.0,
        );
        interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![egui::Event::PointerMoved(end)],
            shift,
            2.0,
        );
        let action = interaction_frame(
            &ctx,
            &mut state,
            &series,
            vec![pointer_button(end, false)],
            shift,
            3.0,
        );
        let (selected_start, selected_end) = state.selection.expect("selection should persist");
        assert!((15..=25).contains(&selected_start));
        assert!((75..=85).contains(&selected_end));
        assert_eq!(
            action,
            Some(PlotAction::SelectRange(selected_start, selected_end))
        );
    }
}
