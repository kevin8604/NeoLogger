//! The catalog is rebuilt on data changes. Search and expansion only project
//! it into row indices. Rendering never walks off-screen branches.
use crate::theme;
use egui::{self, Align2, FontId, RichText, Sense, Ui};
use neolog_core::{DocId, HistoryKind, McapCatalog, McapTopicSort};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const ROW_HEIGHT: f32 = 23.0;
const RECENT: usize = 24;

#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub enum Item {
    Group(String),
    Topic(String),
    Node(String),
    Field(String, String),
}

impl Item {
    fn name(&self) -> &str {
        match self {
            Self::Group(s) | Self::Topic(s) | Self::Node(s) | Self::Field(_, s) => s,
        }
    }

    fn path(&self) -> String {
        match self {
            Self::Field(topic, field) => format!("{topic} · {field}"),
            _ => self.name().to_owned(),
        }
    }

    fn history(&self, raw: bool) -> Option<HistoryKind> {
        Some(match self {
            Self::Group(_) => return None,
            Self::Topic(name) => HistoryKind::Topic(name.clone()),
            Self::Node(name) => HistoryKind::Node(name.clone()),
            Self::Field(topic, field) if raw => HistoryKind::Samples {
                topic: topic.clone(),
                field: field.clone(),
            },
            Self::Field(topic, field) => HistoryKind::Changes {
                topic: topic.clone(),
                field: field.clone(),
            },
        })
    }
}

#[derive(Clone, Debug)]
pub struct Curves {
    pub doc: DocId,
    pub fields: Vec<(String, String)>,
}

pub enum Action {
    Focus(Item),
    History(HistoryKind),
    Compare(HistoryKind),
    Plot(Curves, bool),
    Anomalies(Curves),
    Filter(String, String, String),
    FavoritesChanged,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Page {
    #[default]
    Topics,
    Favorites,
    Recent,
}

struct Entry {
    key: Item,
    label: String,
    search: String,
    summary: String,
    hint: String,
    numeric: bool,
    implicit_node: bool,
    children: Vec<usize>,
    // Indices refer to the catalog of this generation only.
    prop: Option<(usize, usize)>,
}

impl Entry {
    fn history(&self, raw: bool) -> Option<HistoryKind> {
        if self.implicit_node {
            return Some(HistoryKind::Topic(self.key.name().into()));
        }
        self.key.history(raw)
    }
    fn new(key: Item, label: &str, summary: String, hint: String) -> Self {
        let search = key.path().to_lowercase();
        Self {
            key,
            label: label.into(),
            search,
            summary,
            hint,
            numeric: false,
            implicit_node: false,
            children: Vec::new(),
            prop: None,
        }
    }
}

#[derive(Default)]
struct Index {
    rows: Vec<Entry>,
    ids: HashMap<Item, usize>,
    topics: Vec<usize>,
    nodes: Vec<usize>,
}

fn rate(hz: f64) -> String {
    if hz <= 0.0 {
        "—".into()
    } else if hz >= 10.0 {
        format!("{hz:.0} Hz")
    } else {
        format!("{hz:.1} Hz")
    }
}

fn gap(ns: i64) -> String {
    if ns >= 1_000_000_000 {
        format!("{:.2} s", ns as f64 / 1e9)
    } else {
        format!("{:.2} ms", ns as f64 / 1e6)
    }
}

fn short(s: &str) -> String {
    let mut text = s
        .chars()
        .take(48)
        .collect::<String>()
        .replace(['\n', '\r', '\t'], " ");
    if text.len() < s.len() {
        text.push('…');
    }
    text
}

impl Index {
    fn add(&mut self, entry: Entry) -> usize {
        let id = self.rows.len();
        self.ids.insert(entry.key.clone(), id);
        self.rows.push(entry);
        id
    }

