use crate::theme;
use eframe::egui::{self, pos2, vec2, Align2, FontId, Rect, Sense, Stroke, Ui};
use neolog_core::{LineRef, Session, ViewId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum Kind {
    Time,
    Delta,
    Level,
    Module,
    Source,
    Message,
    Field(String),
}
use Kind::*;
impl Kind {
    pub fn name(&self) -> &str {
        match self {
            Time => "时间",
            Delta => "Δ 时间",
            Level => "级别",
            Module => "模块",
            Source => "文件",
            Message => "消息",
            Field(k) => k,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    order: Vec<Kind>,
    hidden: HashSet<Kind>,
    fixed: HashSet<Kind>,
    widths: Vec<(Kind, f32)>,
    wrap: bool,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            order: vec![Time, Level, Delta, Module, Source, Message],
            hidden: HashSet::from([Source, Delta]),
            fixed: HashSet::from([Time, Level]),
            widths: vec![],
            wrap: false,
        }
    }
}
impl Profile {
    fn width(&self, k: &Kind) -> Option<f32> {
        self.widths.iter().find(|e| &e.0 == k).map(|e| e.1)
    }
    fn set_width(&mut self, k: &Kind, width: f32) {
        self.widths.retain(|e| &e.0 != k);
        self.widths.push((k.clone(), width.clamp(36., 4000.)));
    }
    fn add(&mut self, key: &str) {
        if key.trim().is_empty() {
            return;
        }
        let field = Field(key.trim().into());
        if !self.order.contains(&field) {
            let i = self
                .order
                .iter()
                .position(|k| *k == Message)
                .unwrap_or(self.order.len());
            self.order.insert(i, field.clone());
        }
        self.hidden.remove(&field);
    }
}
pub fn delta(s: &Session, lr: LineRef, prev: Option<LineRef>) -> String {
    let Some(ns) = s
        .line_time(lr)
        .zip(prev.and_then(|l| s.line_time(l)))
        .map(|(t, p)| t.saturating_sub(p))
    else {
        return String::new();
    };
    match ns.unsigned_abs() {
        0 => "0".into(),
        1..=999 => format!("{ns:+}ns"),
        1000..=999_999 => format!("{:+.1}µs", ns as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:+.2}ms", ns as f64 / 1e6),
        _ => format!("{:+.3}s", ns as f64 / 1e9),
    }
}
pub struct Cell {
    pub kind: Kind,
    pub x: f32,
    pub right: f32,
    pub clip: f32,
}
pub struct Layout {
    pub cells: Vec<Cell>,
    pub wrap_cols: Option<usize>,
}
#[derive(Default)]
pub struct State {
    plugin: String,
    offset: f32,
    input: String,
    drag: Option<Kind>,
    resize: Option<(Kind, f32)>,
    sampled: Option<(ViewId, u64)>,
    fields: Vec<String>,
}
fn measure(s: &Session, v: ViewId, k: &Kind, char_w: f32) -> f32 {
    let n = s.visible_len(v);
    let mut max = k.name().width() + 1;
    for i in (0..n).step_by((n / 1000).max(1)) {
        let Some(lr) = s.line_ref(v, i) else { continue };
        let text = s.line_text(lr);
        let p = s.plugin_for(lr.doc);
        let width = match k {
            Time => {
                if s.time_range(v)
                    .is_some_and(|(a, b)| a / 86400000000000 != b / 86400000000000)
                {
                    18
                } else {
                    12
                }
            }
            Level => p.severity(&text).map_or(5, |l| l.label().len()),
            Module => p.module(&text).map_or(0, UnicodeWidthStr::width),
            Source => s.doc(lr.doc).map_or(0, |d| d.short_name().width()),
            Field(k) => p.field(&text, k).map_or(0, |v| v.width()),
            Message => p
                .columns(&text)
                .map_or_else(|| text.width(), |c| c.message.text.width()),
            Delta => delta(s, lr, i.checked_sub(1).and_then(|j| s.line_ref(v, j))).width(),
        };
        max = max.max(width);
    }
    char_w * max as f32 + 16.
}

impl State {
    #[allow(clippy::too_many_arguments)]
    pub fn header(
        &mut self,
        ui: &mut Ui,
        s: &Session,
        v: ViewId,
        prefs: &mut HashMap<String, Profile>,
        gutter: f32,
        cw: f32,
        level: usize,
        module: usize,
        days: bool,
    ) -> Layout {
        let docs = s.view_docs(v);
        let key = if docs.len() > 1 {
            "merged"
        } else {
            docs.first().map_or("plain", |&id| s.plugin_id_of(id))
        };
        if key != self.plugin {
            self.plugin = key.into();
            self.offset = 0.;
            self.drag = None;
            self.resize = None;
        }
        let p = prefs.entry(key.into()).or_insert_with(|| {
            let mut p = Profile::default();
            if docs.len() > 1 {
                p.hidden.remove(&Source);
            }
            p
        });
        let (rect, resp) =
            ui.allocate_exact_size(vec2(ui.available_width().max(1.), 21.), Sense::click());
        let left = rect.left() + gutter;
        let painter = ui.painter_at(rect);
        let pal = theme::p();
        painter.rect_filled(rect, 0., pal.surface);
        let mut actions = |ui: &mut Ui| {
            ui.checkbox(&mut p.wrap, "消息自动换行");
            ui.separator();
            for k in p.order.clone() {
                ui.horizontal(|ui| {
                    let mut visible = !p.hidden.contains(&k);
                    if ui.checkbox(&mut visible, k.name()).changed() {
                        if visible {
                            p.hidden.remove(&k);
                        } else if p.hidden.len() + 1 < p.order.len() {
                            p.hidden.insert(k.clone());
                        }
                    }
                    let mut pinned = p.fixed.contains(&k);
                    if ui.toggle_value(&mut pinned, "固定").changed() {
                        if pinned {
                            p.fixed.insert(k.clone());
                        } else {
                            p.fixed.remove(&k);
                        }
                    }
                    if matches!(k, Field(_))
                        && p.order.len() > p.hidden.len() + 1
                        && ui.small_button("×").clicked()
                    {
                        p.order.retain(|col| *col != k);
                        p.fixed.remove(&k);
                        p.hidden.remove(&k);
                        p.widths.retain(|(col, _)| *col != k);
                    }
                });
            }
            if self.sampled != Some((v, s.rows_rev(v))) {
                self.fields = crate::query_bar::sample_fields(s, v);
                self.sampled = Some((v, s.rows_rev(v)));
            }
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.input)
                        .desired_width(140.)
                        .hint_text("字段路径，如 user.id"),
                );
                if ui.small_button("添加").clicked() {
                    p.add(&self.input);
                    self.input.clear();
                }
            });
            ui.menu_button("从日志字段添加", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(250.)
                    .show(ui, |ui| {
                        for k in &self.fields {
                            if ui.button(k).clicked() {
                                p.add(k);
                                ui.close_menu();
                            }
                        }
                    });
            });
            if ui.button("恢复默认列").clicked() {
                *p = Default::default();
                self.offset = 0.;
                ui.close_menu();
            }
        };
        resp.context_menu(|ui| actions(ui));
        let settings = Rect::from_min_size(rect.left_top(), vec2(gutter, rect.height()));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(settings), |ui| {
            ui.menu_button("列 ▾", |ui| actions(ui));
        });
        let mut widths: Vec<_> = p
            .order
            .iter()
            .filter(|k| !p.hidden.contains(k))
            .map(|k| {
                let auto = match k {
                    Time => {
                        if days {
                            19
                        } else {
                            13
                        }
                    }
                    Level => level + 1,
                    Module => module + 2,
                    Delta => 11,
                    Source => 16,
                    Field(_) => 14,
                    Message => 14,
                };
                let w = p.width(k).unwrap_or(auto as f32 * cw + 6.);
                (k.clone(), w, p.fixed.contains(k))
            })
            .collect();
        widths.sort_by_key(|e| !e.2);
        let total: f32 = widths.iter().map(|e| e.1).sum();
        let available = (rect.right() - left - 12.).max(0.);
        if let Some(msg) = widths
            .iter_mut()
            .find(|e| e.0 == Message && p.width(&Message).is_none())
        {
            msg.1 += (available - total).max(0.);
        }
        if widths.iter().filter(|e| e.2).map(|e| e.1).sum::<f32>() > available - 65. {
            for e in &mut widths {
                e.2 = false;
            }
        }
        let overflow = (total - available).max(0.);
        if overflow > 0. {
            let (track, drag) =
                ui.allocate_exact_size(vec2(rect.width(), 6.), Sense::click_and_drag());
            let fraction = available / total.max(1.);
            if let Some(pos) = drag.interact_pointer_pos() {
                self.offset = (((pos.x - track.left()) / track.width() - fraction / 2.) * total)
                    .clamp(0., overflow);
            }
            if resp.hovered() {
                self.offset -= ui.input(|i| i.smooth_scroll_delta.y + i.smooth_scroll_delta.x);
            }
            self.offset = self.offset.clamp(0., overflow);
            ui.painter().rect_filled(track, 0., pal.chrome);
            ui.painter().rect_filled(
                Rect::from_min_size(
                    track.left_top() + vec2(track.width() * self.offset / total, 0.),
                    vec2(track.width() * fraction, 6.),
                ),
                2.,
                pal.faint,
            );
        } else {
            self.offset = 0.;
        }
        let mut fixed_end = left;
        let mut x = left;
        let mut cells = vec![];
        let mut wrap_cols = None;
        let mut drop_on = None;
        for (k, w, fixed) in widths {
            let start = x - if fixed { 0. } else { self.offset };
            let end = start + w;
            x += w;
            let clip = if fixed { left } else { fixed_end };
            if fixed {
                fixed_end = end;
            }
            if k == Message && p.wrap {
                wrap_cols = Some((((w - 9.) / cw).floor() as usize).max(1));
            }
            let header = Rect::from_min_max(
                pos2(start.max(clip), rect.top()),
                pos2(end.min(rect.right()), rect.bottom()),
            );
            if header.width() > 1. {
                painter.with_clip_rect(header).text(
                    pos2(start + 2., rect.center().y),
                    Align2::LEFT_CENTER,
                    k.name(),
                    FontId::proportional(11.),
                    pal.dim,
                );
                painter.vline(end - 1., header.y_range(), Stroke::new(1_f32, pal.border));
                let id = ui.id().with(("header", &k));
                let title = ui
                    .interact(
                        header.shrink2(vec2(3f32.min(header.width() / 3.), 0.)),
                        id,
                        Sense::drag(),
                    )
                    .on_hover_text("拖动调整顺序 · 拖动右边界调宽 · 双击边界适应内容 · 右键设置列");
                if title.drag_started() {
                    self.drag = Some(k.clone());
                }
                if self.drag.is_some() && ui.rect_contains_pointer(header) {
                    painter.rect_stroke(header, 0., Stroke::new(1_f32, pal.accent));
                    if ui.input(|i| i.pointer.any_released()) {
                        drop_on = Some(k.clone());
                    }
                }
                if end <= rect.right() {
                    let handle = ui
                        .interact(
                            Rect::from_center_size(
                                pos2(end - 1., rect.center().y),
                                vec2(6., rect.height()),
                            ),
                            id.with("width"),
                            Sense::click_and_drag(),
                        )
                        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
                    if handle.double_clicked() {
                        p.set_width(&k, measure(s, v, &k, cw));
                    }
                    if handle.drag_started() {
                        self.resize = Some((
                            k.clone(),
                            ui.input(|i| i.pointer.press_origin().map_or(end, |p| p.x)) - w,
                        ));
                    }
                    if handle.dragged() || handle.drag_stopped() {
                        if let Some((_, original)) = self.resize.as_ref().filter(|e| e.0 == k) {
                            let width = ui
                                .input(|i| {
                                    i.pointer.interact_pos().map_or(w, |pos| pos.x - *original)
                                })
                                .max(36.);
                            painter.vline(
                                start + width,
                                rect.y_range(),
                                Stroke::new(2_f32, pal.accent),
                            );
                            if !p.wrap || handle.drag_stopped() {
                                p.set_width(&k, width);
                            }
                        }
                    }
                }
            }
            cells.push(Cell {
                kind: k,
                x: start + 2.,
                right: end - 6.,
                clip,
            });
        }
        if ui.input(|i| i.pointer.any_released()) {
            if let (Some(from), Some(to)) = (self.drag.take(), drop_on) {
                if let (Some(a), Some(b)) = (
                    p.order.iter().position(|k| *k == from),
                    p.order.iter().position(|k| *k == to),
                ) {
                    if p.fixed.contains(&to) {
                        p.fixed.insert(from.clone());
                    } else {
                        p.fixed.remove(&from);
                    }
                    p.order.remove(a);
                    p.order.insert(b, from);
                }
            }
            self.resize = None;
        }
        Layout { cells, wrap_cols }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wrapped_message_counts_multibyte_cells_and_keeps_fields() {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let doc = s.open_text(
            "events.log",
            &format!(
                "2026-10-01 10:00:00 INFO {}\n2026-10-01 10:00:01 INFO end\n",
                "中文".repeat(320)
            ),
        );
        let v = s.create_doc_view(doc).unwrap();
        let mut prefs = crate::ordinary::Preferences::default();
        let mut profile = Profile {
            wrap: true,
            ..Default::default()
        };
        profile.hidden.remove(&Delta);
        profile.add("request.id");
        prefs.columns.insert(s.plugin_id_of(doc).into(), profile);
        let ctx = egui::Context::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(630., 250.))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    use crate::log_view::*;
                    let out = show(
                        ui,
                        &s,
                        v,
                        Options {
                            result_links: false,
                            prefs: &mut prefs,
                            selected: None,
                            scroll: None,
                            selection: Some(Selection {
                                anchor_row: 0,
                                anchor_byte: 0,
                                focus_row: 0,
                                focus_byte: usize::MAX,
                            }),
                            wrap: false,
                            fold: false,
                            columns: true,
                            font_size: 13.,
                            find: None,
                        },
                        &mut WrapCache::default(),
                        &mut FoldCache::default(),
                        &mut ColumnsCache::default(),
                        &mut RowCache::default(),
                    );
                    assert_eq!(out.bottom_row, 0);
                    assert!(!out.bottom);
                });
            },
        );
        assert_eq!(
            delta(&s, LineRef::new(doc, 1), Some(LineRef::new(doc, 0))),
            "+1.000s"
        );
    }
    #[test]
    fn custom_fields_and_pinned_widths_round_trip() {
        let mut p = Profile::default();
        p.add("request.id");
        p.add("request.id");
        p.set_width(&Time, 183.);
        assert_eq!(p.order.len(), 7);
        let decoded: Profile = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(p == decoded);
    }
    #[test]
    fn headless_header_handles_drag_and_reorder() {
        use egui::{Event, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        let mut state = State::default();
        let mut prefs = HashMap::new();
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let d = s.open_text("data.log", "id=abc x=5\n");
        let v = s.create_doc_view(d).unwrap();
        let mut layout = None;
        let mut frame = |events: Vec<Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(920., 420.))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        layout = Some(state.header(ui, &s, v, &mut prefs, 50., 8., 5, 10, false));
                    });
                },
            );
            layout.take().unwrap()
        };
        let btn = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let first = frame(vec![]);
        let x = first.cells[0].right;
        let pos = pos2(x + 5., 16.);
        frame(vec![Event::PointerMoved(pos), btn(pos, true)]);
        let end = pos + vec2(44., 0.);
        frame(vec![Event::PointerMoved(end)]);
        frame(vec![btn(end, false)]);
        let resized = frame(vec![]);
        assert!(resized.cells[0].right > x + 35.);
        let pos = pos2(resized.cells[0].x + 10., 16.);
        let end = pos2(resized.cells[1].x + 10., 16.);
        frame(vec![Event::PointerMoved(pos), btn(pos, true)]);
        frame(vec![Event::PointerMoved(end)]);
        frame(vec![btn(end, false)]);
        let reordered = frame(vec![]);
        assert_eq!(reordered.cells[0].kind, Level);
    }
}
