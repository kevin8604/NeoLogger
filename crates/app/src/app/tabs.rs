//! A file row, at most two sibling rows, and an on-demand tree.
use super::*;
use egui::{vec2, Id, Sense};

#[derive(Default)]
pub(super) struct TabState {
    collapsed: HashSet<ViewId>,
    pub(super) reveal: bool,
    locate: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Action {
    Select(ViewId),
    Exact(ViewId),
    New(ViewId),
    Sort(ViewId, &'static str),
    Rename(ViewId),
    Duplicate(ViewId),
    Pin(ViewId),
    Side(ViewId),
    Close(ViewId),
    Others(ViewId),
    Move(ViewId, ViewId),
    Tree,
}

#[derive(Clone, Copy)]
struct Drag(ViewId);

/// The root and each visited branch remember their own last destination.
pub(super) fn remember(leaves: &mut HashMap<ViewId, ViewId>, path: &[ViewId]) {
    if let Some(&leaf) = path.last() {
        for &id in path {
            leaves.insert(id, leaf);
        }
    }
}

fn destination(
    s: &Session,
    leaves: &HashMap<ViewId, ViewId>,
    active: &[ViewId],
    id: ViewId,
) -> ViewId {
    if active.contains(&id) {
        id
    } else {
        leaves
            .get(&id)
            .copied()
            .filter(|&v| under_root(s, v, id))
            .unwrap_or(id)
    }
}

/// Parents whose child strips are visible. A leaf itself needs no empty strip.
fn levels<'a>(s: &Session, path: &'a [ViewId]) -> &'a [ViewId] {
    let end = path.len()
        - usize::from(
            path.last()
                .and_then(|&v| s.view(v))
                .is_some_and(|n| n.children.is_empty()),
        );
    &path[end.saturating_sub(2)..end]
}

fn adjacent(s: &Session, id: ViewId, reverse: bool) -> Option<ViewId> {
    let siblings = s.siblings(id);
    let i = siblings.iter().position(|&v| v == id)?;
    let n = siblings.len();
    (n > 1).then(|| siblings[(i + if reverse { n - 1 } else { 1 }) % n])
}

// egui counts clicks by time across the entire window. Fast clicks on a
// parent and then its child must navigate, not open a rename dialog.
fn rename_click(r: &egui::Response) -> bool {
    if !r.clicked() {
        return false;
    }
    let key = Id::new("last-clicked-tab");
    let same = r.ctx.data_mut(|data| {
        let same = data.get_temp::<Id>(key) == Some(r.id);
        data.insert_temp(key, r.id);
        same
    });
    same && (r.double_clicked() || r.triple_clicked())
}

fn tree_id() -> Id {
    Id::new("nested-view-tree")
}

