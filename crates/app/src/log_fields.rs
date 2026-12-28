//! Structured text rows, the F9 browser and the F8 inspector.
use crate::theme;
use eframe::egui::{self, RichText, Ui};
use neolog_core::{filter::exact_term, format_ts, LineRef, Session, ViewId};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub enum Action {
    Find,
    Query(String),
    Named(String, String),
    History(String, bool),
    Jump(usize),
    Locate(LineRef),
    MarkAll,
    ResultsView,
    Range(i64, i64),
}
pub type Fields = BTreeMap<String, String>;
fn flatten(value: &serde_json::Value, path: &str, fields: &mut Fields, depth: usize) {
    if depth > 12 || fields.len() >= 512 || path.len() > 1024 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let key = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                flatten(v, &key, fields, depth + 1);
            }
        }
        serde_json::Value::Null => {}
        _ => {
            fields.insert(
                path.to_owned(),
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string()),
            );
        }
    }
}
fn fields(s: &Session, lr: LineRef, details: bool) -> Fields {
    let line = s.line_text(lr);
    let p = s.plugin_for(lr.doc);
    let mut fields = Fields::new();
    if p.id() == "syslog" {
        for key in [
            "host",
            "process",
            "pid",
            "facility",
            "msgid",
            "timestamp",
            "message",
        ] {
            if let Some(value) = p.field(&line, key) {
                fields.insert(key.into(), value);
            }
        }
    }
    if let Some(level) = p.severity(&line) {
        fields.insert("@level".into(), level.label().into());
    }
    if let Some(module) = p.module(&line) {
        fields.insert("@module".into(), module.trim().into());
    }
    if line.len() <= 512 * 1024 {
        if let Some(json) = line
            .trim_start()
            .starts_with('{')
            .then(|| serde_json::from_str(&line).ok())
            .flatten()
        {
            flatten(&json, "", &mut fields, 0);
        } else {
            for (key, val) in neolog_core::plugin::kv_pairs(&line).take(512) {
                fields.entry(key.into()).or_insert_with(|| val.into());
            }
        }
        if details {
            for id in neolog_core::correlation_ids(p, &line) {
                fields.entry(id.key).or_insert(id.value);
            }
        }
    }
    fields
}
fn value(s: &Session, lr: LineRef, key: &str) -> Option<String> {
    let text = s.line_text(lr);
    neolog_core::correlate::inspector_field(s.plugin_for(lr.doc), &text, key)
}
fn title(k: &str) -> &str {
    match k {
        "@module" => "模块",
        "@level" => "级别",
        _ => k,
    }
}
fn query(k: &str, val: &str) -> String {
    match k {
        "@level" => format!("level={val}"),
        _ => exact_term(k, val),
    }
}
pub fn field_at(s: &Session, v: ViewId, i: usize, k: &str) -> Option<String> {
    let lr = s.line_ref(v, i)?;
    if s.doc(lr.doc)?.bag().is_some() {
        return None;
    }
    value(s, lr, k)
}
fn thread(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "tid"
            | "thread"
            | "threadname"
            | "thread_name"
            | "threadid"
            | "thread_id"
            | "thread.id"
            | "thread.name"
    )
}