    fn build(catalog: &McapCatalog, sort: McapTopicSort) -> Self {
        let mut index = Self::default();
        let mut order: Vec<_> = catalog.topics.iter().enumerate().collect();
        order.sort_by(|(_, a), (_, b)| {
            match sort {
                McapTopicSort::Name => a.name.cmp(&b.name),
                McapTopicSort::Frequency => b.hz().total_cmp(&a.hz()),
                McapTopicSort::Count => b.count.cmp(&a.count),
                McapTopicSort::Gap => b.max_gap_ns.cmp(&a.max_gap_ns),
            }
            .then_with(|| a.name.cmp(&b.name))
        });
        // Insert complete topics first, so /a and /a/b share their parent in
        // every sort order. Only groups occupy additional entries.
        for &(ti, t) in &order {
            let label = t
                .name
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(&t.name);
            let metric = match sort {
                McapTopicSort::Count => format!("{} 条", t.count),
                McapTopicSort::Gap => gap(t.max_gap_ns),
                _ => rate(t.hz()),
            };
            let id = index.add(Entry::new(
                Item::Topic(t.name.clone()),
                label,
                metric,
                format!(
                    "{} · {} 条 · {} · 最大间隙 {}",
                    t.schema,
                    t.count,
                    rate(t.hz()),
                    gap(t.max_gap_ns)
                ),
            ));
            for (pi, p) in t.props.iter().enumerate() {
                let hint = match (p.min, p.max) {
                    (Some(min), Some(max)) => format!(
                        "最近 {} · 范围 {min} ～ {max} · {} 次变化",
                        short(&p.last),
                        p.changes
                    ),
                    _ => format!("最近 {} · {} 次变化", short(&p.last), p.changes),
                };
                let mut prop = Entry::new(
                    Item::Field(t.name.clone(), p.path.clone()),
                    &p.path,
                    short(&p.last),
                    hint,
                );
                prop.prop = Some((ti, pi));
                prop.numeric = p.numeric;
                let child = index.add(prop);
                index.rows[id].children.push(child);
            }
        }
        let mut placed = HashSet::new();
        for (_, t) in order {
            let mut parent: Option<usize> = None;
            let leaf = index.ids[&Item::Topic(t.name.clone())];
            let groups = t
                .name
                .match_indices('/')
                .filter(|(pos, _)| *pos > 0)
                .take(32)
                .map(|(i, _)| &t.name[..i]);
            for path in groups.chain(std::iter::once(t.name.as_str())) {
                let id = if path == t.name {
                    leaf
                } else {
                    let key = Item::Group(path.into());
                    index
                        .ids
                        .get(&Item::Topic(path.into()))
                        .or_else(|| index.ids.get(&key))
                        .copied()
                        .unwrap_or_else(|| {
                            index.add(Entry::new(
                                key,
                                path.rsplit('/').next().unwrap_or(path),
                                String::new(),
                                String::new(),
                            ))
                        })
                };
                if placed.insert(id) {
                    if let Some(p) = parent {
                        index.rows[p].children.push(id);
                    } else {
                        index.topics.push(id);
                    }
                }
                parent = Some(id);
            }
        }
        for n in &catalog.nodes {
            let hz = if n.last_ns > n.first_ns {
                n.count.saturating_sub(1) as f64 * 1e9 / (n.last_ns - n.first_ns) as f64
            } else {
                0.0
            };
            let mut node = Entry::new(
                Item::Node(n.name.clone()),
                &n.name,
                rate(hz),
                format!("{} 条消息 · {} 个 Topic", n.count, n.topics.len()),
            );
            node.children = n
                .topics
                .iter()
                .filter_map(|t| index.ids.get(&Item::Topic(t.clone())).copied())
                .collect();
            let id = index.add(node);
            index.nodes.push(id);
        }
        index
    }
}

#[derive(Clone, Copy)]
struct Row {
    id: usize,
    depth: usize,
    flat: bool,
}

#[derive(Default)]
pub struct Tree {
    generation: Option<u64>,
    index: Index,
    page: Page,
    sort: McapTopicSort,
    query: String,
    expanded: HashSet<Item>,
    search_folded: HashSet<usize>,
    recent: Vec<Item>,
    dynamic: Vec<Item>,
    last_favorites: Vec<Item>,
    selected: Vec<Item>,
    visible: Vec<Row>,
    dirty: bool,
    reset_scroll: bool,
}

impl Tree {
    fn refresh(&mut self, generation: u64, catalog: &McapCatalog) {
        if self.generation == Some(generation) {
            return;
        }
        let first = self.index.rows.is_empty();
        self.index = Index::build(catalog, self.sort);
        self.dynamic.clear();
        self.generation = Some(generation);
        self.search_folded.clear();
        self.selected.retain(|key| self.index.ids.contains_key(key));
        self.expanded.retain(|key| self.index.ids.contains_key(key));
        if first {
            for &id in &self.index.topics {
                let entry = &self.index.rows[id];
                if matches!(entry.key, Item::Group(_)) {
                    self.expanded.insert(entry.key.clone());
                }
            }
        }
        self.dirty = true;
    }