impl NeoLogApp {
    pub(super) fn tab_shortcut(&mut self, ctx: &egui::Context) -> bool {
        if ctx.memory(|m| m.is_popup_open(tree_id()))
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
        {
            ctx.memory_mut(|m| m.close_popup());
            return true;
        }
        if self.rename_open || self.notes.edit.is_some() {
            return false;
        }
        let Some(&id) = self.active.last() else {
            return false;
        };
        if self.snapshot_doc().is_none()
            && ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowUp))
        {
            if let Some(parent) = self.session.view(id).and_then(|n| n.parent) {
                self.perform_tab(Action::Exact(parent));
            }
            return true;
        }
        let reverse =
            ctx.input_mut(|i| i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab));
        if reverse || ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Tab)) {
            if let Some(next) = adjacent(&self.session, id, reverse) {
                self.perform_tab(Action::Select(next));
            }
            return true;
        }
        false
    }

    fn perform_tab(&mut self, action: Action) {
        match action {
            Action::Select(id) => {
                if self.active.first() == Some(&id) {
                    self.set_active_path(vec![id]);
                } else if self
                    .session
                    .view(id)
                    .is_some_and(|node| node.parent.is_none())
                {
                    self.activate_root(id);
                } else {
                    let leaf = destination(&self.session, &self.leaves, &self.active, id);
                    self.set_active_path(self.session.view_path(leaf));
                }
            }
            Action::Exact(id) => self.set_active_path(self.session.view_path(id)),
            Action::Sort(id, mode) => {
                if let Some((q, _)) = self
                    .session
                    .view(id)
                    .and_then(|v| v.query.rsplit_once(" order:"))
                {
                    self.start_edit(Edit::Replace(id, format!("{q} order:{mode}")));
                }
            }
            Action::New(parent) => {
                self.set_active_path(self.session.view_path(parent));
                self.filter_input.clear();
                self.focus_filter();
                self.status = "输入条件后按 Enter，在所选父视图下新建子标签".into();
            }
            Action::Rename(id) => self.open_rename(id),
            Action::Duplicate(id) => {
                if let Some(copy) = self.session.duplicate_view(id) {
                    self.set_active_path(self.session.view_path(copy));
                    self.status = "已复制当前标签，两个标签可以独立过滤".into();
                }
            }
            Action::Pin(id) => {
                if let Some(node) = self.session.view(id) {
                    self.session.pin_view(id, !node.pinned);
                    self.tabs.reveal = true;
                }
            }
            Action::Side(id) => self.place_side(id),
            Action::Close(id) => {
                if self
                    .session
                    .view(id)
                    .is_some_and(|node| node.parent.is_some())
                {
                    self.close_child_tab(id);
                } else if self.session.view(id).is_some() {
                    self.close_tab(id);
                }
            }
            Action::Others(id) => {
                let close: Vec<_> = self
                    .session
                    .siblings(id)
                    .iter()
                    .copied()
                    .filter(|&sib| sib != id && !self.session.branch_pinned(sib))
                    .collect();
                if !self.active.contains(&id) {
                    self.perform_tab(Action::Select(id));
                }
                for sib in close {
                    self.perform_tab(Action::Close(sib));
                }
            }
            Action::Move(id, target) => {
                if self.session.move_tab(id, target) {
                    self.tabs.reveal = true;
                }
            }
            Action::Tree => {}
        }
    }

    pub(super) fn tab_guard(&mut self, id: ViewId) -> bool {
        if self.session.branch_pinned(id) {
            self.status = "此分支包含固定标签，请先右键取消固定".into();
            return false;
        }
        true
    }

    /// Retarget remembered paths before removing the subtree, while ancestry is known.
    pub(super) fn forget_tabs(&mut self, id: ViewId) {
        let parent = self.session.view(id).and_then(|n| n.parent);
        let mut stack = vec![id];
        let mut removed = HashSet::new();
        while let Some(next) = stack.pop() {
            if let Some(node) = self.session.view(next) {
                stack.extend(node.children.iter().copied());
                removed.insert(next);
            }
        }
        self.tabs.collapsed.retain(|v| !removed.contains(v));
        self.leaves.retain(|v, leaf| {
            if removed.contains(v) {
                return false;
            }
            if removed.contains(leaf) {
                if let Some(p) = parent {
                    *leaf = p;
                } else {
                    return false;
                }
            }
            true
        });
        if self.side_view.is_some_and(|v| removed.contains(&v)) {
            self.side_view = None;
            self.side_scroll = None;
            self.side_selection = None;
            self.side_selected = None;
            self.side_wrap = Default::default();
            self.side_fold = Default::default();
            self.side_columns = Default::default();
            self.side_rows = Default::default();
        }
        if self.rename_target.is_some_and(|v| removed.contains(&v)) {
            self.rename_open = false;
            self.rename_target = None;
        }
    }
}

