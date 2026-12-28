//! Bounded-memory overview of the active view. Work is sliced across frames.
use crate::theme;
use eframe::egui::{self, pos2, Rect, Stroke, Ui};
use neolog_core::{format_ts, LineRef, Session, Severity, ViewId};
use std::time::{Duration, Instant};

const N: usize = 1024;
type Span = (i64, i64);

#[derive(Default, Clone, Copy)]
struct Bin {
    total: usize,
    warn: usize,
    error: usize,
    marks: usize,
    first: Option<usize>,
}

#[derive(Default)]
pub struct Timeline {
    pub open: bool,
    key: Option<(ViewId, u64)>,
    marks_rev: u64,
    bounds: Option<Span>,
    window: Option<Span>,
    pub selection: Option<Span>,
    anchor: Option<i64>,
    sorted: bool,
    cursor: usize,
    stop: usize,
    bins: Vec<Bin>,
}

pub enum Action {
    Jump(usize),
    Range(i64, i64),
    Across(i64, i64),
    Export(i64, i64),
    Link(i64, i64),
    Anchors(i64, i64),
}

fn fraction((lo, hi): Span, t: i64) -> f32 {
    ((t - lo) as f64 / (hi - lo).max(1) as f64).clamp(0., 1.) as f32
}
fn instant((lo, hi): Span, f: f32) -> i64 {
    lo.saturating_add(((hi - lo) as f64 * f.clamp(0., 1.) as f64).round() as i64)
        .min(hi)
}
fn zoom(bounds: Span, span: Span, f: f32, factor: f64) -> Span {
    let center = instant(span, f);
    let width =
        (((span.1 - span.0) as f64 * factor).round() as i64).clamp(1, (bounds.1 - bounds.0).max(1));
    let lo = (center - (width as f64 * f as f64) as i64)
        .clamp(bounds.0, (bounds.1 - width).max(bounds.0));
    (lo, (lo + width).min(bounds.1))
}
fn stamp(s: &Session, v: ViewId, i: usize) -> Option<i64> {
    s.line_ref(v, i)
        .and_then(|lr| s.line_time(lr))
        .filter(|&t| t > 0)
}
fn lower(s: &Session, v: ViewId, t: i64) -> usize {
    let (mut a, mut b) = (0, s.visible_len(v));
    while a < b {
        let m = a + (b - a) / 2;
        if stamp(s, v, m).is_some_and(|x| x < t) {
            a = m + 1
        } else {
            b = m
        }
    }
    a
}

