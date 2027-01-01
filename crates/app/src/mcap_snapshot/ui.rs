mod advanced;
mod sensors;
pub(super) mod visual;
mod workbench;
use super::*;
use crate::annotations::delta;
use egui::{pos2, vec2, Align2, Color32, FontId, Rect, RichText, ScrollArea, Sense, Stroke, Ui};
use neolog_core::{format_ts, Severity};
const ROW: f32 = 22.;
fn clock_name(c: McapClock) -> &'static str {
    match c {
        McapClock::LogTime => "录制时间",
        McapClock::PublishTime => "发布时间",
        McapClock::HeaderStamp => "header.stamp",
    }
}
fn alarm() -> Color32 {
    theme::ink(Severity::Error.color())
}
fn stamp(t: i64) -> String {
    format!("{}{:06}", format_ts(t), t.rem_euclid(1_000_000))
}
fn short(t: i64) -> String {
    format_ts(t).split_once(' ').unwrap().1.to_string()
}
fn text(ui: &Ui, r: Rect, left: f32, right: f32, s: &str, color: Color32) {
    if right <= left {
        return;
    }
    let clip = Rect::from_x_y_ranges(r.left() + left..=r.left() + right, r.y_range())
        .intersect(ui.clip_rect());
    if clip.is_positive() {
        let truncated = s.char_indices().nth(160).map(|(i, _)| &s[..i]).unwrap_or(s);
        ui.painter().with_clip_rect(clip).text(
            pos2(r.left() + left, r.center().y),
            Align2::LEFT_CENTER,
            truncated,
            FontId::proportional(13.),
            color,
        );
    }
}
fn row(ui: &mut Ui, selected: bool) -> (Rect, egui::Response) {
    let p = theme::p();
    let (r, response) =
        ui.allocate_exact_size(vec2(ui.available_width().max(1.), ROW), Sense::click());
    let fill = if selected {
        p.accent_soft
    } else if response.hovered() {
        p.hovered_bg
    } else {
        p.bg
    };
    ui.painter().rect_filled(r, 2., fill);
    if selected {
        ui.painter().vline(
            r.left() + 1.,
            r.y_range(),
            Stroke::new(2_f32, p.accent_strong),
        );
    }
    (r, response)
}
fn pane(ui: &mut Ui, r: Rect, name: &str, draw: impl FnOnce(&mut Ui)) {
    if r.width() < 8. || r.height() < 8. {
        return;
    }
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(name)
            .max_rect(r.shrink2(vec2(3., 0.)))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(r.intersect(ui.clip_rect()));
    draw(&mut child);
}
fn divider(
    ui: &mut Ui,
    r: Rect,
    key: &str,
    width: &mut f32,
    current: f32,
    max: f32,
    out: &mut Outcome,
) {
    let vertical = key != "history_resize";
    let drag = ui
        .interact(r, ui.id().with(("divider", key)), Sense::click_and_drag())
        .on_hover_cursor(if vertical {
            egui::CursorIcon::ResizeHorizontal
        } else {
            egui::CursorIcon::ResizeVertical
        })
        .on_hover_text("拖动调整大小 · 双击恢复自动布局");
    let stroke = Stroke::new(
        1_f32,
        if drag.hovered() || drag.dragged() {
            theme::p().accent
        } else {
            theme::p().border
        },
    );
    if vertical {
        ui.painter().vline(r.center().x, r.y_range(), stroke);
    } else {
        ui.painter().hline(r.x_range(), r.center().y, stroke);
    }
    if drag.double_clicked() {
        *width = 0.;
    } else if drag.dragged() {
        *width = (current
            + if vertical {
                drag.drag_delta().x
            } else {
                -drag.drag_delta().y
            })
        .clamp(64., max.max(64.));
    }
    out.save |= drag.drag_stopped() || drag.double_clicked();
}
fn search(ui: &mut Ui, s: &mut String, hint: &str) {
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(s)
                .desired_width((ui.available_width() - 26.).max(36.))
                .hint_text(theme::marked(theme::ICON_FIND, hint)),
        );
        if !s.is_empty() && ui.small_button("×").clicked() {
            s.clear()
        }
    });
}
fn threshold(ui: &mut Ui, title: &str, v: &mut Option<f64>) {
    ui.horizontal(|ui| {
        let mut on = v.is_some();
        if ui.checkbox(&mut on, title).changed() {
            *v = on.then_some(0.);
        }
        if let Some(n) = v {
            ui.add(egui::DragValue::new(n).speed(0.1));
        }
    });
}
impl Panel {
    pub(super) fn paint(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        favorites: &mut Vec<Item>,
        layout: &mut Layout,
        out: &mut Outcome,
    ) {
        let old_mode = self.mode;
        let prev = ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
        let next = ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown));
        if prev || next {
            self.jump_change(f, next);
        }
        if !self.max {
            ScrollArea::horizontal()
                .id_salt("head")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal(|ui| self.toolbar(ui, f, layout, out));
                });
        }
        let mut area = ui.available_rect_before_wrap();
        if layout.overview && !self.max && area.height() > 90. {
            let y = area.bottom() - 22.;
            pane(
                ui,
                Rect::from_x_y_ranges(area.x_range(), y..=area.bottom()),
                "overview",
                |ui| self.overview(ui, f),
            );
            area.max.y = y - 2.;
        }
        if area.width() < 60. || area.height() < 30. {
            return;
        }
        if self.max {
            self.history(ui, f, favorites, out);
            return;
        }
        let mut x = area.left();
        let w = area.width();
        let available = (w - 12.).max(0.);
        let min_right = (available * 0.46).clamp(0., 390.);
        let mut rest = available - min_right;
        for time in [true, false] {
            if (time && layout.hide_time) || (!time && layout.hide_tree) {
                continue;
            }
            let (value, key, ratio, minimum) = if time {
                (&mut layout.left, "timeline", 0.18, 204.)
            } else {
                (&mut layout.tree, "nodes", 0.22, 148.)
            };
            let cap = if time && !layout.hide_tree {
                rest - (rest * 0.38).min(130.)
            } else {
                rest
            };
            let size = if *value > 0. {
                *value
            } else {
                (w * ratio).max(minimum)
            }
            .clamp(96f32.min(cap), cap);
            let r = Rect::from_x_y_ranges(x..=x + size, area.y_range());
            pane(ui, r, key, |ui| {
                if time {
                    self.timeline(ui, f, out, old_mode)
                } else {
                    self.nodes(ui, f, favorites, out)
                }
            });
            x += size;
            divider(
                ui,
                Rect::from_x_y_ranges(x..=x + 6., area.y_range()),
                key,
                value,
                size,
                cap,
                out,
            );
            rest -= size;
            x += 6.;
        }
        let mut right = Rect::from_x_y_ranges(x..=area.right(), area.y_range());
        if !self.fields.is_empty() && self.history_float {
            let mut open = true;
            egui::Window::new("属性历史")
                .id(egui::Id::new(("attribute_history", f.id)))
                .default_size([720., 360.])
                .open(&mut open)
                .show(ui.ctx(), |ui| self.history(ui, f, favorites, out));
            if !open {
                self.close_history();
            }
        } else if !self.fields.is_empty() {
            let cap = (right.height() - 88.).max(24.);
            let h = if self.mini {
                26.
            } else if layout.height > 0. {
                layout.height
            } else {
                (right.height() * 0.36).max(160.)
            }
            .min(cap);
            let y = right.bottom() - h;
            let chart_rect = Rect::from_x_y_ranges(right.x_range(), y..=right.bottom());
            if !self.mini {
                divider(
                    ui,
                    Rect::from_x_y_ranges(right.x_range(), y - 6.0..=y),
                    "history_resize",
                    &mut layout.height,
                    h,
                    cap,
                    out,
                );
            }
            right.max.y = y - 6.;
            pane(ui, chart_rect, "history", |ui| {
                self.history(ui, f, favorites, out)
            });
        }
        pane(ui, right, "properties", |ui| {
            self.properties(ui, f, favorites, out)
        });
    }
    fn toolbar(&mut self, ui: &mut Ui, f: &Frame, layout: &mut Layout, out: &mut Outcome) {
        self.desk_buttons(ui);
        let old = self.clock;
        egui::ComboBox::from_id_salt("clock")
            .width(99.)
            .selected_text(clock_name(self.clock))
            .show_ui(ui, |ui| {
                for clock in [
                    McapClock::LogTime,
                    McapClock::PublishTime,
                    McapClock::HeaderStamp,
                ] {
                    ui.selectable_value(&mut self.clock, clock, clock_name(clock));
                }
            });
        if old != self.clock {
            out.save = true;
            ui.ctx().request_repaint();
        }
        if f.ix.fallback > 0 {
            ui.colored_label(alarm(), format!("回退 {}", f.ix.fallback))
                .on_hover_text("这些消息缺少有效时间，已使用录制时间");
        }
        let t = f.ix.time(f.b, self.row);
        ui.label(
            RichText::new(format_ts(t))
                .monospace()
                .color(theme::p().accent_strong),
        )
        .on_hover_text(format!(
            "{} {} UTC · {t} ns",
            clock_name(f.ix.clock),
            stamp(t)
        ));
        let align = egui::ComboBox::from_id_salt("align")
            .selected_text(self.align.name())
            .width(108.)
            .show_ui(ui, |ui| {
                for mode in [Align::Past, Align::Exact, Align::Nearest] {
                    ui.selectable_value(&mut self.align, mode, mode.name());
                }
            });
        align.response.on_hover_text("各 Topic 独立对齐所选时钟。最近历史值只取当前及之前的采样，最近采样值允许使用未来采样。");
        ui.menu_button("⋯", |ui| {
            if ui.button("分析工作台    F7").clicked() {
                out.analysis = true;
                ui.close_menu();
            }
            if ui.button("编辑过滤条件…    Ctrl+L").clicked() {
                out.filter = true;
                ui.close_menu();
            }
            if ui
                .button("设 A")
                .on_hover_text("用当前时间开始对比")
                .clicked()
            {
                self.mark(f, 0, self.row);
                ui.close_menu();
            }
            if ui.button("设 B").clicked() {
                self.mark(f, 1, self.row);
                ui.close_menu();
            }
            ui.separator();
            let row = self.pair(f.ix, f.b).map_or(self.row, |(_, b)| b);
            let current = f.ix.owner[row as usize] as usize;
            let sample = |id: usize| {
                let at =
                    f.ix.sample(f.b, id, row, self.align)
                        .or_else(|| f.ix.sample(f.b, id, row, Align::Nearest))?;
                let line = f.ix.all[f.ix.streams[id].rows[at] as usize] as usize;
                f.b.is_cdr(line).then_some(line)
            };
            let ids = &f.ix.nodes[&self.node];
            let key = ids
                .contains(&current)
                .then(|| sample(current))
                .flatten()
                .or_else(|| ids.iter().find_map(|&id| sample(id)))
                .or_else(|| {
                    f.b.ros_channels()
                        .next()
                        .map(|_| f.ix.all[row as usize] as usize)
                });
            if let Some(line) = key {
                if ui
                    .small_button("消息定义")
                    .on_hover_text("查看或导入 ROS 2 .msg / .idl，预览当前节点的 CDR 数据")
                    .clicked()
                {
                    out.definition = Some(line);
                }
            }
            if key.is_some()
                && ui
                    .small_button("诊断")
                    .on_hover_text("检查本录包全部 CDR 通道的解码结果和定义冲突")
                    .clicked()
            {
                out.diagnose = true;
            }
            if ui.button("ROS 2 消息目录…").clicked() {
                out.directories = true;
                ui.close_menu();
            }
            if ui.button("录包健康摘要").clicked() {
                out.health = true;
                ui.close_menu();
            }
            if out.definition.is_some() || out.diagnose {
                ui.close_menu();
            }
            ui.separator();
            let mut time = !layout.hide_time;
            let mut tree = !layout.hide_tree;
            if ui.checkbox(&mut time, "时间轴").changed() {
                layout.hide_time = !time;
            }
            if ui.checkbox(&mut tree, "节点树").changed() {
                layout.hide_tree = !tree;
            }
            ui.checkbox(&mut layout.overview, "时间导航条");
            if ui.button("恢复默认布局").clicked() {
                *layout = Layout::default();
                out.save = true;
                ui.close_menu();
            }
        })
        .response
        .on_hover_text("时间对比、消息定义、诊断和布局");
        if self.anchors.iter().any(Option::is_some) {
            self.anchor_buttons(ui, f);
        }
        ui.separator();
        ui.strong(&self.node);
        if let Some((a, b)) = self.pair(f.ix, f.b) {
            ui.weak(format!(
                "B − A · {}",
                delta(f.ix.time(f.b, a), f.ix.time(f.b, b))
            ));
        } else if f.ix.nodes[&self.node].len() == 1 {
            let id = f.ix.nodes[&self.node][0];
            let sample =
                f.ix.sample(f.b, id, self.row, self.align)
                    .map(|i| f.ix.streams[id].rows[i]);
            let (label, color) = self.sampling(f, sample);
            ui.colored_label(color, label)
                .on_hover_text(sample.map(|r| stamp(f.ix.time(f.b, r))).unwrap_or_default());
        } else {
            ui.weak(format!(
                "{} 个 Topic · 采样时间见表格",
                f.ix.nodes[&self.node].len()
            ));
        }
    }
    fn settings(&mut self, ui: &mut Ui) {
        ui.label("时间轴中断与采样过期 · 0 关闭");
        ui.add(
            egui::DragValue::new(&mut self.gap_ms)
                .range(0..=86400000)
                .prefix("间隔 ")
                .suffix(" ms"),
        );
        ui.add(
            egui::DragValue::new(&mut self.stale_ms)
                .range(0..=86400000)
                .prefix("过期 ")
                .suffix(" ms"),
        );
        ui.separator();
        self.rules(ui);
    }
    fn sampling(&self, f: &Frame, sample: Option<u32>) -> (String, Color32) {
        let Some(r) = sample else {
            return ("— 无匹配采样".into(), theme::p().faint);
        };
        let t = f.ix.time(f.b, self.row);
        let a = f.ix.time(f.b, r);
        let stale = self.stale_ms != 0 && t.abs_diff(a) > self.stale_ms * 1_000_000;
        (
            format!(
                "{} {}{}",
                short(a),
                delta(t, a),
                if stale { " · 过期" } else { "" }
            ),
            if stale {
                theme::p().bookmark
            } else {
                theme::p().dim
            },
        )
    }
    pub(super) fn jump_change(&mut self, f: &Frame, next: bool) {
        let Some(h) = f.hist else { return };
        let v = &h.changes;
        let to = if next {
            v.get(v.partition_point(|&r| r <= self.row))
        } else {
            v.partition_point(|&r| r < self.row)
                .checked_sub(1)
                .map(|i| &v[i])
        };
        if let Some(&r) = to {
            self.jump(r)
        }
    }
    fn jump(&mut self, r: u32) {
        if !matches!(self.mode, Mode::All | Mode::Changes) {
            self.mode = Mode::All
        }
        self.row = r;
        self.reveal = true;
    }
}
impl Align {
    fn name(self) -> &'static str {
        match self {
            Self::Past => "最近历史值",
            Self::Nearest => "最近采样值",
            Self::Exact => "精确匹配",
        }
    }
}