    fn project(&mut self, favorites: &[Item]) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.visible.clear();
        let query = self.query.trim().to_lowercase();
        if matches!(self.page, Page::Favorites | Page::Recent) {
            let list = if self.page == Page::Favorites {
                favorites
            } else {
                &self.recent
            };
            self.visible.extend(list.iter().filter_map(|key| {
                self.index
                    .ids
                    .get(key)
                    .filter(|&&id| self.index.rows[id].search.contains(&query))
                    .map(|&id| Row {
                        id,
                        depth: 0,
                        flat: true,
                    })
            }));
            return;
        }
        for i in 0..self.index.topics.len() {
            self.visit(self.index.topics[i], 0, &query);
        }
        if !query.is_empty() {
            for &id in &self.index.nodes {
                let node = &self.index.rows[id];
                if !query.is_empty() && !node.search.contains(&query) {
                    continue;
                }
                self.visible.push(Row {
                    id,
                    depth: 0,
                    flat: false,
                });
                if self.opened(id) {
                    self.visible.extend(node.children.iter().map(|&id| Row {
                        id,
                        depth: 1,
                        flat: true,
                    }));
                }
            }
        }
    }

    fn visit(&mut self, id: usize, depth: usize, query: &str) {
        let start = self.visible.len();
        self.visible.push(Row {
            id,
            depth,
            flat: false,
        });
        if query.is_empty() && !self.opened(id) {
            return;
        }
        for i in 0..self.index.rows[id].children.len() {
            self.visit(self.index.rows[id].children[i], depth + 1, query);
        }
        if !query.is_empty() {
            if self.visible.len() == start + 1 && !self.index.rows[id].search.contains(query) {
                self.visible.pop();
            } else if self.search_folded.contains(&id) {
                self.visible.truncate(start + 1);
            }
        }
    }

    fn opened(&self, id: usize) -> bool {
        if self.query.trim().is_empty() {
            self.expanded.contains(&self.index.rows[id].key)
        } else {
            !self.search_folded.contains(&id)
        }
    }

    fn toggle(&mut self, id: usize) {
        if self.query.trim().is_empty() {
            let key = &self.index.rows[id].key;
            if !self.expanded.remove(key) {
                self.expanded.insert(key.clone());
            }
        } else if !self.search_folded.remove(&id) {
            self.search_folded.insert(id);
        }
        self.dirty = true;
    }

    fn select(&mut self, id: usize, ctrl: bool) {
        let key = &self.index.rows[id].key;
        if !ctrl || !self.index.rows[id].numeric {
            self.selected.clear();
        }
        self.selected
            .retain(|k| self.index.rows[self.index.ids[k]].numeric);
        if let Some(i) = self.selected.iter().position(|k| k == key) {
            self.selected.remove(i);
        } else if self.selected.len() < 8 {
            self.selected.push(key.clone());
        }
    }

    fn curves(&self, doc: DocId, id: usize) -> Curves {
        let key = &self.index.rows[id].key;
        let fields = if self.selected.contains(key) {
            self.selected.as_slice()
        } else {
            std::slice::from_ref(key)
        };
        Curves {
            doc,
            fields: fields
                .iter()
                .filter_map(|k| {
                    if let Item::Field(t, f) = k {
                        Some((t.clone(), f.clone()))
                    } else {
                        None
                    }
                })
                .collect(),
        }
    }
}

enum Gesture {
    Toggle,
    Select(bool),
    History(bool),
    Compare,
    Star,
    Plot(bool),
    Anomalies,
    Filter,
    Check,
}