#[derive(Default)]
pub struct Browser {
    key: Option<(ViewId, u64)>,
    cursor: usize,
    counts: BTreeMap<String, usize>,
    common: BTreeMap<(String, String), usize>,
    checked: BTreeSet<(String, String)>,
    search: String,
    active: String,
    needle: String,
    values: BTreeMap<String, usize>,
    scanned: usize,
    limited: bool,
    pending: Option<(f64, String)>,
}
fn add(values: &mut BTreeMap<String, usize>, val: String, limit: usize) -> bool {
    if let Some(n) = values.get_mut(&val) {
        *n += 1;
        true
    } else if values.len() < limit {
        values.insert(val, 1);
        true
    } else {
        false
    }
}
impl Browser {
    fn scan(&mut self, s: &Session, v: ViewId) -> bool {
        let key = Some((v, s.rows_rev(v)));
        if self.key != key {
            let same = self.key.is_some_and(|k| k.0 == v);
            if !same {
                *self = Self::default();
            }
            self.key = key;
            self.cursor = 0;
            self.counts.clear();
            self.common.clear();
            self.restart();
        }
        let start = Instant::now();
        let total = s.visible_len(v);
        while self.cursor < total {
            let i = self.cursor;
            self.cursor += 1;
            if let Some(lr) = s
                .line_ref(v, i)
                .filter(|l| s.doc(l.doc).is_some_and(|d| d.bag().is_none()))
            {
                for (k, val) in fields(s, lr, false) {
                    if k.len() > 256 {
                        continue;
                    }
                    if k == "@level" || k == "@module" || thread(&k) {
                        let id = (k.clone(), val);
                        if self.common.len() < 1024 || self.common.contains_key(&id) {
                            *self.common.entry(id).or_default() += 1;
                        }
                    }
                    if !k.starts_with('@') {
                        add(&mut self.counts, k, 1024);
                    }
                }
            }
            if i % 64 == 63 && start.elapsed() > Duration::from_millis(4) {
                return false;
            }
        }
        if !self.active.is_empty() {
            while self.scanned < total {
                let i = self.scanned;
                self.scanned += 1;
                if let Some(val) = field_at(s, v, i, &self.active) {
                    if val.len() <= 4096 && (self.needle.is_empty() || val.contains(&self.needle)) {
                        self.limited |= !add(&mut self.values, val, 200);
                    }
                }
                if i % 128 == 127 && start.elapsed() > Duration::from_millis(5) {
                    return false;
                }
            }
        }
        true
    }
    fn restart(&mut self) {
        self.scanned = 0;
        self.values.clear();
        self.limited = false;
    }
    fn choose(&mut self, k: &str) {
        self.active = k.to_string();
        self.needle.clear();
        self.restart();
    }
    fn choice(
        ui: &mut Ui,
        selected: &mut BTreeSet<(String, String)>,
        pending: &mut Option<(f64, String)>,
        k: &str,
        val: &str,
        n: usize,
    ) -> Option<Action> {
        let mut action = None;
        let key = (k.to_string(), val.to_string());
        let r = ui
            .add(
                egui::Button::new(format!("{}    {n}", val))
                    .selected(selected.contains(&key))
                    .frame(false)
                    .truncate(),
            )
            .on_hover_text(format!(
                "{k} = {val}\n点击筛选 · Ctrl 多选 · 双击打开独立子视图 · 右键排除"
            ));
        if r.clicked() {
            *pending = None;
            if ui.input(|i| i.modifiers.ctrl) {
                if !selected.remove(&key) {
                    selected.insert(key);
                }
            } else if r.double_clicked() {
                action = Some(Action::Named(
                    query(k, val),
                    format!("{} = {val}", title(k)),
                ));
            } else {
                // Keep the same target under the pointer until a double click is ruled out.
                *pending = Some((ui.input(|i| i.time) + 0.3, query(k, val)));
            }
        }
        r.context_menu(|ui| {
            if ui.button("排除此值").clicked() {
                action = Some(Action::Query(format!("!({})", query(k, val))));
                ui.close_menu();
            }
            if ui.button("查看字段历史").clicked() {
                action = Some(Action::History(k.into(), false));
                ui.close_menu();
            }
        });
        action
    }
    pub fn show(&mut self, ui: &mut Ui, s: &Session, v: ViewId) -> Option<Action> {
        let ready = self.scan(s, v);
        let mut action = None;
        if !ready {
            ui.ctx().request_repaint();
            ui.weak(format!(
                "统计中  {} / {}",
                if self.cursor < s.visible_len(v) {
                    self.cursor
                } else {
                    self.scanned
                },
                s.visible_len(v)
            ));
        }
        ui.add(
            egui::TextEdit::singleline(&mut self.search).hint_text("搜索级别、模块、线程和字段名"),
        );
        if !self.checked.is_empty() {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(format!("筛选选中项 ({})", self.checked.len()))
                    .clicked()
                {
                    action = Some(Action::Query(
                        self.checked
                            .iter()
                            .map(|(k, val)| query(k, val))
                            .collect::<Vec<_>>()
                            .join(" OR "),
                    ));
                }
                if ui.small_button("清空").clicked() {
                    self.checked.clear();
                }
            });
        }
        let search = self.search.to_lowercase();
        if !self.active.is_empty() {
            let k = self.active.clone();
            ui.horizontal_wrapped(|ui| {
                ui.strong(&k);
                if ui.small_button("历史").clicked() {
                    action = Some(Action::History(k.clone(), false));
                }
                if ui.small_button("曲线").clicked() {
                    action = Some(Action::History(k.clone(), true));
                }
                if ui.small_button("收起").clicked() {
                    self.choose("");
                }
            });
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.needle)
                        .hint_text("在此字段的全部值中检索"),
                )
                .changed()
            {
                self.restart();
            }
            if self.limited {
                ui.weak("仅列出前 200 个不同值，输入关键字缩小范围");
            }
            egui::ScrollArea::vertical()
                .id_salt("field-values")
                .max_height(180.)
                .show(ui, |ui| {
                    for (val, &n) in &self.values {
                        if let Some(a) =
                            Self::choice(ui, &mut self.checked, &mut self.pending, &k, val, n)
                        {
                            action = Some(a);
                        }
                    }
                });
        }
        let mut choose = None;
        egui::ScrollArea::vertical()
            .id_salt("facets")
            .show(ui, |ui| {
                for (group, label) in [
                    ("@level", "日志级别"),
                    ("@module", "模块"),
                    ("thread", "线程"),
                ] {
                    let list: Vec<_> = self
                        .common
                        .iter()
                        .filter(|((k, v), _)| {
                            (k == group || (group == "thread" && thread(k)))
                                && v.to_lowercase().contains(&search)
                        })
                        .collect();
                    if list.is_empty() {
                        continue;
                    }
                    egui::CollapsingHeader::new(format!("{label} · {}", list.len()))
                        .default_open(true)
                        .show(ui, |ui| {
                            for ((k, val), &n) in list {
                                if let Some(a) = Self::choice(
                                    ui,
                                    &mut self.checked,
                                    &mut self.pending,
                                    k,
                                    val,
                                    n,
                                ) {
                                    action = Some(a);
                                }
                            }
                        });
                }
                if self.common.len() >= 1024 || self.counts.len() >= 1024 {
                    ui.weak("分类过多，仅展示前 1024 项");
                }
                egui::CollapsingHeader::new(format!("结构化字段 · {}", self.counts.len()))
                    .default_open(true)
                    .show(ui, |ui| {
                        for (k, n) in &self.counts {
                            if !k.to_lowercase().contains(&search) {
                                continue;
                            }
                            let r = ui
                                .selectable_label(self.active == *k, format!("{k}   {n}"))
                                .on_hover_text("单击查看字段值，双击查看历史");
                            if r.double_clicked() {
                                action = Some(Action::History(k.clone(), false));
                            } else if r.clicked() {
                                choose = Some(k.clone());
                            }
                        }
                    });
            });
        if let Some(k) = choose {
            self.choose(&k);
            ui.ctx().request_repaint();
        }
        if action.is_some() || ui.input(|i| i.pointer.secondary_clicked()) {
            self.pending = None;
        }
        if let Some((when, _)) = &self.pending {
            let left = *when - ui.input(|i| i.time);
            if left <= 0. {
                let (_, q) = self.pending.take().unwrap();
                if left > -1.0 {
                    return Some(Action::Query(q));
                }
            } else {
                ui.ctx()
                    .request_repaint_after(Duration::from_secs_f64(left));
            }
        }
        action
    }
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Page {
    #[default]
    Fields,
    Raw,
    Compare,
}
#[derive(Default)]
pub struct Inspector {
    pub pin: Option<LineRef>,
    page: Page,
    changed: bool,
    cache: Option<(LineRef, u64, Fields)>,
    base: Option<(LineRef, u64, Fields)>,
}
impl Inspector {
    pub fn comparing(&self) -> bool {
        self.page == Page::Compare
    }
    fn load(cache: &mut Option<(LineRef, u64, Fields)>, s: &Session, l: LineRef) {
        if cache
            .as_ref()
            .is_none_or(|r| r.0 != l || r.1 != s.content_rev(l.doc))
        {
            *cache = Some((l, s.content_rev(l.doc), fields(s, l, true)));
        }
    }
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        s: &Session,
        selected: Option<LineRef>,
        open: &mut bool,
    ) -> Option<Action> {
        let width = (ctx.available_rect().width() * 0.42).max(1.);
        egui::SidePanel::right("text-inspector")
            .resizable(true)
            .default_width(360f32.min(width))
            .width_range(220f32.min(width)..=width)
            .show(ctx, |ui| {
                let mut action = None;
                ui.horizontal_wrapped(|ui| {
                    ui.strong("日志详情");
                    if self.pin.is_some() {
                        if ui.small_button("取消固定").clicked() {
                            self.pin = None;
                            self.page = Page::Fields;
                        }
                    } else if let Some(l) = selected {
                        if ui
                            .small_button("固定当前")
                            .on_hover_text("在对比页选择另一条日志")
                            .clicked()
                        {
                            self.pin = Some(l);
                        }
                    }
                    if ui.small_button("收起").clicked() {
                        *open = false;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.page, Page::Fields, "字段");
                    ui.selectable_value(&mut self.page, Page::Raw, "原文");
                    ui.selectable_value(&mut self.page, Page::Compare, "对比");
                });
                let compare = self.comparing();
                let Some(l) = (if compare {
                    selected
                } else {
                    self.pin.or(selected)
                })
                .filter(|l| {
                    s.doc(l.doc)
                        .is_some_and(|d| d.bag().is_none() && (l.line as usize) < d.len())
                }) else {
                    ui.weak("请选择普通日志行");
                    return None;
                };
                Self::load(&mut self.cache, s, l);
                let map = &self.cache.as_ref().unwrap().2;
                egui::ScrollArea::vertical()
                    .id_salt("detail-content")
                    .show(ui, |ui| {
                        ui.label(format!(
                            "{} · #{}  {}",
                            s.doc(l.doc).unwrap().short_name(),
                            l.line as usize + 1,
                            s.line_time(l).map(format_ts).unwrap_or_default()
                        ));
                        if ui.small_button("定位原文").clicked() {
                            action = Some(Action::Locate(l));
                        }
                        if self.page == Page::Raw {
                            let text = s.event_text(l);
                            if ui.small_button("复制完整事件").clicked() {
                                ctx.copy_text(text.clone());
                            }
                            ui.monospace(text);
                            return;
                        }
                        let mut old = None;
                        if compare {
                            let Some(base) = self.pin else {
                                ui.weak("先固定一条日志作为基准，再选择另一条");
                                return;
                            };
                            if !s
                                .doc(base.doc)
                                .is_some_and(|d| (base.line as usize) < d.len())
                            {
                                ui.weak("固定行已失效");
                                return;
                            }
                            Self::load(&mut self.base, s, base);
                            old = Some(&self.base.as_ref().unwrap().2);
                            ui.label(format!(
                                "基准 {} #{} → 当前",
                                s.doc(base.doc).unwrap().short_name(),
                                base.line as usize + 1
                            ));
                            ui.checkbox(&mut self.changed, "只显示变化");
                        }
                        let keys: BTreeSet<_> = map
                            .keys()
                            .chain(old.into_iter().flat_map(|m| m.keys()))
                            .collect();
                        if keys.is_empty() {
                            ui.weak("未解析出字段");
                        }
                        let mut count = 0;
                        for k in keys {
                            let val = map.get(k);
                            let prev = old.and_then(|m| m.get(k));
                            let changed = compare && prev != val;
                            if compare && self.changed && !changed {
                                continue;
                            }
                            count += 1;
                            ui.separator();
                            ui.horizontal_wrapped(|ui| {
                                if ui.link(title(k)).on_hover_text("复制字段路径").clicked() {
                                    ctx.copy_text(k.clone());
                                }
                                if ui.small_button("历史").clicked() {
                                    action = Some(Action::History(k.clone(), false));
                                }
                                if let Some(val) = val {
                                    if val.parse::<f64>().is_ok_and(f64::is_finite)
                                        && ui.small_button("曲线").clicked()
                                    {
                                        action = Some(Action::History(k.clone(), true));
                                    }
                                    if ui.small_button("筛选").clicked() {
                                        action = Some(Action::Query(query(k, val)));
                                    }
                                    if ui.small_button("排除").clicked() {
                                        action =
                                            Some(Action::Query(format!("!({})", query(k, val))));
                                    }
                                    if ui.small_button("复制值").clicked() {
                                        ctx.copy_text(val.clone());
                                    }
                                }
                            });
                            if changed {
                                ui.colored_label(
                                    theme::p().accent_strong,
                                    format!(
                                        "{} → {}",
                                        prev.map_or("新增", String::as_str),
                                        val.map_or("删除", String::as_str)
                                    ),
                                );
                            } else if let Some(val) = val {
                                ui.label(RichText::new(val).monospace());
                            }
                        }
                        if compare && self.changed && count == 0 {
                            ui.weak("没有字段变化");
                        }
                        if s.line_text(l).len() > 512 * 1024 || map.len() >= 512 {
                            ui.weak("仅显示已解析的部分字段");
                        }
                        ui.separator();
                        let current = s.line_text(l);
                        if let Some(prev) = self.pin.filter(|_| compare) {
                            let before = s.line_text(prev);
                            if *current != *before {
                                ui.weak("基准原文");
                                ui.monospace(&*before);
                            }
                        }
                        ui.weak("原文");
                        ui.monospace(&*current);
                    });
                action
            })
            .inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn session() -> Session {
        Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ))
    }
    #[test]
    fn exact_fields_and_find_preserve_reserved_characters() {
        let mut s = session();
        let d = s.open_text(
            "fields.log",
            "thread=one value=\"x y%=)\" 看见AbC\nthread=two value=abc 看见abc\n",
        );
        let v = s.create_doc_view(d).unwrap();
        let a = fields(&s, LineRef::new(d, 0), true);
        assert_eq!(a["value"], "x y%=)");
        for (q, want) in [
            (query("value", &a["value"]), 0),
            (format!("!({})", query("thread", "one")), 1),
        ] {
            let child = s.fork_view(v, &q).unwrap();
            assert_eq!(s.visible_len(child), 1);
            assert_eq!(s.line_ref(child, 0), Some(LineRef::new(d, want)));
        }
        for (pattern, regex) in [
            (r#""x y%=)" "#, false),
            (r#"value="(x y%=\))"\s看见AbC"#, true),
        ] {
            let opts = neolog_core::matcher::SearchOptions {
                case_sensitive: true,
                whole_word: false,
                regex,
            };
            let q = neolog_core::filter::search_term(pattern, opts);
            let child = s.fork_view(v, &q).unwrap();
            assert_eq!(s.visible_len(child), 1, "{q}");
        }
    }
    #[test]
    fn facets_history_inspector_and_plot_render_in_small_workspace() {
        let mut s = session();
        let d=s.open_text("service.jsonl","{\"level\":\"INFO\",\"ctx\":{\"ms\":42},\"thread\":\"main\"}\n{\"level\":\"WARN\",\"ctx\":{\"ms\":21},\"thread\":\"main\"}\n");
        let v = s.create_doc_view(d).unwrap();
        let mut b = Browser::default();
        while !b.scan(&s, v) {}
        assert_eq!(b.counts["ctx.ms"], 2);
        assert_eq!(b.common[&("thread".into(), "main".into())], 2);
        b.choose("ctx.ms");
        while !b.scan(&s, v) {}
        assert_eq!(b.values["42"], 1);
        let child = s.fork_view(v, &query("ctx.ms", "42")).unwrap();
        assert_eq!(s.visible_len(child), 1);
        let ctx = egui::Context::default();
        let mut inspector = Inspector {
            pin: s.line_ref(v, 0),
            ..Default::default()
        };
        let mut work = crate::text_workbench::Workbench::default();
        for page in [Page::Fields, Page::Raw, Page::Compare] {
            inspector.page = page;
            if page == Page::Fields {
                work.results();
            } else {
                work.history("ctx.ms".into(), page == Page::Compare);
            }
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800., 480.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    let mut open = true;
                    inspector.show(ctx, &s, s.line_ref(v, 1), &mut open);
                    work.show(
                        ctx,
                        &s,
                        v,
                        s.line_ref(v, 1),
                        &[0].into_iter().collect(),
                        "42",
                    );
                    egui::CentralPanel::default().show(ctx, |ui| {
                        b.show(ui, &s, v);
                    });
                },
            );
        }
        assert_eq!(inspector.cache.unwrap().2["ctx.ms"], "21");
        assert_eq!(inspector.base.unwrap().2["ctx.ms"], "42");
    }
}