impl Panel {
    fn timeline(&mut self, ui: &mut Ui, f: &Frame, out: &mut Outcome, old: Mode) {
        let p = theme::p();
        ScrollArea::horizontal().id_salt("modes").show(ui, |ui| {
            ui.horizontal(|ui| {
                for (mode, label) in [
                    (Mode::All, "全部"),
                    (Mode::Changes, "变化"),
                    (Mode::Alarms, "异常"),
                    (Mode::Bookmarks, "书签"),
                ] {
                    if ui.selectable_value(&mut self.mode, mode, label).clicked() {
                        self.reveal = true;
                    }
                }
            })
        });
        if self.mode != old {
            ui.ctx().request_repaint();
            return;
        }
        if let Some(field) = self.fields.first() {
            let name = field.name.clone();
            ui.horizontal(|ui| {
                if ui
                    .small_button("↑")
                    .on_hover_text("上一个变化 · Alt+↑")
                    .clicked()
                {
                    self.jump_change(f, false);
                }
                if ui
                    .small_button("↓")
                    .on_hover_text("下一个变化 · Alt+↓")
                    .clicked()
                {
                    self.jump_change(f, true);
                }
                ui.add(egui::Label::new(RichText::new(name).color(p.accent_strong)).truncate());
            });
        } else {
            ui.weak(format!("{} · UTC", clock_name(f.ix.clock)));
            if self.mode == Mode::Changes {
                ui.label("点击右侧属性查看变化");
                return;
            }
        }
        let rows = match self.mode {
            Mode::All => None,
            Mode::Changes => f.hist.map(|h| h.changes.as_slice()),
            _ => f.filtered,
        };
        if self.mode != Mode::All && rows.is_none() {
            self.data.history.status(ui, "正在读取属性");
            self.data.alarms.status(ui, "正在查找异常");
            self.data.bookmarks.status(ui, "正在加载书签");
            return;
        }
        let count = rows.map_or(f.ix.all.len(), |r| r.len());
        if count == 0 {
            ui.weak("没有符合条件的消息");
            return;
        }
        let mut scroll = ScrollArea::vertical()
            .id_salt("times")
            .auto_shrink([false, false]);
        if self.reveal {
            let pos = rows.map_or(self.row as usize, |v| v.partition_point(|&r| r < self.row));
            scroll = scroll.vertical_scroll_offset(
                (pos as f32 * (ROW + ui.spacing().item_spacing.y) - ui.available_height() * 0.45)
                    .max(0.),
            );
            self.reveal = false;
        }
        let stream = self.fields.first().and_then(|field| f.ix.stream(field));
        let bounds = self
            .fields
            .first()
            .and_then(|k| self.limits.get(k))
            .copied()
            .unwrap_or_default();
        scroll.show_rows(ui, ROW, count, |ui, range| {
            for i in range {
                let r = rows.map_or(i as u32, |v| v[i]);
                let line = f.ix.all[r as usize] as usize;
                let marked = f.s.is_bookmarked(LineRef::new(f.id, line));
                let t = f.ix.line_time(f.b, line);
                let gap = f.ix.gap(f.b, r, self.gap_ms);
                let warn = f.b.severity(line) >= Severity::Warn;
                let (rect, resp) = row(ui, self.row == r);
                let width = rect.width();
                let mut info =
                    format!("{} UTC\n{} · {}", stamp(t), f.b.node(line), f.b.topic(line));
                let (mut label, mut color, mut over) = (f.b.topic(line).to_string(), p.dim, false);
                if let Some(id) = stream {
                    label = "—".into();
                    if let (Some(h), Some(index)) = (f.hist, f.ix.sample(f.b, id, r, self.align)) {
                        let sample = f.ix.streams[id].rows[index];
                        if let Some((pt, before)) = h.point(index) {
                            label = h.value(pt);
                            let numeric = h.labels[0].is_empty();
                            over = numeric && bounds.alarm(pt);
                            if sample == r && h.changes.binary_search(&r).is_ok() {
                                color = p.accent_strong;
                                if let Some(d) = before.map(|v| pt - v).filter(|_| numeric) {
                                    label = format!(
                                        "{}{} {:+}",
                                        if d > 0. { "↑" } else { "↓" },
                                        label,
                                        d
                                    );
                                } else {
                                    label = format!("● {label}")
                                }
                            }
                            info.push_str(&format!(
                                "\n采样 {} · {}",
                                stamp(f.ix.time(f.b, sample)),
                                label
                            ));
                        }
                    }
                }
                if marked {
                    text(
                        ui,
                        rect,
                        3.,
                        19.,
                        &theme::ICON_BOOKMARK.to_string(),
                        p.bookmark,
                    );
                }
                if gap {
                    info.push_str(&format!("\n间隔 {}", delta(f.ix.time(f.b, r - 1), t)));
                    ui.painter()
                        .hline(rect.x_range(), rect.top(), Stroke::new(1_f32, p.bookmark));
                }
                let global_alert = self
                    .data
                    .alarms
                    .data
                    .as_ref()
                    .is_some_and(|v| v.binary_search(&r).is_ok());
                let danger = warn || over || (global_alert && !gap);
                if global_alert && !warn && !gap {
                    info.push_str("\n属性超过阈值");
                }
                for (i, a) in self.anchors.iter().enumerate() {
                    if a.is_some_and(|a| a.row(f.ix, f.b) == Some(r)) {
                        text(
                            ui,
                            rect,
                            106.,
                            120.,
                            if i == 0 { "A" } else { "B" },
                            p.accent_strong,
                        );
                    }
                }
                text(
                    ui,
                    rect,
                    19.,
                    106.,
                    &short(t),
                    if danger { alarm() } else { p.text },
                );
                if danger || gap {
                    text(
                        ui,
                        rect,
                        106.,
                        120.,
                        if danger { "!" } else { "‖" },
                        if danger { alarm() } else { p.bookmark },
                    );
                }
                text(
                    ui,
                    rect,
                    120.,
                    width,
                    &label,
                    if over { alarm() } else { color },
                );
                if resp.clicked() {
                    self.row = r;
                    if resp
                        .interact_pointer_pos()
                        .is_some_and(|pos| pos.x < rect.left() + 19.)
                    {
                        out.bookmark = Some(line)
                    }
                }
                resp.context_menu(|ui| {
                    if ui
                        .button(if marked {
                            "移除书签"
                        } else {
                            "添加书签"
                        })
                        .clicked()
                    {
                        out.bookmark = Some(line);
                        ui.close_menu();
                    }
                    for (index, title) in ["设为 A", "设为 B"].iter().enumerate() {
                        if ui.button(*title).clicked() {
                            self.mark(f, index, r);
                            ui.close_menu();
                        }
                    }
                    if ui.button("复制当前时间").clicked() {
                        ui.ctx().copy_text(stamp(t));
                        ui.close_menu();
                    }
                    if ui.button("定位消息所属节点").clicked() {
                        self.row = r;
                        self.select_node(&f.ix.streams[f.ix.owner[r as usize] as usize].node);
                        self.tree_search.clear();
                        self.favorites_only = false;
                        for a in ancestors(&self.node) {
                            self.collapsed.remove(a);
                        }
                        ui.close_menu();
                    }
                });
                resp.on_hover_text(format!("{info}\n点击左侧留白切换书签"));
            }
        });
    }
    pub(super) fn select_node(&mut self, node: &str) {
        if node != self.node {
            self.node = node.to_owned();
            self.search.clear();
            self.max = false;
            if self.mode == Mode::Changes && self.fields.is_empty() {
                self.mode = Mode::All
            }
        }
    }
    fn nodes(&mut self, ui: &mut Ui, f: &Frame, favorites: &mut Vec<Item>, out: &mut Outcome) {
        use mcap_tree::{Action, Page};
        let p = theme::p();
        ScrollArea::horizontal()
            .id_salt("catalog_pages")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (page, title) in [
                        (None, "节点"),
                        (Some(Page::Topics), "Topic"),
                        (Some(Page::Favorites), "收藏"),
                        (Some(Page::Recent), "最近"),
                    ] {
                        if ui.selectable_value(&mut self.page, page, title).changed() {
                            out.checkpoint = true;
                        }
                    }
                });
            });
        if let Some(page) = self.page {
            self.catalog.switch(page);
            let catalog = f.b.catalog();
            if let Some(error) = &catalog.error {
                ui.add(egui::Label::new(RichText::new(error).color(alarm())).truncate())
                    .on_hover_text(error);
            }
            if page == Page::Topics || !self.checked.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .small_button("预设…")
                        .on_hover_text("打开或保存勾选的 Topic")
                        .clicked()
                    {
                        out.preset = true;
                    }
                    if !self.checked.is_empty() {
                        if ui
                            .small_button(format!("打开 ({})", self.checked.len()))
                            .clicked()
                        {
                            let mut topics: Vec<_> = self.checked.iter().cloned().collect();
                            topics.sort();
                            out.topics = Some(topics);
                        }
                        if ui.small_button("清空").clicked() {
                            self.checked.clear();
                        }
                    } else {
                        ui.weak(format!("{} 个 Topic", catalog.topics.len()));
                    }
                });
            }
            match self.catalog.show(
                ui,
                (f.id, f.b.generation()),
                catalog,
                |n| f.ix.nodes.contains_key(n),
                &mut self.checked,
                favorites,
            ) {
                Some(Action::Focus(item)) => {
                    let node = match &item {
                        Item::Node(n) if f.ix.nodes.contains_key(n) => Some(n),
                        Item::Topic(t) => {
                            f.ix.streams
                                .iter()
                                .filter(|s| &s.topic == t)
                                .max_by_key(|s| s.node == self.node)
                                .map(|s| &s.node)
                        }
                        _ => None,
                    };
                    if let Some(node) = node {
                        self.select_node(node);
                    }
                    // A first click must not reorder the target before the second click.
                    if page != Page::Recent {
                        self.catalog.remember(item);
                    }
                }
                other => out.catalog = other,
            }
            return;
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.tree_search)
                    .desired_width((ui.available_width() - 78.).max(28.))
                    .hint_text(format!("搜索 {} 节点", f.ix.nodes.len())),
            );
            if !self.tree_search.is_empty() && ui.small_button("×").clicked() {
                self.tree_search.clear();
            }
            ui.toggle_value(&mut self.favorites_only, "★")
                .on_hover_text("仅收藏");
            if ui.small_button("＋").on_hover_text("全部展开").clicked() {
                self.collapsed.clear();
            }
            if ui.small_button("−").on_hover_text("全部折叠").clicked() {
                self.collapsed =
                    f.ix.tree
                        .iter()
                        .filter(|(_, b)| **b)
                        .map(|(s, _)| s.clone())
                        .collect();
                self.tree_search.clear();
            }
        });
        let needle = self.tree_search.to_lowercase();
        let fav: HashSet<_> = favorites
            .iter()
            .filter_map(|v| {
                if let Item::Node(n) = v {
                    Some(n.as_str())
                } else {
                    None
                }
            })
            .collect();
        let filter = self.favorites_only || !needle.is_empty();
        let visible: HashSet<_> = if filter {
            f.ix.nodes
                .keys()
                .filter(|n| {
                    (!self.favorites_only || fav.contains(n.as_str()))
                        && n.to_lowercase().contains(&needle)
                })
                .flat_map(|n| ancestors(n))
                .collect()
        } else {
            HashSet::new()
        };
        let list: Vec<_> =
            f.ix.tree
                .iter()
                .filter(|(n, _)| {
                    if filter {
                        visible.contains(n.as_str())
                    } else {
                        !ancestors(n).any(|a| a != *n && self.collapsed.contains(a))
                    }
                })
                .collect();
        if list.is_empty() {
            ui.weak("没有匹配的节点");
        }
        let mut toggle = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, ROW, list.len(), |ui, range| {
                for i in range {
                    let (node, &branch) = list[i];
                    let selectable = f.ix.nodes.contains_key(node);
                    let closed = !filter && self.collapsed.contains(node);
                    let (r, resp) = row(ui, *node == self.node);
                    let indent = (ancestors(node).count() - 1) as f32 * 13.;
                    let x = indent.min((r.width() - 96.).max(0.)) + 4.;
                    if branch {
                        text(ui, r, x, x + 16., if closed { "▶" } else { "▼" }, p.dim)
                    }
                    let active = fav.contains(node.as_str());
                    let (changed, alarm_on) = f.snap.map_or((false, false), |s| {
                        (s.changed.contains(node), s.alarms.contains(node))
                    });
                    let right = r.width();
                    text(
                        ui,
                        r,
                        x + 16.,
                        right - 32.,
                        node.rsplit('/').next().unwrap_or(node),
                        if selectable { p.text } else { p.dim },
                    );
                    if alarm_on || changed {
                        ui.painter().circle_filled(
                            pos2(r.right() - 26., r.center().y),
                            3.,
                            if alarm_on { alarm() } else { p.accent },
                        );
                    }
                    if selectable {
                        text(
                            ui,
                            r,
                            right - 18.,
                            right,
                            if active { "★" } else { "☆" },
                            if active { p.bookmark } else { p.faint },
                        );
                    }
                    if resp.clicked() {
                        let px = resp.interact_pointer_pos().map_or(0., |p| p.x - r.left());
                        if selectable && px >= right - 20. {
                            toggle = Some(node.clone())
                        } else if branch && (!selectable || px < x + 16.) {
                            if !self.collapsed.remove(node) {
                                self.collapsed.insert(node.clone());
                            }
                        } else if selectable {
                            self.select_node(node);
                        }
                    }
                    resp.context_menu(|ui| {
                        if ui.button("复制节点路径").clicked() {
                            ui.ctx().copy_text(node.clone());
                            ui.close_menu();
                        }
                        if selectable
                            && ui
                                .button(if active {
                                    "取消收藏"
                                } else {
                                    "收藏节点"
                                })
                                .clicked()
                        {
                            toggle = Some(node.clone());
                            ui.close_menu();
                        }
                    });
                    resp.on_hover_text(format!(
                        "{}{}{}",
                        node,
                        if changed {
                            "\n当前时刻有变化"
                        } else {
                            ""
                        },
                        if alarm_on {
                            "\n告警或解码异常"
                        } else {
                            ""
                        }
                    ));
                }
            });
        if let Some(node) = toggle {
            let item = Item::Node(node);
            if favorites.contains(&item) {
                favorites.retain(|v| *v != item)
            } else {
                favorites.push(item)
            }
            out.favorites_changed = true;
        }
    }
}

