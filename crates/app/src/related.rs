use eframe::egui;
use neolog_core::{format_ts, LineRef, McapClock, Session, ViewId};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Topic,
    Node,
    File,
    All,
    Topics,
}

pub struct Related {
    pub line: LineRef,
    topic: String,
    node: String,
    scope: Scope,
    clock: McapClock,
    radius: String,
    selected: HashSet<String>,
    search: String,
    error: String,
}

impl Related {
    pub fn new(session: &Session, line: LineRef, checked: Option<&HashSet<String>>) -> Self {
        let (topic, node) = if let Some(bag) = session.doc(line.doc).and_then(|d| d.bag()) {
            (
                bag.topic(line.line as usize).to_owned(),
                bag.node(line.line as usize).to_owned(),
            )
        } else {
            let text = session.line_text(line);
            let plugin = session.plugin_for(line.doc);
            (
                plugin.field(&text, "topic").unwrap_or_default(),
                plugin.field(&text, "node").unwrap_or_default(),
            )
        };
        let node = if node == "-" { String::new() } else { node };
        let mut selected = checked.cloned().unwrap_or_default();
        if selected.is_empty() && !topic.is_empty() {
            selected.insert(topic.clone());
        }
        Self {
            scope: if node.is_empty() {
                Scope::File
            } else {
                Scope::Node
            },
            topic,
            node,
            line,
            clock: McapClock::LogTime,
            radius: "50".into(),
            selected,
            search: String::new(),
            error: String::new(),
        }
    }

    fn apply(&self, session: &mut Session, center: i64) -> Result<ViewId, String> {
        let ms = self
            .radius
            .trim()
            .parse::<f64>()
            .map_err(|_| "请输入毫秒数")?;
        let ns = (ms * 1e6).round();
        if !ns.is_finite() || ns < 1. || ns >= i64::MAX as f64 {
            return Err("半径必须为正数，最小 1 ns".into());
        }
        let start = center.saturating_sub(ns as i64);
        // Query ranges are half-open. Include a sample exactly at +radius.
        let end = center.saturating_add(ns as i64).saturating_add(1);
        let doc = self.line.doc;
        let mut topics = match self.scope {
            Scope::Topic => vec![self.topic.clone()],
            Scope::Topics if self.selected.is_empty() => return Err("请至少选择一个 Topic".into()),
            Scope::Topics => self.selected.iter().cloned().collect(),
            _ => Vec::new(),
        };
        topics.sort();
        let root = if self.scope == Scope::All {
            session.all_files_root()?
        } else {
            let existing=session.roots().iter().copied().find(|&r|matches!(session.view(r).map(|v|&v.base),Some(neolog_core::Base::Doc(id)) if *id==doc));
            existing
                .or_else(|| session.create_doc_view(doc))
                .ok_or("文件不可用")?
        };
        session.derive_range(
            root,
            start,
            end,
            &topics,
            self.clock,
            (self.scope == Scope::Node).then_some(self.node.as_str()),
        )
    }

    pub fn show(&mut self, ctx: &egui::Context, session: &mut Session) -> (bool, Option<ViewId>) {
        let Some(doc) = session
            .doc(self.line.doc)
            .filter(|d| !d.missing && (self.line.line as usize) < d.len())
        else {
            return (false, None);
        };
        let bag = doc.bag();
        let mut open = true;
        let mut apply = false;
        let mut center = 0;
        egui::Window::new("时间关联")
            .open(&mut open)
            .default_width(420.)
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for ms in [10, 50, 100, 500, 1000, 5000] {
                        let label = if ms < 1000 {
                            format!("±{ms}ms")
                        } else {
                            format!("±{}s", ms / 1000)
                        };
                        ui.selectable_value(&mut self.radius, ms.to_string(), label);
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("自定义 ±");
                    ui.add(egui::TextEdit::singleline(&mut self.radius).desired_width(100.));
                    ui.label("ms");
                });
                if bag.is_some() {
                    ui.horizontal_wrapped(|ui| {
                        for (clock, label) in [
                            (McapClock::LogTime, "录制"),
                            (McapClock::PublishTime, "发布"),
                            (McapClock::HeaderStamp, "header.stamp"),
                        ] {
                            ui.selectable_value(&mut self.clock, clock, label);
                        }
                    });
                }
                center = bag
                    .map(|b| b.clock_time(self.line.line as usize, self.clock))
                    .or_else(|| session.line_time(self.line))
                    .unwrap_or(0);
                ui.weak(format!("中心时间  {}", format_ts(center)));
                ui.horizontal_wrapped(|ui| {
                    if !self.topic.is_empty() {
                        ui.selectable_value(&mut self.scope, Scope::Topic, "当前 Topic")
                            .on_hover_text(&self.topic);
                    }
                    if !self.node.is_empty() {
                        ui.selectable_value(&mut self.scope, Scope::Node, "同节点")
                            .on_hover_text(&self.node);
                    }
                    ui.selectable_value(&mut self.scope, Scope::File, "当前文件");
                    ui.selectable_value(&mut self.scope, Scope::All, "全部打开的文件");
                    if bag.is_some() {
                        ui.selectable_value(&mut self.scope, Scope::Topics, "指定 Topic");
                    }
                });
                if self.clock != McapClock::LogTime {
                    ui.weak("仅匹配 MCAP，缺少该时钟时使用录制时间");
                }
                if let Some(bag) = bag.filter(|_| self.scope == Scope::Topics) {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search).hint_text("搜索 Topic"),
                        );
                        if ui
                            .small_button(format!("清空 ({})", self.selected.len()))
                            .clicked()
                        {
                            self.selected.clear();
                        }
                    });
                    let search = self.search.to_lowercase();
                    egui::ScrollArea::vertical()
                        .max_height(200.)
                        .show(ui, |ui| {
                            for t in &bag.catalog().topics {
                                if !search.is_empty() && !t.name.to_lowercase().contains(&search) {
                                    continue;
                                }
                                let mut checked = self.selected.contains(&t.name);
                                if ui.checkbox(&mut checked, &t.name).changed() {
                                    if checked {
                                        self.selected.insert(t.name.clone());
                                    } else {
                                        self.selected.remove(&t.name);
                                    }
                                }
                            }
                        });
                }
                if !self.error.is_empty() {
                    ui.colored_label(ui.visuals().error_fg_color, &self.error);
                }
                apply = ui
                    .add_enabled(center > 0, egui::Button::new("打开关联子视图"))
                    .clicked();
            });
        if apply {
            match self.apply(session, center) {
                Ok(view) => return (false, Some(view)),
                Err(e) => self.error = e,
            }
        }
        (open, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn related_includes_both_edges_and_respects_scope_and_clock() {
        let mut s = crate::test_bag::session("time");
        let mut dialog = Related::new(&s, LineRef::new(0, 1), None);
        for (scope, count) in [
            (Scope::File, 3),
            (Scope::Topic, 1),
            (Scope::Node, 3),
            (Scope::Topics, 1),
        ] {
            dialog.scope = scope;
            let v = dialog.apply(&mut s, 1_000_000_000).unwrap();
            assert_eq!(s.visible_len(v), count);
        }
        dialog.selected.clear();
        assert!(dialog.apply(&mut s, 1_000_000_000).is_err());
        dialog.scope = Scope::File;
        dialog.clock = McapClock::PublishTime;
        let v = dialog.apply(&mut s, 990_000_000).unwrap();
        assert_eq!(s.visible_len(v), 3);
        for radius in ["0", "-20", "NaN", "inf", ""] {
            dialog.radius = radius.into();
            assert!(dialog.apply(&mut s, 990_000_000).is_err());
        }
    }
}
