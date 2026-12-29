//! Only the displayed record and its comparison baseline are retained.
use crate::{payload, theme};
use eframe::egui::{self, RichText, Ui};
use neolog_core::{
    format_ts,
    mcap::{parse_line, McapBag},
    LineRef, Session,
};
use std::collections::{BTreeMap, BTreeSet};

const LIMIT: usize = 128 * 1024;
type Fields = BTreeMap<String, String>;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Page {
    #[default]
    Tree,
    Text,
    Hex,
    Diff,
}

pub enum Action {
    Query(String),
    Raw(LineRef),
    History(LineRef, String),
    Plot(LineRef, String),
    Related(LineRef),
}

struct Record {
    line: LineRef,
    generation: u64,
    schema_rev: u64,
    size: usize,
    fields: Fields,
    times: (i64, i64, i64),
    data: Vec<u8>,
    error: Option<String>,
    text: Option<String>,
    hex: Option<String>,
    limited: bool,
}

fn flatten(value: &serde_json::Value, path: &str, fields: &mut Fields, depth: usize) -> bool {
    use serde_json::Value;
    if depth > 12 || fields.len() >= 512 || path.len() > 1024 {
        return false;
    }
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                let name = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if !flatten(child, &name, fields, depth + 1) {
                    return false;
                }
            }
        }
        Value::Array(items) if !items.is_empty() => {
            fields.insert(format!("{path}.len"), items.len().to_string());
            for (i, child) in items.iter().enumerate() {
                if !flatten(child, &format!("{path}[{i}]"), fields, depth + 1) {
                    return false;
                }
            }
        }
        _ => {
            fields.insert(
                if path.is_empty() {
                    "$".into()
                } else {
                    path.to_owned()
                },
                value.to_string(),
            );
        }
    }
    true
}

impl Record {
    fn load(bag: &McapBag, line: LineRef) -> Self {
        let i = line.line as usize;
        let (data, size, mut error) = match bag.payload_prefix(i, LIMIT) {
            Ok((payload, size)) => (payload.data, size, None),
            Err(e) => (vec![], 0, Some(e)),
        };
        let mut fields = Fields::new();
        let mut limited = size > data.len();
        if bag.is_cdr(i) && error.is_none() {
            match bag.attributes(i) {
                Ok(values) => {
                    for (key, value) in values {
                        fields.insert(
                            key,
                            match value {
                                serde_json::Value::String(s) => s,
                                v => v.to_string(),
                            },
                        );
                    }
                }
                Err(e) => error = Some(e),
            }
        } else if let Some(value) = (!limited)
            .then(|| serde_json::from_slice(&data).ok())
            .flatten()
        {
            limited = !flatten(&value, "", &mut fields, 0);
        } else if let Some(parsed) = parse_line(&bag.line(i)) {
            for (key, value) in parsed.fields.split(';').filter_map(|s| s.split_once(':')) {
                if key != "series" {
                    fields.insert(key.to_owned(), value.to_owned());
                }
            }
            if fields.is_empty() {
                fields.insert("摘要".into(), parsed.body.into());
            }
        }
        Self {
            line,
            generation: bag.generation(),
            schema_rev: bag.definition_revision(),
            size,
            fields,
            times: bag.timestamps(i),
            data,
            error,
            text: None,
            hex: None,
            limited,
        }
    }
    fn ensure(cache: &mut Option<Self>, bag: &McapBag, line: LineRef) {
        if !cache.as_ref().is_some_and(|r| {
            r.line == line
                && r.generation == bag.generation()
                && r.schema_rev == bag.definition_revision()
        }) {
            *cache = Some(Self::load(bag, line));
        }
    }
}

#[derive(Default)]
pub struct Details {
    pub open: bool,
    pub side: bool,
    pub(crate) pinned: Option<LineRef>,
    page: Page,
    current: Option<Record>,
    previous: Option<Record>,
    only_changes: bool,
}