pub(super) fn kind(v: Option<&Value>) -> &'static str {
    match v {
        None => "—",
        Some(Value::Number(n)) if n.is_f64() => "float",
        Some(Value::Number(_)) => "int",
        Some(Value::String(_)) => "str",
        Some(Value::Bool(_)) => "bool",
        Some(Value::Null) => "null",
        _ => "object",
    }
}
fn number_order(a: Option<f64>, b: Option<f64>) -> std::cmp::Ordering {
    a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
}
fn spark(ui: &Ui, r: Rect, data: &[f64]) {
    if data.len() < 2 || r.width() < 12. {
        return;
    }
    let (min, max) = data
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &x| {
            (a.min(x), b.max(x))
        });
    let points = data
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            let ratio = if max > min {
                (x - min) / (max - min)
            } else {
                0.5
            };
            pos2(
                r.left() + r.width() * i as f32 / (data.len() - 1) as f32,
                r.bottom() - r.height() * ratio as f32,
            )
        })
        .collect();
    ui.painter().add(egui::Shape::line(
        points,
        Stroke::new(1.25_f32, theme::p().accent),
    ));
}
mod tree;
pub(super) use tree::AttrRow;
impl Panel {
    // Filtering and sorting large arrays belong to selection changes, not paint frames.
    fn update_order(&mut self, s: &Snapshot) {
        if self.data.table.as_ref().is_some_and(|table| {
            table.search == self.search
                && table.changed_only == self.changed_only
                && table.sort == self.sort
                && table.reverse == self.reverse
        }) {
            return;
        }
        let search = self.search.to_lowercase();
        let mut rows: Vec<_> = (0..s.cells.len())
            .filter(|&i| {
                let c = &s.cells[i];
                (!self.changed_only || c.changed())
                    && (search.is_empty()
                        || c.field.name.to_lowercase().contains(&search)
                        || c.field.topic.to_lowercase().contains(&search))
            })
            .collect();
        rows.sort_by(|&a, &b| {
            let (a, b) = (&s.cells[a], &s.cells[b]);
            let cmp = match self.sort {
                Sort::Name => a.field.name.cmp(&b.field.name),
                Sort::Delta => number_order(a.delta(), b.delta()),
                Sort::Value => number_order(
                    a.value.as_ref().and_then(Value::as_f64),
                    b.value.as_ref().and_then(Value::as_f64),
                )
                .then_with(|| {
                    a.value
                        .as_ref()
                        .map(display)
                        .cmp(&b.value.as_ref().map(display))
                }),
            };
            let rank = |c: &Cell| {
                self.data
                    .watch_rank
                    .get(&c.field)
                    .copied()
                    .unwrap_or(usize::MAX)
            };
            rank(a)
                .cmp(&rank(b))
                .then(if self.reverse { cmp.reverse() } else { cmp })
        });

        let rows = tree::layout(self, s, rows);
        self.data.table = Some(TableOrder {
            search: self.search.clone(),
            changed_only: self.changed_only,
            sort: self.sort,
            reverse: self.reverse,
            rows: Arc::new(rows),
        });
    }