impl Timeline {
    fn rebin(&mut self, s: &Session, v: ViewId, window: Span) {
        self.window = Some(window);
        self.bins = vec![Bin::default(); N];
        self.cursor = if self.sorted {
            lower(s, v, window.0)
        } else {
            0
        };
        self.stop = if self.sorted && window.1 < i64::MAX {
            lower(s, v, window.1 + 1)
        } else {
            s.visible_len(v)
        };
    }
    fn build(&mut self, s: &Session, v: ViewId) -> bool {
        let key = Some((v, s.rows_rev(v)));
        if self.key == key && self.marks_rev != s.bookmark_rev() {
            if let Some(w) = self.window.filter(|_| !self.bins.is_empty()) {
                for b in &mut self.bins {
                    b.marks = 0;
                }
                for i in s.bookmarked_positions(v).iter() {
                    if i >= self.cursor {
                        break;
                    }
                    if let Some(t) = stamp(s, v, i).filter(|&t| t >= w.0 && t <= w.1) {
                        self.bins[((fraction(w, t) * N as f32) as usize).min(N - 1)].marks += 1;
                    }
                }
            }
            self.marks_rev = s.bookmark_rev();
        }
        if key != self.key {
            let keep = self.key.is_some_and(|(id, _)| id == v);
            let window = if keep && self.window != self.bounds {
                self.window
            } else {
                None
            };
            let selection = self.selection;
            *self = Self {
                key,
                marks_rev: s.bookmark_rev(),
                open: true,
                sorted: true,
                stop: s.visible_len(v),
                window,
                selection,
                ..Default::default()
            };
        }
        let start = Instant::now();
        loop {
            while self.cursor < self.stop {
                let i = self.cursor;
                self.cursor += 1;
                if let Some(t) = stamp(s, v, i) {
                    if self.bins.is_empty() {
                        let (lo, hi) = self.bounds.unwrap_or((t, t));
                        self.sorted &= t >= hi;
                        self.bounds = Some((t.min(lo), t.max(hi)));
                    } else if let Some(w) = self.window.filter(|w| t >= w.0 && t <= w.1) {
                        let lr = s.line_ref(v, i).unwrap();
                        let bin = &mut self.bins[((fraction(w, t) * N as f32) as usize).min(N - 1)];
                        bin.total += 1;
                        bin.first.get_or_insert(i);
                        bin.marks += usize::from(s.is_bookmarked(lr) && s.event_head(lr) == lr);
                        let level = if let Some(bag) = s.doc(lr.doc).and_then(|d| d.bag()) {
                            Some(bag.severity(lr.line as usize))
                        } else {
                            s.plugin_for(lr.doc).severity(&s.line_text(lr))
                        };
                        match level {
                            Some(Severity::Error | Severity::Fatal) => bin.error += 1,
                            Some(Severity::Warn) => bin.warn += 1,
                            _ => {}
                        }
                    }
                } else {
                    self.sorted = false;
                }
                if i % 512 == 511 && start.elapsed() > Duration::from_millis(5) {
                    return false;
                }
            }
            if !self.bins.is_empty() {
                return true;
            }
            let Some(b) = self.bounds else {
                return true;
            };
            let w = self
                .window
                .filter(|w| w.0 >= b.0 && w.1 <= b.1)
                .unwrap_or(b);
            self.rebin(s, v, w);
        }
    }
    fn nearest(&self, s: &Session, v: ViewId, t: i64) -> Option<usize> {
        if self.sorted {
            let pos = lower(s, v, t);
            return [pos, pos.saturating_sub(1)]
                .into_iter()
                .filter_map(|i| Some((stamp(s, v, i)?.abs_diff(t), i)))
                .min()
                .map(|(_, i)| i);
        }
        self.bins
            .iter()
            .filter_map(|b| b.first)
            .min_by_key(|&i| stamp(s, v, i).unwrap_or_default().abs_diff(t))
    }
    pub fn show(
        &mut self,
        ui: &mut Ui,
        s: &Session,
        v: ViewId,
        visible: (usize, usize),
        selected: Option<LineRef>,
    ) -> Option<Action> {
        let mut action = None;
        ui.horizontal(|ui| {
            self.render(ui, s, v, visible, selected, &mut action);
        });
        action
    }