fn keys<'a>(fields: &'a Fields, old: Option<&'a Fields>, only_changes: bool) -> Vec<&'a str> {
    fields
        .keys()
        .chain(old.into_iter().flat_map(|f| f.keys()))
        .filter(|k| !only_changes || old.is_none_or(|o| o.get(*k) != fields.get(*k)))
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn stamp(ns: i64) -> String {
    if ns <= 0 {
        return "—".into();
    }
    format!("{}{:06}", format_ts(ns), ns % 1_000_000)
}

impl Details {
    pub fn invalidate(&mut self, doc: neolog_core::DocId) {
        if self.pinned.is_some_and(|lr| lr.doc == doc) {
            self.pinned = None;
        }
        self.current = None;
        self.previous = None;
    }
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        s: &Session,
        selection: Option<LineRef>,
    ) -> Option<Action> {
        if !self.open {
            return None;
        }
        crate::details::shell(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("消息详情");
                if self.pinned.is_some() {
                    if ui.small_button("取消固定").clicked() {
                        self.pinned = None;
                    }
                } else if let Some(lr) =
                    selection.filter(|lr| s.doc(lr.doc).is_some_and(|d| d.bag().is_some()))
                {
                    if ui
                        .small_button("固定当前")
                        .on_hover_text("固定详情；对比页将该消息作为基准")
                        .clicked()
                    {
                        self.pinned = Some(lr);
                    }
                }
                if ui.small_button("收起").on_hover_text("F8").clicked() {
                    self.open = false;
                }
            });
            ui.horizontal_wrapped(|ui| {
                for (page, label) in [
                    (Page::Tree, "结构"),
                    (Page::Text, "原文"),
                    (Page::Hex, "Hex"),
                    (Page::Diff, "对比"),
                ] {
                    ui.selectable_value(&mut self.page, page, label);
                }
            });
            let compare = self.page == Page::Diff;
            let target = if compare {
                selection
            } else {
                self.pinned.or(selection)
            };
            let Some((line, bag)) = target
                .and_then(|lr| Some((lr, s.doc(lr.doc)?.bag()?)))
                .filter(|(lr, b)| (lr.line as usize) < b.len())
            else {
                ui.weak("在日志区选择一条 MCAP 消息");
                return None;
            };
            Record::ensure(&mut self.current, bag, line);
            let record = self.current.as_mut()?;
            let i = line.line as usize;
            let topic = bag.topic(i);
            let mut action = None;
            egui::ScrollArea::vertical()
                .id_salt(("details", self.page as u8))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(topic);
                        ui.weak(format!("#{} · {} B", i + 1, record.size));
                    });
                    ui.label(format!(
                        "节点  {}   ·   Schema  {}",
                        bag.node(i),
                        bag.schema_name(i)
                    ));
                    for (name, t) in [
                        ("录制", record.times.0),
                        ("发布", record.times.1),
                        ("stamp", record.times.2),
                    ] {
                        ui.label(
                            RichText::new(format!("{name}  {}", stamp(t)))
                                .small()
                                .color(theme::p().dim),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.small_button("完整载荷…").clicked() {
                            action = Some(Action::Raw(line));
                        }
                        if ui.small_button("时间关联…").clicked() {
                            action = Some(Action::Related(line));
                        }
                    });
                    ui.separator();
                    if let Some(e) = &record.error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                        return;
                    }
                    if record.limited {
                        ui.weak("预览受限，结构与差异仅涵盖已解析字段");
                    }
                    if self.page == Page::Text || self.page == Page::Hex {
                        let text = if self.page == Page::Text {
                            record.text.get_or_insert_with(|| {
                                String::from_utf8_lossy(&record.data).into_owned()
                            })
                        } else {
                            record.hex.get_or_insert_with(|| {
                                payload::hex_preview(&record.data, 16 * 1024)
                            })
                        };
                        egui::ScrollArea::horizontal().show(ui, |ui| {
                            ui.monospace(text.as_str());
                        });
                        return;
                    }
                    let mut old = None;
                    if compare {
                        let baseline = self.pinned.or_else(|| {
                            bag.previous_message(i).map(|id| LineRef {
                                doc: line.doc,
                                line: id as u32,
                            })
                        });
                        let Some(base) = baseline else {
                            ui.weak("这是该 Topic 的第一条消息，可固定其他消息作为基准");
                            return;
                        };
                        let Some(prev_bag) = s
                            .doc(base.doc)
                            .and_then(|d| d.bag())
                            .filter(|b| (base.line as usize) < b.len())
                        else {
                            ui.weak("基准消息不可用");
                            return;
                        };
                        Record::ensure(&mut self.previous, prev_bag, base);
                        let prev = self.previous.as_ref().unwrap();
                        ui.label(format!(
                            "{} #{}  {}  →  当前",
                            if self.pinned.is_some() {
                                "固定"
                            } else {
                                "同 Topic 上一条"
                            },
                            base.line as usize + 1,
                            prev_bag.topic(base.line as usize)
                        ))
                        .on_hover_text(stamp(prev.times.0));
                        if let Some(e) = &prev.error {
                            ui.weak(e);
                            return;
                        }
                        if prev.limited {
                            ui.weak("基准消息仅比较已解析字段");
                        }
                        if base == line {
                            ui.weak("已固定基准，请选择另一条消息");
                        }
                        ui.checkbox(&mut self.only_changes, "只看变化");
                        old = Some(&prev.fields);
                    }
                    let names = keys(&record.fields, old, compare && self.only_changes);
                    if names.is_empty() {
                        ui.weak(if compare {
                            "没有字段变化"
                        } else {
                            "没有已解析字段"
                        });
                    }
                    let props = bag
                        .catalog()
                        .topics
                        .iter()
                        .find(|t| t.name == topic)
                        .map(|t| t.props.as_slice())
                        .unwrap_or_default();
                    let mut draw = |ui: &mut Ui, path: &str, name: &str| {
                        let value = record.fields.get(path);
                        let before = old.and_then(|o| o.get(path));
                        let changed = compare && before != value;
                        let color = if changed {
                            theme::p().accent_strong
                        } else {
                            theme::p().text
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(color, name).on_hover_text(path);
                            if let Some(prop) = props.iter().find(|p| p.path == path) {
                                if ui.small_button("历史").clicked() {
                                    action = Some(Action::History(line, path.to_owned()));
                                }
                                if prop.numeric && ui.small_button("曲线").clicked() {
                                    action = Some(Action::Plot(line, path.to_owned()));
                                }
                            }
                            if changed {
                                ui.colored_label(
                                    color,
                                    format!("{} →", before.map_or("新增", String::as_str)),
                                );
                            }
                            if let Some(value) = value {
                                if ui.small_button("复制").clicked() {
                                    ui.ctx().copy_text(value.clone());
                                }
                                if props.iter().any(|p| p.path == path)
                                    && value.parse::<f64>().is_ok_and(f64::is_finite)
                                {
                                    for (name, q) in [
                                        ("筛选", format!("field:{path}={value}")),
                                        ("排除", format!("!(field:{path}={value})")),
                                    ] {
                                        if ui.small_button(name).clicked() {
                                            action = Some(Action::Query(q));
                                        }
                                    }
                                }
                            }
                            ui.colored_label(color, value.map_or("已删除", String::as_str));
                        });
                    };
                    if compare {
                        for name in names {
                            draw(ui, name, name);
                        }
                    } else {
                        tree(ui, &names, "", &mut draw);
                    }
                });
            action
        })
    }
}