impl Tree {
    pub fn switch(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.search_folded.clear();
            self.query.clear();
            self.reset_scroll = true;
            self.dirty = true;
        }
    }
    pub fn remember(&mut self, key: Item) {
        self.recent.retain(|item| item != &key);
        self.recent.insert(0, key);
        self.recent.truncate(RECENT);
        if self.page == Page::Recent {
            self.dirty = true;
        }
    }
    // ROS fields decoded on demand need not exist in the opening catalog.
    fn include_dynamic(&mut self, favorites: &[Item], has_node: impl Fn(&str) -> bool) {
        // Only keep dynamic entries while referenced. They are appended after catalog rows.
        for key in self.dynamic.drain(..) {
            self.index.ids.remove(&key);
            self.index.rows.pop();
        }
        for key in favorites.iter().chain(&self.recent) {
            if self.index.ids.contains_key(key) {
                continue;
            }
            let entry = match key {
                Item::Field(topic, name)
                    if self.index.ids.contains_key(&Item::Topic(topic.clone())) =>
                {
                    Entry::new(key.clone(), name, String::new(), key.path())
                }
                // The snapshot tree uses the topic as the node for messages with no publisher.
                Item::Node(name)
                    if has_node(name)
                        && self.index.ids.contains_key(&Item::Topic(name.clone())) =>
                {
                    let mut entry = Entry::new(
                        key.clone(),
                        name,
                        String::new(),
                        format!("无发布者 · {name}"),
                    );
                    entry.implicit_node = true;
                    entry
                }
                _ => continue,
            };
            self.dynamic.push(key.clone());
            self.index.add(entry);
        }
        self.selected
            .retain(|item| self.index.ids.contains_key(item));
    }
    pub fn show(
        &mut self,
        ui: &mut Ui,
        (doc, generation): (DocId, u64),
        catalog: &McapCatalog,
        has_node: impl Fn(&str) -> bool,
        checked: &mut HashSet<String>,
        favorites: &mut Vec<Item>,
    ) -> Option<Action> {
        let tree = self;
        ui.horizontal(|ui| {
            let search = ui.add(
                egui::TextEdit::singleline(&mut tree.query)
                    .hint_text("搜索 Topic、节点或属性")
                    .desired_width((ui.available_width() - 54.0).max(32.0)),
            );
            let clear = ui.small_button("×").clicked()
                || (search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)));
            if clear {
                tree.query.clear();
            }
            if search.changed() || clear {
                tree.search_folded.clear();
                tree.dirty = true;
                tree.reset_scroll = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("···", |ui| {
                    if ui.button("全部展开").clicked() {
                        if tree.query.trim().is_empty() {
                            tree.expanded = tree
                                .index
                                .rows
                                .iter()
                                .filter(|e| !e.children.is_empty())
                                .map(|e| e.key.clone())
                                .collect();
                        }
                        tree.search_folded.clear();
                        tree.dirty = true;
                        ui.close_menu();
                    }
                    if ui.button("全部折叠").clicked() {
                        if tree.query.trim().is_empty() {
                            tree.expanded.clear();
                        } else {
                            tree.search_folded = (0..tree.index.rows.len()).collect();
                        }
                        tree.dirty = true;
                        ui.close_menu();
                    }
                    ui.separator();
                    for (sort, label) in [
                        (McapTopicSort::Name, "按名称"),
                        (McapTopicSort::Frequency, "按频率"),
                        (McapTopicSort::Count, "按消息数"),
                        (McapTopicSort::Gap, "按最大间隙"),
                    ] {
                        if ui.selectable_value(&mut tree.sort, sort, label).changed() {
                            tree.generation = None;
                            tree.reset_scroll = true;
                            ui.close_menu();
                        }
                    }
                })
                .response
                .on_hover_text("展开、折叠与排序");
            });
        });
        if tree.generation != Some(generation) {
            tree.refresh(generation, catalog);
            checked.retain(|name| tree.index.ids.contains_key(&Item::Topic(name.clone())));
        }
        if matches!(tree.page, Page::Favorites | Page::Recent) {
            if tree.last_favorites != *favorites {
                tree.last_favorites.clone_from(favorites);
                tree.dirty = true;
            }
            if tree.dirty {
                tree.include_dynamic(favorites, has_node);
            }
        }
        tree.project(favorites);
        let mut event = None;
        if !tree.query.trim().is_empty() {
            ui.weak(format!("匹配 {} 行（含上级）", tree.visible.len()));
        }
        // Keep row coordinates stable between the two presses of a double click.
        ui.allocate_ui(egui::vec2(ui.available_width(), 22.0), |ui| {
            if tree.selected.len() > 1 {
                ui.horizontal(|ui| {
                    ui.label(format!("{} / 8 项", tree.selected.len()));
                    if ui.small_button("绘制曲线").clicked() {
                        event = Some((tree.index.ids[&tree.selected[0]], Gesture::Plot(false)));
                    }
                    if ui.small_button("清除").clicked() {
                        tree.selected.clear();
                    }
                });
            } else if let Some(key) = tree.selected.first() {
                let e = &tree.index.rows[tree.index.ids[key]];
                ui.add(
                    egui::Label::new(RichText::new(&e.hint).size(11.0).color(theme::p().dim))
                        .truncate(),
                )
                .on_hover_text(format!("{}\n{}", e.key.path(), e.hint));
            } else {
                ui.label(
                    RichText::new("双击查看历史或曲线 · Ctrl 多选属性")
                        .size(11.0)
                        .color(theme::p().dim),
                );
            }
        });
        if tree.visible.is_empty() {
            ui.weak(if !tree.query.trim().is_empty() {
                "没有匹配项，试试字段名或节点名"
            } else {
                match tree.page {
                    Page::Favorites => "悬停行并点星标，收藏 Topic、节点或属性",
                    Page::Recent => "打开历史或曲线后会出现在这里",
                    _ => "没有可用的 Topic",
                }
            });
            return None;
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt(("mcap-tree", doc, tree.page))
            .auto_shrink([false, false]);
        if std::mem::take(&mut tree.reset_scroll) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show_rows(ui, ROW_HEIGHT, tree.visible.len(), |ui, range| {
            for i in range {
                let row = tree.visible[i];
                let e = &tree.index.rows[row.id];
                if let Some(g) =
                    tree.paint_row(ui, doc, i, checked, favorites.contains(&e.key), catalog)
                {
                    event = Some((row.id, g));
                }
            }
        });
        let (id, gesture) = event?;
        let entry = &tree.index.rows[id];
        let key = entry.key.clone();
        let action = match gesture {
            Gesture::Toggle => {
                tree.toggle(id);
                return None;
            }
            Gesture::Select(ctrl) => {
                tree.select(id, ctrl);
                if !ctrl && matches!(key, Item::Node(_) | Item::Topic(_)) {
                    return Some(Action::Focus(key));
                }
                return None;
            }
            Gesture::Check => {
                if let Item::Topic(name) = key {
                    if !checked.remove(&name) {
                        checked.insert(name);
                    }
                }
                return None;
            }
            Gesture::Star => {
                if let Some(i) = favorites.iter().position(|k| k == &key) {
                    favorites.remove(i);
                } else {
                    favorites.insert(0, key);
                }
                tree.dirty = true;
                return Some(Action::FavoritesChanged);
            }
            Gesture::History(raw) => Action::History(entry.history(raw)?),
            Gesture::Compare => Action::Compare(entry.history(false)?),
            Gesture::Plot(add) => Action::Plot(tree.curves(doc, id), add),
            Gesture::Anomalies => Action::Anomalies(tree.curves(doc, id)),
            Gesture::Filter => {
                let (t, p) = entry.prop?;
                let topic = &catalog.topics[t];
                let prop = &topic.props[p];
                Action::Filter(topic.name.clone(), prop.path.clone(), prop.last.clone())
            }
        };
        tree.remember(key);
        Some(action)
    }
}