fn menu(ui: &mut Ui, s: &Session, id: ViewId, action: &mut Option<Action>) {
    let Some(node) = s.view(id) else { return };
    if node.filters.order.is_some()
        && matches!(node.base, Base::Merged(_))
        && matches!(
            node.query.rsplit_once(" order:"),
            Some((_, "file" | "time" | "level"))
        )
    {
        ui.menu_button("结果排序", |ui| {
            for (label, mode) in [("按时间", "time"), ("按文件", "file"), ("按级别", "level")]
            {
                if ui
                    .selectable_label(node.query.ends_with(mode), label)
                    .clicked()
                {
                    *action = Some(Action::Sort(id, mode));
                    ui.close_menu();
                }
            }
        });
    }
    let mut item = |ui: &mut Ui, icon, label, cmd| {
        if menu_item(ui, icon, label, None, true) {
            *action = Some(cmd)
        }
    };
    item(ui, theme::ICON_DERIVE, "新建子标签…", Action::New(id));
    item(ui, theme::ICON_RENAME, "重命名 / 备注…", Action::Rename(id));
    item(ui, theme::ICON_COPY, "复制标签", Action::Duplicate(id));
    if !node.query.is_empty() && menu_item(ui, theme::ICON_FILTER, "复制过滤条件", None, true)
    {
        ui.ctx().copy_text(node.query.clone());
    }
    item(
        ui,
        theme::ICON_PIN,
        if node.pinned {
            "取消固定"
        } else {
            "固定标签"
        },
        Action::Pin(id),
    );
    item(ui, theme::ICON_COMPARE, "固定到右侧对照", Action::Side(id));
    ui.separator();
    let others = s
        .siblings(id)
        .iter()
        .any(|&v| v != id && !s.branch_pinned(v));
    if menu_item(ui, theme::ICON_CLOSE, "关闭其他同级标签", None, others) {
        *action = Some(Action::Others(id));
    }
    let protected = s.branch_pinned(id);
    if menu_item(
        ui,
        theme::ICON_CLOSE,
        if protected {
            "包含固定标签"
        } else if node.children.is_empty() {
            "关闭标签"
        } else {
            "关闭标签及其子视图"
        },
        None,
        !protected,
    ) {
        *action = Some(Action::Close(id));
    }
}

// Keep suffixes such as log rotation numbers and IDs visible.
fn short_name(name: &str, limit: usize) -> String {
    let n = name.chars().count();
    if n <= limit {
        return name.to_owned();
    }
    let tail = limit / 3;
    name.chars()
        .take(limit - tail - 1)
        .chain(std::iter::once('…'))
        .chain(name.chars().skip(n - tail))
        .collect()
}

fn path_text(s: &Session, id: ViewId) -> String {
    s.view_path(id)
        .iter()
        .filter_map(|&v| s.view(v))
        .map(|n| n.title.as_str())
        .collect::<Vec<_>>()
        .join(" › ")
}

fn hint(s: &Session, id: ViewId) -> String {
    let Some(node) = s.view(id) else {
        return String::new();
    };
    let mut text = path_text(s, id);
    if !node.query.is_empty() {
        text.push_str(&format!("\n本层过滤　{}", node.query));
    }
    if !node.note.is_empty() {
        text.push_str(&format!("\n备注　{}", node.note));
    }
    text.push_str(&format!(
        "\n{} 行 · {} 个子标签",
        s.visible_len(id),
        node.children.len()
    ));
    if node.pinned {
        text.push_str("\n已固定，右键取消固定");
    }
    text
}

/// Draw one horizontally scrollable group. Only siblings can accept a drop.
struct Strip<'a> {
    session: &'a Session,
    active: &'a [ViewId],
    reveal: bool,
    action: Option<Action>,
}