fn tree(ui: &mut Ui, paths: &[&str], prefix: &str, draw: &mut impl FnMut(&mut Ui, &str, &str)) {
    let mut rest = paths;
    while let Some(path) = rest.first() {
        let name = &path[prefix.len()..];
        if let Some((group, _)) = name
            .split_once('.')
            .filter(|_| prefix.matches('.').count() < 12)
        {
            let child = format!("{prefix}{group}.");
            let count = rest.iter().take_while(|p| p.starts_with(&child)).count();
            egui::CollapsingHeader::new(group)
                .id_salt(&child)
                .default_open(true)
                .show(ui, |ui| {
                    tree(ui, &rest[..count], &child, draw);
                });
            rest = &rest[count..];
        } else {
            draw(ui, path, name);
            rest = &rest[1..];
        }
    }
}

/// Both inspectors share docking and window geometry but keep their own data.
pub(crate) fn shell<T>(
    ctx: &egui::Context,
    body: impl FnOnce(&mut egui::Ui) -> Option<T>,
) -> Option<T> {
    let key = egui::Id::new("dock-details");
    let dock = ctx.data(|d| d.get_temp::<bool>(key)).unwrap_or(false);
    let size = ctx.available_rect().size();
    let width = (size.x * 0.44).max(1.);
    let panel = |ui: &mut egui::Ui| {
        if ui
            .small_button(if dock { "浮动" } else { "停靠右侧" })
            .clicked()
        {
            ui.data_mut(|d| d.insert_temp(key, !dock));
        }
        body(ui)
    };
    if dock {
        egui::SidePanel::right("event-dock")
            .resizable(true)
            .default_width(width.min(365.))
            .width_range(220f32.min(width)..=width)
            .show(ctx, panel)
            .inner
    } else {
        egui::Window::new("事件检查器")
            .default_pos(ctx.available_rect().right_top() - egui::vec2(width.min(395.), -5.))
            .default_size(egui::vec2(width.min(365.), (size.y * 0.7).min(570.)))
            .resizable(true)
            .collapsible(false)
            .show(ctx, panel)
            .and_then(|r| r.inner)
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_changes_retain_additions_removals_and_array_items() {
        let mut old = Fields::new();
        let mut new = Fields::new();
        flatten(
            &serde_json::json!({"a":{"xyz":[1,2]},"gone":"a"}),
            "",
            &mut old,
            0,
        );
        flatten(
            &serde_json::json!({"a":{"xyz":[1,3]},"new":true}),
            "",
            &mut new,
            0,
        );
        assert_eq!(keys(&new, Some(&old), true), ["a.xyz[1]", "gone", "new"]);
        assert_eq!(new["a.xyz.len"], "2");
        assert!(!flatten(&serde_json::json!(vec![1; 600]), "", &mut new, 0));
    }
    #[test]
    fn details_follow_and_pin_across_pages() {
        let s = crate::test_bag::session("details");
        let ctx = egui::Context::default();
        let mut d = Details {
            open: true,
            ..Default::default()
        };
        let a = LineRef::new(0, 0);
        let b = LineRef::new(0, 2);
        for page in [Page::Tree, Page::Text, Page::Hex, Page::Diff] {
            d.page = page;
            let _ = ctx.run(Default::default(), |ctx| {
                d.show(ctx, &s, Some(b));
            });
            assert_eq!(d.current.as_ref().unwrap().fields["pos.x"], "3");
        }
        assert_eq!(d.previous.as_ref().unwrap().line, a);
        d.pinned = Some(a);
        d.page = Page::Tree;
        let _ = ctx.run(Default::default(), |ctx| {
            d.show(ctx, &s, Some(b));
        });
        assert_eq!(d.current.as_ref().unwrap().line, a);
        d.invalidate(0);
        assert!(d.pinned.is_none());
    }
}