impl Tree {
    fn paint_row(
        &self,
        ui: &mut Ui,
        doc: DocId,
        i: usize,
        checked: &HashSet<String>,
        starred: bool,
        catalog: &McapCatalog,
    ) -> Option<Gesture> {
        let row = self.visible[i];
        let entry = &self.index.rows[row.id];
        let key = &entry.key;
        let group = matches!(key, Item::Group(_));
        let topic = matches!(key, Item::Topic(_));
        let field = matches!(key, Item::Field(..));
        let expanded = self.opened(row.id);
        let selected = self.selected.contains(key);
        let palette = theme::p();
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
        let hover = ui.rect_contains_pointer(rect);
        if hover || selected {
            ui.painter().rect_filled(
                rect,
                3.0,
                if selected {
                    palette.accent_soft
                } else {
                    palette.surface_high
                },
            );
        }
        let mut event = None;
        let base = ui.id().with(("entry", doc, i, row.id));
        let mut left = rect.left() + (row.depth as f32 * 11.0).min(rect.width() * 0.25);
        let mut right = rect.right() - 4.0;
        let button = |x: f32, icon: char, tip: &str, on: bool| {
            let r =
                egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(21.0, ROW_HEIGHT));
            let resp = ui
                .interact(r, base.with(icon), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            ui.painter().text(
                r.center(),
                Align2::CENTER_CENTER,
                icon,
                FontId::proportional(12.0),
                if on || resp.hovered() {
                    palette.accent_strong
                } else {
                    palette.dim
                },
            );
            resp.clicked()
        };
        if !row.flat
            && !entry.children.is_empty()
            && button(left, if expanded { '▾' } else { '▸' }, "展开或折叠", false)
        {
            event = Some(Gesture::Toggle);
        }
        left += 21.0;
        if topic {
            let on = checked.contains(key.name());
            if button(left, if on { '☑' } else { '☐' }, "选择 Topic 组合", on) {
                event = Some(Gesture::Check);
            }
            left += 21.0;
        }
        if !group && (hover || starred) {
            right -= 21.0;
            if button(
                right,
                theme::ICON_PRESET,
                if starred { "取消收藏" } else { "收藏" },
                starred,
            ) {
                event = Some(Gesture::Star);
            }
        }
        if !group && hover {
            right -= 21.0;
            if button(
                right,
                theme::ICON_HISTORY,
                if field {
                    "变化历史"
                } else {
                    "消息历史"
                },
                false,
            ) {
                event = Some(Gesture::History(false));
            }
            if entry.numeric {
                right -= 21.0;
                if button(right, theme::ICON_STATS, "查看曲线 · Ctrl 多选", false) {
                    event = Some(Gesture::Plot(false));
                }
            }
        } else if !entry.summary.is_empty() {
            let metric_width = ((right - left) * 0.39).min(115.0);
            let clip = egui::Rect::from_min_max(
                egui::pos2(right - metric_width, rect.top()),
                egui::pos2(right, rect.bottom()),
            );
            let galley = ui.painter().layout_no_wrap(
                entry.summary.clone(),
                FontId::proportional(11.0),
                palette.dim,
            );
            let width = galley.size().x.min(metric_width);
            ui.painter().with_clip_rect(clip).galley(
                egui::pos2(right - width - 1.0, rect.center().y - galley.size().y / 2.0),
                galley,
                palette.dim,
            );
            right -= width + 5.0;
        }
        let body = egui::Rect::from_min_max(
            egui::pos2(left, rect.top()),
            egui::pos2(right.max(left + 1.0), rect.bottom()),
        );
        let sense = if entry.numeric {
            Sense::click_and_drag()
        } else {
            Sense::click()
        };
        let resp = ui
            .interact(body, base, sense)
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let text = if row.flat {
            key.path()
        } else if matches!(key, Item::Node(_)) {
            format!("节点  {}", entry.label)
        } else {
            entry.label.clone()
        };
        let color = if selected {
            palette.accent_strong
        } else if field {
            palette.dim
        } else {
            palette.text
        };
        let mut job =
            egui::text::LayoutJob::simple_singleline(text, FontId::proportional(12.0), color);
        job.wrap.max_width = body.width();
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let galley = ui.fonts(|f| f.layout_job(job));
        ui.painter().with_clip_rect(body).galley(
            egui::pos2(left, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
        if resp.drag_started() && entry.numeric {
            resp.dnd_set_drag_payload(self.curves(doc, row.id));
        }
        if resp.double_clicked() && !group {
            event = Some(if entry.numeric {
                Gesture::Plot(false)
            } else {
                Gesture::History(false)
            });
        } else if resp.clicked() {
            event = Some(if group {
                Gesture::Toggle
            } else {
                Gesture::Select(ui.input(|i| i.modifiers.command || i.modifiers.ctrl))
            });
        }
        if !group {
            resp.context_menu(|ui| {
                let mut item = |label: &str, g| {
                    if ui.button(label).clicked() {
                        event = Some(g);
                        ui.close_menu();
                    }
                };
                if entry.numeric {
                    item("查看时序曲线", Gesture::Plot(false));
                    item("添加到当前曲线", Gesture::Plot(true));
                    item("设置异常条件", Gesture::Anomalies);
                }
                item(
                    if field {
                        "变化历史"
                    } else {
                        "消息历史"
                    },
                    Gesture::History(false),
                );
                if field {
                    item("原始采样", Gesture::History(true));
                    if entry.prop.is_some() {
                        item("按最近值过滤", Gesture::Filter);
                    }
                }
                item("在右侧对照历史", Gesture::Compare);
                if topic {
                    item("切换 Topic 勾选", Gesture::Check);
                }
                item(
                    if starred {
                        "取消收藏"
                    } else {
                        "添加收藏"
                    },
                    Gesture::Star,
                );
                ui.separator();
                if ui
                    .button(if field {
                        "复制属性路径"
                    } else {
                        "复制名称"
                    })
                    .clicked()
                {
                    ui.ctx().copy_text(key.name().to_owned());
                    ui.close_menu();
                }
                if let Some((t, p)) = entry.prop {
                    if ui.button("复制最近值").clicked() {
                        ui.ctx().copy_text(catalog.topics[t].props[p].last.clone());
                        ui.close_menu();
                    }
                }
            });
        }
        resp.on_hover_ui(|ui| {
            ui.set_max_width(380.0);
            ui.strong(key.path());
            if !entry.hint.is_empty() {
                ui.label(&entry.hint);
            }
            if entry.numeric {
                ui.weak("双击绘图 · Ctrl 多选 · 拖入分析窗口叠加，拖入日志区对照历史");
            } else if !group {
                ui.weak("双击查看历史 · 右键更多操作");
            }
        });
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neolog_core::{McapNode, McapProp, McapTopic};

    fn catalog() -> McapCatalog {
        let topic = McapTopic {
            name: "/vehicle/speed".into(),
            schema: "json".into(),
            log_like: false,
            count: 5,
            first_ns: 1,
            last_ns: 100,
            max_gap_ns: 23,
            props: vec![
                McapProp {
                    path: "velocity".into(),
                    numeric: true,
                    min: Some(0.0),
                    max: Some(2.0),
                    last: "2".into(),
                    count: 5,
                    changes: 3,
                },
                McapProp {
                    path: "state".into(),
                    numeric: false,
                    min: None,
                    max: None,
                    last: "idle".into(),
                    count: 5,
                    changes: 1,
                },
            ],
        };
        McapCatalog {
            nodes: vec![McapNode {
                name: "Driver".into(),
                topics: vec![topic.name.clone()],
                count: 5,
                first_ns: 1,
                last_ns: 100,
            }],
            topics: vec![topic],
            ..Default::default()
        }
    }

    #[test]
    fn unified_search_preserves_manual_expansion_and_matches_node_and_field() {
        let c = catalog();
        let mut tree = Tree::default();
        tree.refresh(1, &c);
        tree.project(&[]);
        assert_eq!(tree.visible.len(), 2);
        tree.toggle(tree.index.topics[0]);
        tree.project(&[]);
        assert_eq!(tree.visible.len(), 1);
        for (query, n) in [("VELOCITY", 3), ("Driver", 2), ("absent", 0), ("", 1)] {
            tree.query = query.into();
            tree.dirty = true;
            tree.project(&[]);
            assert_eq!(tree.visible.len(), n, "{query}");
        }
    }

    #[test]
    fn generation_rebuilds_stale_values_and_maintains_favorites_and_multi_selection() {
        let mut c = catalog();
        let mut other = c.topics[0].clone();
        other.name = "/vehicle".into();
        other.count = 100;
        c.topics.push(other);
        let mut tree = Tree {
            sort: McapTopicSort::Count,
            ..Default::default()
        };
        tree.refresh(1, &c);
        let a = Item::Field("/vehicle".into(), "velocity".into());
        let b = Item::Field("/vehicle/speed".into(), "velocity".into());
        tree.select(tree.index.ids[&a], false);
        tree.select(tree.index.ids[&b], true);
        assert_eq!(tree.curves(7, tree.index.ids[&b]).fields.len(), 2);
        tree.page = Page::Favorites;
        tree.project(&[a.clone(), b.clone()]);
        assert_eq!(tree.visible.len(), 2);
        c.topics[0].props[0].last = "47".into();
        tree.refresh(1, &c);
        assert_eq!(tree.index.rows[tree.index.ids[&b]].summary, "2");
        c.topics.pop();
        tree.refresh(2, &c);
        tree.project(&[a, b.clone()]);
        assert_eq!(tree.visible.len(), 1);
        assert_eq!(tree.selected.as_slice(), std::slice::from_ref(&b));
        assert_eq!(tree.index.rows[tree.index.ids[&b]].summary, "47");
    }

    #[test]
    fn on_demand_fields_are_available_in_favorites_and_recent_only() {
        let mut tree = Tree::default();
        tree.refresh(1, &catalog());
        let base = tree.index.rows.len();
        let field = Item::Field("/vehicle/speed".into(), "drive.limits.max".into());
        tree.switch(Page::Favorites);
        tree.include_dynamic(std::slice::from_ref(&field), |_| false);
        tree.project(std::slice::from_ref(&field));
        assert_eq!(tree.visible.len(), 1);
        tree.switch(Page::Recent);
        tree.remember(field);
        tree.include_dynamic(&[], |_| false);
        tree.project(&[]);
        assert_eq!(tree.visible.len(), 1);
        tree.recent.clear();
        tree.include_dynamic(&[], |_| false);
        assert_eq!(tree.index.rows.len(), base);
    }

    #[test]
    fn unnamed_publishers_keep_their_favorites_and_open_topic_history() {
        let mut tree = Tree::default();
        tree.refresh(1, &catalog());
        let topic = "/vehicle/speed";
        let favorites = [Item::Node(topic.into())];
        tree.switch(Page::Favorites);
        tree.include_dynamic(&favorites, |n| n == topic);
        tree.project(&favorites);
        assert_eq!(tree.visible.len(), 1);
        assert!(
            matches!(tree.index.rows[tree.visible[0].id].history(false),Some(HistoryKind::Topic(t)) if t==topic)
        );
        tree.refresh(2, &catalog());
        tree.include_dynamic(&favorites, |_| false);
        tree.project(&favorites);
        assert!(tree.visible.is_empty());
    }

    fn frame(
        ctx: &egui::Context,
        browser: &mut Tree,
        c: &McapCatalog,
        events: Vec<egui::Event>,
        time: f64,
    ) -> (Option<Action>, Vec<(String, egui::Pos2)>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(310.0, 330.0),
            )),
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut action = None;
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                if let Some(a) =
                    browser.show(ui, (0, 1), c, |_| false, &mut HashSet::new(), &mut vec![])
                {
                    action = Some(a);
                }
            });
        });
        let texts = output
            .shapes
            .into_iter()
            .filter_map(|shape| {
                if let egui::Shape::Text(t) = shape.shape {
                    Some((
                        t.galley.text().to_string(),
                        t.visual_bounding_rect().center(),
                    ))
                } else {
                    None
                }
            })
            .collect();
        (action, texts)
    }

    #[test]
    fn virtual_tree_double_click_opens_correct_field_without_row_drift() {
        let mut c = catalog();
        for i in 0..2000 {
            let mut prop = c.topics[0].props[0].clone();
            prop.path = format!("value{i}");
            c.topics[0].props.push(prop);
        }
        let ctx = egui::Context::default();
        let mut browser = Tree::default();
        let tree = &mut browser;
        tree.refresh(1, &c);
        tree.expanded.insert(Item::Topic("/vehicle/speed".into()));
        let (_, texts) = frame(&ctx, &mut browser, &c, vec![], 0.0);
        assert_eq!(browser.visible.len(), 2004);
        assert!(texts.len() < 80, "should only lay out visible rows");
        let pos = texts.iter().find(|(s, _)| s == "velocity").unwrap().1;
        let mut result = None;
        for (i, pressed) in [true, false, true, false].into_iter().enumerate() {
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let (event, labels) = frame(&ctx, &mut browser, &c, events, (i + 1) as f64 * 0.05);
            assert_eq!(
                labels.iter().find(|(s, _)| s == "velocity").unwrap().1.y,
                pos.y
            );
            result = event.or(result);
        }
        let Some(Action::Plot(request, false)) = result else {
            panic!("expected direct plot");
        };
        assert_eq!(
            request.fields,
            [("/vehicle/speed".into(), "velocity".into())]
        );
        assert_eq!(browser.recent.len(), 1);
        let scroll = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -800.0),
            modifiers: egui::Modifiers::NONE,
        };
        frame(
            &ctx,
            &mut browser,
            &c,
            vec![egui::Event::PointerMoved(pos), scroll],
            0.35,
        );
        let (_, after) = frame(&ctx, &mut browser, &c, vec![], 0.45);
        assert!(after.iter().any(|(text, _)| text.starts_with("value")));
        assert!(!after.iter().any(|(text, _)| text == "velocity"));
        assert!(after.len() < 80);
    }
}