    fn render(
        &mut self,
        ui: &mut Ui,
        s: &Session,
        v: ViewId,
        visible: (usize, usize),
        selected: Option<LineRef>,
        action: &mut Option<Action>,
    ) {
        if ui
            .small_button("×")
            .on_hover_text("收起时间导航  F6")
            .clicked()
        {
            self.open = false;
        }
        let ready = self.build(s, v);
        if !ready {
            ui.ctx().request_repaint();
        }
        let (Some(bounds), Some(w)) = (self.bounds, self.window) else {
            ui.weak(if ready {
                "当前视图没有时间戳"
            } else {
                "正在统计时间范围…"
            });
            return;
        };
        if self.bins.is_empty() {
            ui.weak("正在统计时间范围…");
            return;
        }
        let (r, resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(1.), 38.),
            egui::Sense::click_and_drag(),
        );
        let p = ui.painter_at(r);
        let palette = theme::p();
        let x = |t| r.left() + r.width() * fraction(w, t);
        let at = |pos: egui::Pos2| instant(w, (pos.x - r.left()) / r.width());
        let fill = |a: i64, b: i64, color| {
            if a.min(b) <= w.1 && a.max(b) >= w.0 {
                p.rect_filled(
                    Rect::from_min_max(
                        pos2(x(a.min(b)), r.top()),
                        pos2(x(a.max(b)) + 2., r.bottom()),
                    ),
                    0.,
                    color,
                );
            }
        };
        p.rect_filled(r, 2., palette.chrome);
        let max = self.bins.iter().map(|b| b.total).max().unwrap_or(0).max(1) as f32;
        let step = r.width() / N as f32;
        let mut gap = 0;
        for (i, b) in self.bins.iter().enumerate() {
            let left = r.left() + i as f32 * step;
            if b.total == 0 {
                gap += 1;
                continue;
            }
            if gap > 12 {
                p.rect_filled(
                    Rect::from_min_max(
                        pos2(left - gap as f32 * step, r.top()),
                        pos2(left, r.top() + 22.),
                    ),
                    0.,
                    palette.extreme_bg,
                );
            }
            gap = 0;
            let color = if b.error > 0 {
                theme::ink(Severity::Error.color())
            } else if b.warn > 0 {
                theme::ink(Severity::Warn.color())
            } else {
                palette.accent
            };
            let height = ((b.total as f32 / max).sqrt() * 18.).max(1.);
            p.rect_filled(
                Rect::from_min_size(
                    pos2(left, r.top() + 22. - height),
                    egui::vec2(step.max(1.), height),
                ),
                0.,
                color,
            );
            if b.marks > 0 {
                p.circle_filled(pos2(left, r.top() + 2.), 2., palette.bookmark);
            }
        }
        if let (Some(a), Some(b)) = (stamp(s, v, visible.0), stamp(s, v, visible.1)) {
            fill(a, b, palette.text.gamma_multiply(0.22));
        }
        if let Some((a, b)) = self.selection {
            fill(a, b, palette.accent.gamma_multiply(0.4));
            for (t, name) in [(a, "A"), (b, "B")] {
                if (w.0..=w.1).contains(&t) {
                    p.vline(
                        x(t),
                        r.y_range(),
                        Stroke::new(1.0_f32, palette.accent_strong),
                    );
                    p.text(
                        pos2(x(t), r.top()),
                        egui::Align2::LEFT_TOP,
                        name,
                        egui::FontId::monospace(11.),
                        palette.accent_strong,
                    );
                }
            }
        }
        let current = selected
            .and_then(|lr| s.line_time(lr))
            .or_else(|| stamp(s, v, visible.0));
        if let Some(t) = current.filter(|&t| t >= w.0 && t <= w.1) {
            p.vline(x(t), r.y_range(), Stroke::new(1.5_f32, palette.text));
        }
        let label =
            |pos, align, text| p.text(pos, align, text, egui::FontId::monospace(10.), palette.dim);
        label(r.left_bottom(), egui::Align2::LEFT_BOTTOM, format_ts(w.0));
        if r.width() > 310. {
            label(r.right_bottom(), egui::Align2::RIGHT_BOTTOM, format_ts(w.1));
        }
        if r.width() > 580. {
            label(
                r.center_bottom(),
                egui::Align2::CENTER_BOTTOM,
                if !ready {
                    "统计中…".into()
                } else if let Some((a, b)) = self.selection {
                    format!("A–B {:.3} ms · 右键操作", b.abs_diff(a) as f64 / 1e6)
                } else {
                    current.map(format_ts).unwrap_or_default()
                },
            );
        }
        let mut next = None;
        if resp.double_clicked() {
            next = Some(bounds);
            self.selection = None;
        } else if let Some(pos) = resp.interact_pointer_pos() {
            if resp.clicked() {
                self.selection = None;
                *action = self.nearest(s, v, at(pos)).map(Action::Jump);
            }
            if resp.drag_started() {
                self.anchor = Some(at(ui.input(|i| i.pointer.press_origin()).unwrap_or(pos)));
            }
            if resp.dragged() || resp.drag_stopped() {
                if let Some(a) = self.anchor {
                    let b = at(pos);
                    self.selection = Some((a.min(b), a.max(b)));
                }
            }
        }
        if let Some(pos) = resp.hover_pos() {
            let f = ((pos.x - r.left()) / r.width()).clamp(0., 1.);
            let delta = ui.input(|i| {
                if i.modifiers.ctrl {
                    0.
                } else {
                    i.raw_scroll_delta.y
                }
            });
            if delta != 0. && bounds.1 > bounds.0 {
                next = Some(zoom(bounds, w, f, if delta > 0. { 0.65 } else { 1.54 }));
            }
            let index = ((f * N as f32) as usize).min(N - 1);
            let b = self.bins[index];
            let gap = if b.total == 0 && ready {
                let empty = self.bins[..index]
                    .iter()
                    .rev()
                    .take_while(|b| b.total == 0)
                    .count()
                    + self.bins[index..]
                        .iter()
                        .take_while(|b| b.total == 0)
                        .count();
                format!(
                    " · 空档约 {:.3} ms",
                    empty as f64 * (w.1 - w.0) as f64 / N as f64 / 1e6
                )
            } else {
                String::new()
            };
            resp.clone().on_hover_text(format!(
                "{} · {} 行  警告 {}  错误 {}  书签 {}{gap}\n单击定位 · 拖选后右键派生 · 滚轮缩放 · 双击重置",
                format_ts(at(pos)),b.total,b.warn,b.error,b.marks
            ));
        }
        resp.context_menu(|ui| {
            if let Some((a, b)) = self.selection {
                ui.label(format!("{} — {}", format_ts(a), format_ts(b)));
                if a < b && ui.button("放大选区").clicked() {
                    next = Some((a, b));
                    ui.close_menu();
                }
                for (name, event) in [
                    ("设为 A/B 锚点", Action::Anchors(a, b)),
                    ("跨文件关联", Action::Across(a, b)),
                    ("MCAP 对照", Action::Link(a, b)),
                    ("导出选区 CSV", Action::Export(a, b)),
                ] {
                    if ui.button(name).clicked() {
                        *action = Some(event);
                        ui.close_menu();
                    }
                }
                if ui.button("从选区创建子视图").clicked() {
                    *action = Some(Action::Range(a, b.saturating_add(1)));
                    ui.close_menu();
                }
            }
            if ui.button("重置时间范围").clicked() {
                next = Some(bounds);
                self.selection = None;
                ui.close_menu();
            }
        });
        if let Some(w) = next.filter(|n| *n != w) {
            self.rebin(s, v, w);
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zoom_uses_nanosecond_offsets_and_clamps() {
        let t = 1_800_000_000_000_000_000;
        let b = (t, t + 100);
        assert_eq!(zoom(b, b, 0.5, 0.5), (t + 25, t + 75));
        assert_eq!(zoom(b, (t, t + 50), 0.5, 10.), b);
        assert_eq!(instant(b, 0.5), t + 50);
    }
    #[test]
    fn overview_tracks_revisions_selection_and_zoom() {
        use egui::{Event, Modifiers, PointerButton};
        let mut s = crate::test_bag::session("timeline");
        let v = s.roots()[0];
        let mut bar = Timeline::default();
        assert!(bar.build(&s, v));
        assert_eq!(bar.bins.iter().map(|b| b.total).sum::<usize>(), 3);
        s.toggle_bookmark(LineRef::new(0, 1));
        assert!(bar.build(&s, v));
        assert_eq!(bar.bins.iter().map(|b| b.marks).sum::<usize>(), 1);
        let ctx = egui::Context::default();
        let mut frame = |events: Vec<Event>| {
            let mut action = None;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(980., 600.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        action = bar.show(ui, &s, v, (0, 1), None);
                    });
                },
            );
            action
        };
        let btn = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let mid = pos2(500., 20.);
        frame(vec![]);
        frame(vec![Event::PointerMoved(mid), btn(mid, true)]);
        assert!(matches!(
            frame(vec![btn(mid, false)]),
            Some(Action::Jump(1))
        ));
        let end = pos2(710., 20.);
        frame(vec![btn(mid, true)]);
        frame(vec![Event::PointerMoved(end)]);
        frame(vec![btn(end, false)]);
        frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0., 30.),
            modifiers: Modifiers::NONE,
        }]);
        assert!(bar.selection.is_some_and(|(a, b)| b > a));
        assert_ne!(bar.window, bar.bounds);
    }
}