    fn properties(&mut self, ui: &mut Ui, f: &Frame, favorites: &mut Vec<Item>, out: &mut Outcome) {
        let p = theme::p();
        ui.horizontal(|ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .desired_width((ui.available_width() - 230.).clamp(60., 320.))
                    .hint_text(theme::marked(theme::ICON_FIND, "属性名 / Topic")),
            );
            if search.changed() {
                self.focus_pages(f.ix);
            }
            if !self.search.is_empty() && ui.small_button("×").clicked() {
                self.search.clear();
            }
            if ui
                .toggle_value(&mut self.tree_mode, "树形")
                .on_hover_text("切换树形与路径列表 · 点击分支折叠，右键复制")
                .changed()
            {
                self.data.table = None;
            }
            ui.toggle_value(
                &mut self.changed_only,
                if f.snap.is_some_and(|s| s.pair.is_some()) {
                    "仅差异"
                } else {
                    "仅变化"
                },
            );
            ui.menu_button("★ 收藏", |ui| {
                self.favorite_menu(ui, f, favorites, true)
            });
            if let Some(s) = f.snap {
                ui.weak(format!("{} 项", s.cells.len()));
            }
        });
        let Some(s) = f.snap else {
            self.data.snapshot.status(ui, "正在读取采样");
            return;
        };
        if let Some(error) = self.data.copy_error.clone() {
            ui.horizontal(|ui| {
                if ui.small_button("×").clicked() {
                    self.data.copy_error = None;
                }
                ui.colored_label(alarm(), error);
            });
        }
        if let Some(error) = s.errors.first() {
            ui.horizontal(|ui| {
                if ui
                    .small_button(format!("诊断 ({})", s.errors.len()))
                    .clicked()
                {
                    out.diagnose = true;
                }
                ui.add(egui::Label::new(egui::RichText::new(error).color(alarm())).truncate())
                    .on_hover_text(s.errors.join("\n"));
            });
        }
        let ab = s.pair.is_some();
        let width = ui.available_width().max(632.) - 12.;
        let body = width - 155.;
        let columns = [
            22.,
            body * 0.29,
            body * 0.39,
            body * 0.58,
            body * 0.74,
            body * 0.88,
            body,
            width,
        ];
        ScrollArea::horizontal()
            .auto_shrink([false, false])
            .id_salt("table")
            .show(ui, |ui| {
                ui.set_min_width(width);
                let (head, resp) = ui.allocate_exact_size(vec2(width, ROW), Sense::click());
                for (i, (name, sort)) in [
                    ("属性", Some(Sort::Name)),
                    ("类型", None),
                    (
                        if ab { "A 值" } else { "当前值" },
                        if ab { None } else { Some(Sort::Value) },
                    ),
                    (
                        if ab { "B 值" } else { "前值" },
                        if ab { Some(Sort::Value) } else { None },
                    ),
                    (if ab { "B − A" } else { "变化" }, Some(Sort::Delta)),
                    (if ab { "A → B" } else { "趋势" }, None),
                    (
                        if ab {
                            "A / B 采样偏差"
                        } else {
                            "采样 / 偏差"
                        },
                        None,
                    ),
                ]
                .iter()
                .enumerate()
                {
                    let active = *sort == Some(self.sort);
                    let title = if active {
                        format!("{name} {}", if self.reverse { "↓" } else { "↑" })
                    } else {
                        name.to_string()
                    };
                    text(
                        ui,
                        head,
                        columns[i],
                        columns[i + 1],
                        &title,
                        if active { p.accent_strong } else { p.dim },
                    );
                    if let Some(sort) = sort {
                        if resp.clicked()
                            && resp.interact_pointer_pos().is_some_and(|pos| {
                                (columns[i]..columns[i + 1]).contains(&(pos.x - head.left()))
                            })
                        {
                            self.reverse = self.sort == *sort && !self.reverse;
                            self.sort = *sort;
                        }
                    }
                }
                self.update_order(s);
                let cells = self.data.table.as_ref().unwrap().rows.clone();
                if cells.is_empty() {
                    if self.changed_only || !self.search.is_empty() {
                        if ui.small_button("清除属性筛选").clicked() {
                            self.search.clear();
                            self.changed_only = false;
                        }
                    } else if let Some(ids) = f.ix.nodes.get(&self.node) {
                        let t = f.ix.time(f.b, self.row);
                        let nearest = ids
                            .iter()
                            .filter_map(|&id| {
                                let i = f.ix.sample(f.b, id, self.row, Align::Nearest)?;
                                let row = f.ix.streams[id].rows[i];
                                let at = f.ix.time(f.b, row);
                                Some((t.abs_diff(at), row, at))
                            })
                            .min();
                        if let Some((_, row, at)) = nearest.filter(|(_, r, _)| *r != self.row) {
                            if ui
                                .button(format!("定位最近采样 {} · {}", short(at), delta(t, at)))
                                .clicked()
                            {
                                self.jump(row);
                            }
                        }
                    }
                    ui.weak(if self.changed_only {
                        if ab {
                            "A 和 B 没有差异"
                        } else {
                            "当前采样没有变化"
                        }
                    } else {
                        "没有可显示的属性"
                    });
                }
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt(("attrs", &self.node))
                    .show_rows(ui, ROW, cells.len(), |ui, range| {
                        for i in range {
                            match &cells[i] {
                                AttrRow::Leaf(index, title) => self.attribute_row(
                                    ui,
                                    f,
                                    &s.cells[*index],
                                    &columns,
                                    favorites,
                                    out,
                                    title.as_deref(),
                                ),
                                branch => tree::paint(self, ui, f, s, branch),
                            }
                        }
                    });
            });
    }
    #[allow(clippy::too_many_arguments)]
    fn attribute_row(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        c: &Cell,
        columns: &[f32; 8],
        favorites: &mut Vec<Item>,
        out: &mut Outcome,
        title: Option<&str>,
    ) {
        let s = f.snap.unwrap();
        let ab = s.pair.is_some();
        let multi = f.ix.nodes[&self.node].len() > 1;
        let p = theme::p();
        let field = &c.field;
        let pin = self.desk.watches.iter().any(|w| w.field == *field);
        let (r, resp) = row(ui, self.fields.contains(field));
        let value = c.value.as_ref().map(display).unwrap_or_else(|| "—".into());
        let before = c.prev.as_ref().map(display).unwrap_or_else(|| "—".into());
        let change = match c.delta() {
            _ if ab && c.value.is_some() && c.prev.is_none() => "新增".into(),
            _ if ab && c.value.is_none() && c.prev.is_some() => "缺失".into(),
            Some(n) if n > 0. => format!("↑ +{n}"),
            Some(n) if n < 0. => format!("↓ {n}"),
            _ if c.changed() => "已变".into(),
            _ => "—".into(),
        };
        let danger = c
            .value
            .as_ref()
            .and_then(Value::as_f64)
            .is_some_and(|n| self.limits.get(field).is_some_and(|b| b.alarm(n)));
        let col = if danger {
            alarm()
        } else if c.changed() {
            p.accent_strong
        } else {
            p.text
        };
        let old_alert = c
            .prev
            .as_ref()
            .and_then(Value::as_f64)
            .is_some_and(|n| self.limits.get(field).is_some_and(|b| b.alarm(n)));
        let (sample, tint) = if let Some((a, b)) = s.pair {
            let offset = |row, r: Option<u32>| {
                r.map(|r| delta(f.ix.time(f.b, row), f.ix.time(f.b, r)))
                    .unwrap_or_else(|| "—".into())
            };
            (
                format!("{} / {}", offset(a, c.before_sample), offset(b, c.sample)),
                p.dim,
            )
        } else {
            self.sampling(f, c.sample)
        };
        text(
            ui,
            r,
            3.,
            22.,
            &theme::ICON_PIN.to_string(),
            if pin { p.bookmark } else { p.faint },
        );
        let name = if let Some(title) = title {
            title.to_owned()
        } else if field.node != self.node {
            format!("{} · {} · {}", field.name, field.node, field.topic)
        } else if multi {
            format!("{} · {}", field.name, field.topic)
        } else {
            field.name.clone()
        };
        for (j, (s, color)) in [
            (name.as_str(), p.text),
            (kind(c.value.as_ref().or(c.prev.as_ref())), p.dim),
            if ab {
                (before.as_str(), if old_alert { alarm() } else { p.dim })
            } else {
                (value.as_str(), col)
            },
            if ab {
                (value.as_str(), col)
            } else {
                (before.as_str(), p.dim)
            },
            (change.as_str(), col),
            ("", p.dim),
            (sample.as_str(), tint),
        ]
        .iter()
        .enumerate()
        {
            text(ui, r, columns[j], columns[j + 1] - 4., s, *color);
        }
        spark(
            ui,
            Rect::from_x_y_ranges(
                r.left() + columns[5]..=r.left() + columns[6] - 8.,
                r.y_range(),
            )
            .shrink(4.),
            &c.spark,
        );
        if resp.double_clicked() && self.last_click.as_ref() == Some(field) {
            let copy_a = ab
                && resp
                    .interact_pointer_pos()
                    .is_some_and(|pos| (columns[2]..columns[3]).contains(&(pos.x - r.left())));
            if let Some(v) = if copy_a { &c.prev } else { &c.value } {
                ui.ctx().copy_text(display(v));
            }
        } else if resp.clicked() {
            self.last_click = Some(field.clone());
            if resp
                .interact_pointer_pos()
                .is_some_and(|pos| pos.x < r.left() + 22.)
            {
                self.toggle_watch(field);
                out.checkpoint = true;
            } else {
                if ui.input(|i| i.modifiers.command) {
                    self.toggle_curve(field);
                } else {
                    self.fields = vec![field.clone()];
                }
                self.mini = false;
            }
        }
        resp.context_menu(|ui| {
            if ui.button("查看历史").clicked() {
                self.fields = vec![field.clone()];
                self.show_curves();
                ui.close_menu();
            }
            self.field_actions(ui, c, out);
            let item = Item::Field(field.topic.clone(), field.name.clone());
            let favorite = favorites.contains(&item);
            if ui
                .button(if favorite {
                    "取消收藏属性"
                } else {
                    "收藏属性"
                })
                .clicked()
            {
                if favorite {
                    favorites.retain(|v| *v != item)
                } else {
                    favorites.push(item)
                }
                out.favorites_changed = true;
                ui.close_menu();
            }
            ui.menu_button("过滤", |ui| {
                if let Some(query) = c.query() {
                    if ui
                        .button(if ab {
                            "按 B 值派生过滤 Tab"
                        } else {
                            "按此值派生过滤 Tab"
                        })
                        .clicked()
                    {
                        out.query = Some(query);
                        ui.close_menu();
                    }
                }
                self.condition_menu(ui, c, out);
            });
            self.visual_actions(ui, f, c);
            ui.menu_button("复制", |ui| {
                if ui.button("复制属性路径").clicked() {
                    ui.ctx()
                        .copy_text(format!("{} · {} · {}", field.node, field.topic, field.name));
                    ui.close_menu();
                }
                if ab && c.prev.is_some() && ui.button("复制 A 值").clicked() {
                    ui.ctx().copy_text(before.clone());
                    ui.close_menu();
                }
                if let Some(query) = c.query() {
                    if ui
                        .button(if ab {
                            "复制 B 值"
                        } else {
                            "复制当前值"
                        })
                        .clicked()
                    {
                        ui.ctx().copy_text(value.clone());
                        ui.close_menu();
                    }
                    if ui.button("复制查询").clicked() {
                        ui.ctx().copy_text(query.clone());
                        ui.close_menu();
                    }
                }
            });
            ui.menu_button("更多", |ui| {
                if ui
                    .button(if self.fields.contains(field) {
                        "移除曲线"
                    } else {
                        "叠加到历史曲线"
                    })
                    .clicked()
                {
                    self.toggle_curve(field);
                    ui.close_menu();
                }
                if ui.button("变化和异常定位").clicked() {
                    self.fields = vec![field.clone()];
                    self.show_curves();
                    self.desk.navigation = true;
                    ui.close_menu();
                }
                if c.value.as_ref().is_some_and(Value::is_number) || self.limits.contains_key(field)
                {
                    ui.menu_button("异常阈值", |ui| self.rule_editor(ui, field));
                }
                if ui.button("导出完整属性历史 CSV…").clicked() {
                    self.export_field(out, field);
                    ui.close_menu();
                }
            });
        });
        resp.on_hover_ui(|ui| {
            ui.strong(format!("{} · {}", field.topic, field.name));
            if let Some((a, b)) = s.pair {
                let time = |r: Option<u32>| {
                    r.map(|r| stamp(f.ix.time(f.b, r)))
                        .unwrap_or_else(|| "无采样".into())
                };
                ui.label(format!(
                    "A {}  {before} · 采样 {}\nB {}  {value} · 采样 {}\n差异 {change}",
                    time(Some(a)),
                    time(c.before_sample),
                    time(Some(b)),
                    time(c.sample)
                ));
            } else {
                ui.label(format!("当前值 {value}\n前值 {before}   {change}"));
            }
            ui.colored_label(tint, &sample);
            if let Some(r) = c.sample {
                ui.label(stamp(f.ix.time(f.b, r)));
            }
            ui.weak("图钉切换监视 · 单击历史 · Ctrl+单击叠加 · 双击复制 · 右键过滤");
        });
    }
    fn close_history(&mut self) {
        self.fields.clear();
        self.max = false;
        self.mini = false;
        if self.mode == Mode::Changes {
            self.mode = Mode::All;
        }
    }
    fn history(&mut self, ui: &mut Ui, f: &Frame, favorites: &[Item], out: &mut Outcome) {
        let mut close = false;
        ScrollArea::horizontal()
            .id_salt("history_tools")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if self.max {
                        self.desk_buttons(ui);
                    }
                    if ui.small_button("×").on_hover_text("关闭历史").clicked() {
                        close = true
                    }
                    if ui
                        .small_button(if self.max { "还原" } else { "最大化" })
                        .clicked()
                    {
                        self.max = !self.max;
                        self.mini = false;
                    }
                    if !self.max {
                        if ui
                            .small_button(if self.history_float {
                                "停靠"
                            } else {
                                "浮动"
                            })
                            .clicked()
                        {
                            self.history_float = !self.history_float;
                            self.mini = false;
                        }
                        if !self.history_float
                            && ui
                                .small_button(if self.mini { "展开" } else { "收起" })
                                .clicked()
                        {
                            self.mini = !self.mini;
                        }
                    }
                    for (list, stats, title) in [
                        (false, false, "曲线"),
                        (true, false, "表格"),
                        (false, true, "统计"),
                    ] {
                        if ui
                            .selectable_label(
                                (self.list, self.history_stats) == (list, stats),
                                title,
                            )
                            .clicked()
                        {
                            self.list = list;
                            self.history_stats = stats;
                            self.mini = false;
                            self.data.focus_table = None;
                        }
                    }
                    ui.menu_button("＋", |ui| self.favorite_menu(ui, f, favorites, false))
                        .response
                        .on_hover_text("添加跨节点属性");
                    if !self.list && !self.history_stats {
                        if let Some((a, b)) = self.data.chart.selection {
                            if ui
                                .small_button("筛选选区")
                                .on_hover_text("在当前时钟下打开选中时间范围内所有 Topic 的消息")
                                .clicked()
                            {
                                out.range = Some((a, b, f.ix.clock));
                            }
                        }
                        if ui
                            .small_button("缩小")
                            .on_hover_text("缩小时间轴范围内的曲线")
                            .clicked()
                        {
                            self.data.chart.zoom_out();
                        }
                    }
                    if !self.list
                        && !self.history_stats
                        && ui
                            .small_button("复位")
                            .on_hover_text(
                                "双击复位 · 滚轮缩放 · 拖动平移 · Shift+拖选范围 · 单击定位",
                            )
                            .clicked()
                    {
                        self.data.chart.reset_view();
                        self.data.chart.selection = None;
                    }
                    if self.list {
                        if let Some(field) = self.fields.first() {
                            if ui.small_button("导出 CSV…").clicked() {
                                self.export_field(out, field)
                            }
                        }
                    } else if !self.history_stats && self.fields.len() > 1 {
                        ui.checkbox(&mut self.normalize, "独立刻度");
                    }
                    if let Some(h) = f.hist {
                        if let Some(job) = &self.data.history.job {
                            ui.weak(job.label("局部预览 · 读取完整历史"));
                        }
                        ui.add(
                            egui::Label::new(format!(
                                "{} 次变化   {}{}",
                                h.changes.len(),
                                h.stats,
                                if h.skipped > 0 {
                                    format!(" · 跳过 {} 条解码异常", h.skipped)
                                } else {
                                    String::new()
                                }
                            ))
                            .truncate(),
                        );
                    }
                })
            });
        if close {
            self.close_history();
            return;
        }
        if self.mini {
            return;
        }
        let mut remove = None;
        let mut promote = None;
        ScrollArea::horizontal().id_salt("legend").show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, field) in self.fields.iter().enumerate() {
                    let color = f
                        .hist
                        .and_then(|h| h.series.get(i))
                        .map_or(theme::p().dim, |s| s.color);
                    let title = format!("{} · {} · {}", field.node, field.topic, field.name);
                    if ui
                        .selectable_label(i == 0, RichText::new(title).color(color))
                        .on_hover_text("设为主属性 · 时间轴和历史表格跟随主属性")
                        .clicked()
                    {
                        promote = Some(i)
                    }
                    if ui.small_button("×").clicked() {
                        remove = Some(field.clone());
                    }
                }
            })
        });
        if let Some(k) = remove {
            self.toggle_curve(&k);
            return;
        }
        if let Some(i) = promote {
            self.fields.swap(0, i);
            return;
        }
        if self.fields.is_empty() || self.data.history.key.as_ref() != Some(&self.fields) {
            return;
        }
        if self.list {
            let field = self.fields[0].clone();
            self.sample_table(ui, f, &field);
            return;
        }
        let Some(h) = f.hist else {
            self.data.history.status(ui, "正在读取属性历史");
            return;
        };
        if self.history_stats {
            ScrollArea::vertical()
                .id_salt("series_stats")
                .show(ui, |ui| {
                    for (i, (series, summary)) in h.series.iter().zip(&h.summaries).enumerate() {
                        if ui
                            .selectable_label(
                                i == 0,
                                RichText::new(&series.name).color(series.color),
                            )
                            .on_hover_text("设为主属性")
                            .clicked()
                            && i < self.fields.len()
                        {
                            self.fields.swap(0, i);
                        }
                        ui.label(summary);
                    }
                });
            return;
        }
        let t = f.ix.time(f.b, self.row);
        let state = &mut self.data.chart;
        state.set_cursor(t, self.row as usize);
        if self.data.cursor.replace(self.row) != Some(self.row)
            && state.view.is_some_and(|(a, b)| t < a || t > b)
        {
            state.reset_view();
        }
        let bounds: Vec<_> = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| {
                let lim = self
                    .limits
                    .get(field)
                    .filter(|_| h.labels.get(i).is_some_and(Vec::is_empty))
                    .copied()
                    .unwrap_or_default();
                [lim.low, lim.high]
            })
            .collect();
        let overlay = chart::SnapshotOverlay {
            labels: &h.labels,
            gaps: &h.gaps,
            bounds: &bounds,
            anchors: self
                .anchors
                .map(|a| a.and_then(|v| v.row(f.ix, f.b)).map(|r| f.ix.time(f.b, r))),
        };
        let options = chart::PlotOptions {
            height: ui.available_height().max(1.),
            normalize: self.normalize && self.fields.len() > 1,
            threshold: None,
        };
        let series = if let Some(range) = state.view {
            if self.data.detail.as_ref().is_none_or(|(v, _)| *v != range) {
                self.data.detail = Some((range, h.detail(f.ix, f.b, range)));
            }
            &self.data.detail.as_ref().unwrap().1
        } else {
            &h.series
        };
        match chart::show_snapshot(ui, series, state, options, overlay) {
            Some(chart::PlotAction::Jump(r)) => {
                self.mode = Mode::All;
                self.jump(r as u32);
            }
            Some(chart::PlotAction::SelectRange(a, b)) => state.view = Some((a, b)),
            None => {}
        }
    }
}

impl Panel {
    fn focus_pages(&mut self, ix: &Index) {
        for (pos, _) in self.search.match_indices('[') {
            if let Some(i) = self.search[pos + 1..]
                .split_once(']')
                .and_then(|(s, _)| s.parse::<usize>().ok())
            {
                for &id in &ix.nodes[&self.node] {
                    let key = format!(
                        "{}\0{}\0{}",
                        self.node,
                        ix.streams[id].topic,
                        &self.search[..pos]
                    );
                    self.pages.insert(key, i / 100);
                }
                self.revision += 1;
            }
        }
    }
}