impl Strip<'_> {
    fn tab(&mut self, ui: &mut Ui, id: ViewId, selected: bool) {
        let s = self.session;
        let Some(node) = s.view(id) else { return };
        let p = theme::p();
        let root = node.parent.is_none();
        let title = short_name(&node.title, if root { 22 } else { 18 });
        let label = if node.pinned {
            theme::marked(theme::ICON_PIN, &title)
        } else if root {
            theme::marked(
                if matches!(node.base, Base::Merged(_)) {
                    theme::ICON_LIBRARY
                } else {
                    theme::ICON_DOC
                },
                &title,
            )
        } else {
            title
        };
        let on_leaf = self.active.last() == Some(&id);
        let label = if !root && !node.children.is_empty() {
            format!("{label} ▾")
        } else {
            label
        };
        let frame = egui::Frame::none()
            .rounding(5.)
            .inner_margin(egui::Margin::symmetric(3., 0.))
            .fill(if selected {
                p.accent_soft
            } else if root {
                p.chrome
            } else {
                p.surface
            })
            .stroke(egui::Stroke::new(
                1.0_f32,
                if on_leaf {
                    p.accent
                } else if selected {
                    p.accent.gamma_multiply(0.65)
                } else {
                    p.border_soft
                },
            ));
        let cell = frame
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 1.;
                    ui.spacing_mut().button_padding.x = 3.;
                    let mut text = egui::text::LayoutJob::default();
                    text.append(
                        &label,
                        0.,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(if root { 12. } else { 11.5 }),
                            color: if selected { p.text } else { p.dim },
                            ..Default::default()
                        },
                    );
                    if !root {
                        text.append(
                            &format!("  {}", s.visible_len(id)),
                            0.,
                            egui::TextFormat {
                                font_id: egui::FontId::proportional(10.5),
                                color: if selected { p.accent_strong } else { p.dim },
                                ..Default::default()
                            },
                        );
                    }
                    let response = ui
                        .push_id(("tab-name", id), |ui| {
                            ui.add(
                                egui::Button::new(text)
                                    .frame(false)
                                    .min_size(vec2(0., if root { 21. } else { 19. }))
                                    .sense(Sense::click_and_drag()),
                            )
                        })
                        .inner;
                    if rename_click(&response) {
                        self.action = Some(Action::Rename(id));
                    } else if response.middle_clicked() {
                        self.action = Some(Action::Close(id));
                    } else if response.clicked() {
                        self.action = Some(Action::Select(id));
                    }
                    response.dnd_set_drag_payload(Drag(id));
                    response
                        .on_hover_ui(|ui| {
                            ui.label(hint(s, id));
                            ui.weak("双击改名 · 中键关闭 · 拖动排序");
                        })
                        .context_menu(|ui| menu(ui, s, id, &mut self.action));
                    if !node.pinned
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("×").size(11.).color(if selected {
                                        p.accent_strong
                                    } else {
                                        p.dim
                                    }),
                                )
                                .frame(false)
                                .min_size(vec2(13., 18.)),
                            )
                            .on_hover_text(if node.children.is_empty() {
                                "关闭标签"
                            } else {
                                "关闭标签及其全部子视图"
                            })
                            .clicked()
                    {
                        self.action = Some(Action::Close(id));
                    }
                });
            })
            .response;
        if selected && self.reveal {
            cell.scroll_to_me(None);
        }
        if let Some(drag) = cell.dnd_hover_payload::<Drag>() {
            if drag.0 != id
                && s.view(drag.0)
                    .is_some_and(|n| n.parent == node.parent && n.pinned == node.pinned)
            {
                let left = s.siblings(id).iter().position(|&v| v == drag.0)
                    > s.siblings(id).iter().position(|&v| v == id);
                let x = if left {
                    cell.rect.left()
                } else {
                    cell.rect.right()
                };
                ui.painter().vline(
                    x,
                    cell.rect.y_range(),
                    egui::Stroke::new(2.0_f32, p.accent_strong),
                );
                if cell.dnd_release_payload::<Drag>().is_some() {
                    self.action = Some(Action::Move(drag.0, id));
                }
            }
        }
    }

    fn group(&mut self, ui: &mut Ui, parent: Option<ViewId>, width: f32) {
        let s = self.session;
        let ids = match parent {
            Some(id) => s
                .view(id)
                .map(|n| n.children.as_slice())
                .unwrap_or_default(),
            None => s.roots(),
        };
        let h = if parent.is_some() { 22. } else { 25. };
        ui.allocate_ui_with_layout(
            vec2(width.max(40.), h),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.style_mut().always_scroll_the_only_direction = true;
                egui::ScrollArea::horizontal()
                    .id_salt(("tab-strip", parent))
                    .auto_shrink([false, true])
                    .max_height(h)
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.;
                            if ids.is_empty() {
                                ui.weak("打开日志后在此显示标签页");
                            }
                            for &id in ids {
                                self.tab(ui, id, self.active.contains(&id));
                            }
                        });
                    });
            },
        );
    }

    fn parent_button(&mut self, ui: &mut Ui, id: ViewId, full: bool) {
        let Some(node) = self.session.view(id) else {
            return;
        };
        let selected = self.active.last() == Some(&id);
        let name = if node.parent.is_none() {
            if node.query.is_empty() {
                "全部".to_string()
            } else {
                "根视图".to_string()
            }
        } else if full {
            format!("全部 {}", short_name(&node.title, 12))
        } else {
            short_name(&node.title, 9)
        };
        let label = RichText::new(name).size(11.5).color(if selected {
            theme::p().accent_strong
        } else {
            theme::p().dim
        });
        let r = ui.add(
            egui::Button::new(label)
                .selected(selected)
                .min_size(vec2(0., 19.)),
        );
        if r.clicked() {
            self.action = Some(Action::Exact(id));
        }
        if rename_click(&r) {
            self.action = Some(Action::Rename(id));
        }
        r.on_hover_ui(|ui| {
            ui.label(hint(self.session, id));
            ui.weak("回到这一层，保留下方的过滤标签");
        })
        .context_menu(|ui| menu(ui, self.session, id, &mut self.action));
    }

    fn level(&mut self, ui: &mut Ui, parent: ViewId, second: bool) {
        let s = self.session;
        ui.push_id(("level", parent), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.;
                ui.spacing_mut().button_padding = vec2(5., 1.);
                if second {
                    ui.add_space(13.);
                    ui.label(RichText::new("↳").size(12.).color(theme::p().faint));
                } else if self.active.first() != Some(&parent) {
                    // Only the leading row carries the compressed path.
                    let path = s.view_path(parent);
                    self.parent_button(ui, path[0], false);
                    let room = ui.available_width();
                    if path.len() > 2 {
                        if path.len() > 3 || room < 650. {
                            if ui
                                .small_button("…")
                                .on_hover_text(path_text(s, parent))
                                .clicked()
                            {
                                self.action = Some(Action::Tree);
                            }
                        }
                        if room >= 650. {
                            ui.weak("›");
                            self.parent_button(ui, path[path.len() - 2], false);
                        }
                    }
                    ui.weak("›");
                }
                self.parent_button(ui, parent, true);
                ui.separator();
                self.group(ui, Some(parent), ui.available_width() - 32.);
                if ui
                    .add(
                        egui::Button::new(RichText::new("＋").color(theme::p().accent_strong))
                            .frame(false),
                    )
                    .on_hover_ui(|ui| {
                        ui.label(format!("在「{}」下新建过滤标签", path_text(s, parent)));
                    })
                    .clicked()
                {
                    self.action = Some(Action::New(parent));
                }
            })
        });
    }
}

fn visible_tree(s: &Session, root: ViewId, collapsed: &HashSet<ViewId>) -> Vec<(ViewId, usize)> {
    let mut out = Vec::new();
    let mut todo = vec![(root, 0)];
    while let Some((id, depth)) = todo.pop() {
        let Some(node) = s.view(id) else { continue };
        out.push((id, depth));
        if !collapsed.contains(&id) {
            todo.extend(node.children.iter().rev().map(|&v| (v, depth + 1)));
        }
    }
    out
}

impl NeoLogApp {
    fn tree_button(&mut self, ui: &mut Ui) -> Option<Action> {
        let &root = self.active.first()?;
        let mut action = None;
        let key = tree_id();
        let button = ui
            .add(
                egui::Button::new(
                    RichText::new(theme::marked(theme::ICON_TREE, "视图树"))
                        .color(theme::p().accent_strong)
                        .size(11.5),
                )
                .selected(ui.memory(|m| m.is_popup_open(key))),
            )
            .on_hover_text("展开当前文件的全部视图 · Esc 收起");
        if button.clicked() {
            ui.memory_mut(|m| m.toggle_popup(key));
            self.reveal_tree();
        }
        egui::popup_below_widget(
            ui,
            key,
            &button,
            egui::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                ui.set_width((ui.ctx().screen_rect().width() - 44.).clamp(205., 355.));
                ui.horizontal(|ui| {
                    ui.strong("视图树");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            ui.memory_mut(|m| m.close_popup());
                        }
                        if ui.small_button("全部展开").clicked() {
                            self.tabs.collapsed.clear();
                        }
                        if ui.small_button("定位当前").clicked() {
                            self.reveal_tree();
                        }
                    });
                });
                ui.separator();
                let items = visible_tree(&self.session, root, &self.tabs.collapsed);
                let max_h = (ui.ctx().screen_rect().height() - 135.).clamp(80., 480.);
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt(("tree-scroll", root))
                    .max_height(max_h);
                if std::mem::take(&mut self.tabs.locate) {
                    let index = items
                        .iter()
                        .position(|(id, _)| self.active.last() == Some(id))
                        .unwrap_or(0);
                    scroll = scroll.vertical_scroll_offset(
                        (index as f32 * (22. + ui.spacing().item_spacing.y) - max_h / 2.).max(0.),
                    );
                }
                scroll.show_rows(ui, 22., items.len(), |ui, range| {
                    for &(id, depth) in &items[range] {
                        let Some(node) = self.session.view(id) else {
                            continue;
                        };
                        ui.push_id(id, |ui| {
                            ui.horizontal(|ui| {
                                ui.set_height(22.);
                                ui.spacing_mut().item_spacing.x = 2.;
                                ui.add_space((depth.min(8) * 13) as f32);
                                if node.children.is_empty() {
                                    ui.add_space(20.);
                                } else {
                                    let folded = self.tabs.collapsed.contains(&id);
                                    if ui
                                        .add_sized(
                                            [18., 20.],
                                            egui::Button::new(if folded { "▸" } else { "▾" })
                                                .frame(false),
                                        )
                                        .clicked()
                                    {
                                        if folded {
                                            self.tabs.collapsed.remove(&id);
                                        } else {
                                            self.tabs.collapsed.insert(id);
                                        }
                                    }
                                }
                                let active = self.active.last() == Some(&id);
                                let name = if node.pinned {
                                    theme::marked(theme::ICON_PIN, &node.title)
                                } else {
                                    node.title.clone()
                                };
                                let color = if self.active.contains(&id) {
                                    theme::p().accent_strong
                                } else {
                                    theme::p().text
                                };
                                let r = ui.add_sized(
                                    [(ui.available_width() - 68.).max(40.), 21.],
                                    egui::Button::new(RichText::new(name).size(12.).color(color))
                                        .truncate()
                                        .selected(active)
                                        .frame(active),
                                );
                                if r.clicked() {
                                    action = Some(Action::Exact(id));
                                }
                                r.on_hover_ui(|ui| {
                                    ui.label(hint(&self.session, id));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(self.session.visible_len(id).to_string())
                                            .size(11.)
                                            .color(theme::p().dim),
                                    );
                                });
                            })
                        });
                    }
                });
                if action.is_some() {
                    ui.memory_mut(|m| m.close_popup());
                }
            },
        );
        action
    }

    fn reveal_tree(&mut self) {
        for v in &self.active {
            self.tabs.collapsed.remove(v);
        }
        self.tabs.locate = true;
    }

    /// Keep reading modes in the file row even when no filters exist.
    fn reading_controls(&mut self, ui: &mut Ui, compact: bool) {
        let mode = self.reading();
        let choices = [
            (Reading::Plain, theme::ICON_PLAIN, "原文"),
            (Reading::Wrap, theme::ICON_WRAP, "换行"),
            (Reading::Fold, theme::ICON_FOLD, "折叠"),
            (Reading::Columns, theme::ICON_COLUMNS, "分列"),
        ];
        let mut buttons = |ui: &mut Ui| {
            ui.spacing_mut().item_spacing.x = 2.;
            ui.spacing_mut().button_padding.x = 4.;
            for (choice, icon, label) in choices {
                if mode_button(ui, icon, label, mode == choice) {
                    self.set_reading(choice);
                    if compact {
                        ui.close_menu();
                    }
                }
            }
            let follow = if self.follow && self.tail.paused {
                "暂停滚动"
            } else {
                "跟随"
            };
            if mode_button(ui, theme::ICON_FOLLOW, follow, self.follow) {
                self.set_follow(!self.follow);
                if compact {
                    ui.close_menu();
                }
            }
        };
        if compact {
            ui.menu_button(theme::ICON_DISPLAY.to_string(), buttons)
                .response
                .on_hover_text("阅读方式和跟随");
        } else {
            ui.scope(|ui| buttons(ui));
        }
        if let (Some(&id), Some(&root)) = (self.active.last(), self.active.first()) {
            let total = self
                .session
                .view_docs(root)
                .iter()
                .filter_map(|&d| self.session.doc(d))
                .map(|d| d.len())
                .sum::<usize>();
            let count = self.session.visible_len(id);
            if ui.available_width() > 65. {
                ui.label(
                    RichText::new(if compact || count == total {
                        format!("{count} 行")
                    } else {
                        format!("{count}/{total}")
                    })
                    .size(10.5)
                    .color(theme::p().dim),
                )
                .on_hover_ui(|ui| {
                    ui.label(format!(
                        "{}\n当前 {count} 行 · 文件共 {total} 行",
                        path_text(&self.session, id)
                    ));
                });
            }
        }
    }

    pub(super) fn file_tabs(&mut self, ui: &mut Ui) -> Option<Action> {
        let tree = self.tree_button(ui);
        let compact = ui.available_width() < 670.;
        let controls = if self.active.is_empty() {
            0.
        } else if compact {
            45.
        } else {
            405.
        };
        let mut strip = Strip {
            session: &self.session,
            active: &self.active,
            reveal: self.tabs.reveal,
            action: tree,
        };
        strip.group(ui, None, ui.available_width() - controls - 32.);
        if ui
            .add(egui::Button::new("＋").frame(false))
            .on_hover_text("打开日志文件 · Ctrl+O")
            .clicked()
        {
            self.open_requested = true;
        }
        let action = strip.action;
        if !self.active.is_empty() {
            self.reading_controls(ui, compact);
        }
        action
    }

    pub(super) fn nested_rows(&mut self, ui: &mut Ui, action: Option<Action>) {
        let mut strip = Strip {
            session: &self.session,
            active: &self.active,
            reveal: std::mem::take(&mut self.tabs.reveal),
            action,
        };
        for (i, &id) in levels(&self.session, &self.active).iter().enumerate() {
            strip.level(ui, id, i > 0);
        }
        match strip.action {
            Some(Action::Tree) => {
                self.reveal_tree();
                ui.memory_mut(|m| m.open_popup(tree_id()));
                ui.ctx().request_repaint();
            }
            Some(action) => {
                self.perform_tab(action);
                ui.ctx().request_repaint();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests;
