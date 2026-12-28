use crate::theme;
use eframe::egui::{self, text::LayoutJob, FontId, TextEdit, TextFormat, Ui};
use neolog_core::{parse_query, MatchCtx, Session, ViewId};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    And,
    Or,
    Not,
}
pub fn append(q: &str, term: &str, op: Join) -> String {
    let q = q.trim();
    if q.is_empty() {
        return if op == Join::Not {
            format!("!({term})")
        } else {
            term.into()
        };
    }
    match op {
        Join::And => format!("({q}) ({term})"),
        Join::Or => format!("({q}) OR ({term})"),
        Join::Not => format!("({q}) !({term})"),
    }
}

fn collect_json(
    value: &serde_json::Value,
    prefix: &str,
    fields: &mut BTreeSet<String>,
    depth: usize,
) {
    if depth >= 8 {
        return;
    }
    if let Some(map) = value.as_object() {
        for (k, v) in map {
            if fields.len() >= 256 {
                break;
            }
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if v.is_object() {
                collect_json(v, &path, fields, depth + 1);
            } else {
                fields.insert(path);
            }
        }
    }
}
pub fn sample_fields(s: &Session, v: ViewId) -> Vec<String> {
    let mut fields = BTreeSet::new();
    let len = s.visible_len(v);
    for i in (0..len).step_by(len.div_ceil(256).max(1)) {
        let Some(lr) = s.line_ref(v, i) else { continue };
        if let Some(bag) = s.doc(lr.doc).and_then(|d| d.bag()) {
            fields.extend(
                bag.catalog()
                    .topics
                    .iter()
                    .flat_map(|t| &t.props)
                    .take(256)
                    .map(|p| p.path.clone()),
            );
            break;
        }
        let text = s.line_text(lr);
        if text.len() > 65536 {
            continue;
        }
        if text.trim_start().starts_with('{') {
            if let Ok(value) = serde_json::from_str(&text) {
                collect_json(&value, "", &mut fields, 0);
            }
        } else {
            for token in text.split_whitespace() {
                if let Some((key, _)) = token.split_once('=') {
                    if !key.is_empty()
                        && key
                            .chars()
                            .all(|c| c.is_alphanumeric() || "_.-".contains(c))
                    {
                        fields.insert(key.to_owned());
                    }
                }
                if fields.len() >= 256 {
                    break;
                }
            }
        }
        if fields.len() >= 256 {
            break;
        }
    }
    fields.into_iter().collect()
}

fn simple(query: &str) -> Option<Vec<(bool, String)>> {
    if query.contains(['(', ')', '"', '|']) {
        return None;
    }
    let mut terms = vec![];
    for t in query.split_whitespace() {
        if ["AND", "OR", "NOT", "!"]
            .iter()
            .any(|op| t.eq_ignore_ascii_case(op))
        {
            return None;
        }
        if parse_query(t).is_err() {
            return None;
        }
        terms.push((true, t.to_owned()));
    }
    Some(terms)
}
#[derive(Default)]
pub struct Bar {
    pub history: Vec<String>,
    previous: String,
    choice: usize,
    owner: Option<ViewId>,
    parts: Option<Vec<(bool, String)>>,
    fields: Vec<String>,
    sampled: Option<(ViewId, u64)>,
    parsed: Option<(String, Result<neolog_core::Query, String>)>,
    preview: Option<(ViewId, u64, String)>,
}
impl Bar {
    pub fn new(history: Vec<String>) -> Self {
        Self {
            history,
            ..Default::default()
        }
    }
    pub fn remember(&mut self, q: &str) {
        let q = q.trim();
        if q.is_empty() {
            return;
        }
        self.history.retain(|s| s != q);
        self.history.insert(0, q.to_string());
        self.history.truncate(24);
    }
    fn parse(&mut self, q: &str) {
        if self.parsed.as_ref().is_none_or(|(last, _)| last != q) {
            self.parsed = Some((q.to_string(), parse_query(q)));
            self.preview = None;
        }
    }
    fn estimate(&mut self, s: &Session, v: ViewId) -> String {
        if let Some((id, rev, label)) = &self.preview {
            if *id == v && *rev == s.rows_rev(v).max(s.highlight_rev()).max(s.bookmark_rev()) {
                return label.clone();
            }
        }
        let Some((_, Ok(q))) = &self.parsed else {
            return String::new();
        };
        let n = s.visible_len(v);
        let mut total = 0;
        let mut hits = 0;
        for i in (0..n).step_by(n.div_ceil(512).max(1)) {
            let Some(lr) = s.line_ref(v, i) else { continue };
            if s.doc(lr.doc).is_some_and(|d| d.bag().is_some()) {
                return "录包请派生后查看实际命中数".into();
            }
            let text = s.line_text(lr);
            total += 1;
            hits += usize::from(q.matches(&MatchCtx {
                event_head: None,
                text: &text,
                plugin: s.plugin_for(lr.doc),
                time: s.line_time(lr).unwrap_or(0),
                highlighted: q.uses_highlights() && s.rules_for(lr).any(|r| r.is_match(&text)),
                bookmarked: s.is_bookmarked(lr),
            }));
        }
        let label = format!(
            "采样 {total} 行，预计直接命中约 {} 行（不计上下文与堆栈扩展）",
            hits * n / total.max(1)
        );
        self.preview = Some((
            v,
            s.rows_rev(v).max(s.highlight_rev()).max(s.bookmark_rev()),
            label.clone(),
        ));
        label
    }
    #[allow(clippy::too_many_arguments)]
    pub fn editor(
        &mut self,
        ui: &mut Ui,
        q: &mut String,
        s: &Session,
        view: Option<ViewId>,
        width: f32,
        levels: [usize; 6],
        focus: bool,
    ) -> egui::Response {
        if self.previous != *q || view != self.owner {
            self.owner = view;
            self.parts = simple(q);
            self.previous = q.clone();
        }
        self.parse(q);
        let invalid = matches!(self.parsed, Some((_, Err(_))));
        let mut layout = |ui: &Ui, text: &str, _: f32| {
            let mut job = LayoutJob::default();
            for word in text.split_inclusive(char::is_whitespace) {
                let pal = theme::p();
                let color = if invalid {
                    ui.visuals().error_fg_color
                } else if matches!(word.trim(), "AND" | "OR" | "NOT")
                    || word.starts_with(['!', '-'])
                {
                    pal.accent_strong
                } else if word.contains([':', '=', '>', '<']) {
                    pal.accent
                } else {
                    pal.text
                };
                job.append(
                    word,
                    0.,
                    TextFormat {
                        font_id: FontId::monospace(13.),
                        color,
                        background: if invalid
                            || !matches!(word.trim(), "AND" | "OR" | "NOT")
                                && !word.contains([':', '=', '>', '<'])
                        {
                            egui::Color32::TRANSPARENT
                        } else {
                            pal.accent_soft
                        },
                        ..Default::default()
                    },
                );
            }
            ui.fonts(|f| f.layout_job(job))
        };
        let mut edit = TextEdit::singleline(q)
            .id_salt("query-input")
            .desired_width(width)
            .hint_text("error OR timeout · field: · level:")
            .layouter(&mut layout)
            .show(ui);
        let r = &edit.response;
        if focus {
            r.request_focus();
        }
        let mut replace = None;
        if r.changed() {
            self.parse(q);
        }
        if let Some(v) = view {
            if r.hovered() && !q.trim().is_empty() {
                let label = if let Some((_, Err(e))) = &self.parsed {
                    e.clone()
                } else {
                    self.estimate(s, v)
                };
                r.clone().on_hover_text(label);
            }
            let id = r.id.with("completion");
            let active = ui.memory(|m| m.is_popup_open(id));
            let prefix = q
                .rsplit(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or_default();
            let mut choices = Vec::new();
            if !q.ends_with(char::is_whitespace)
                && (active
                    || (r.has_focus()
                        && edit
                            .cursor_range
                            .is_some_and(|range| range.primary.ccursor.index == q.chars().count())))
            {
                if let Some(suffix) = prefix
                    .strip_prefix("field:")
                    .filter(|t| !t.contains(['=', '>', '<']))
                {
                    if self.sampled != Some((v, s.rows_rev(v))) {
                        self.fields = sample_fields(s, v);
                        self.sampled = Some((v, s.rows_rev(v)));
                    }
                    for k in self
                        .fields
                        .iter()
                        .filter(|k| k.to_lowercase().contains(&suffix.to_lowercase()))
                    {
                        choices.push((k.clone(), format!("field:{k}=")));
                    }
                } else if let Some(suffix) = prefix
                    .strip_prefix("level:")
                    .or_else(|| prefix.strip_prefix("level="))
                {
                    for (i, k) in ["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"]
                        .into_iter()
                        .enumerate()
                        .rev()
                    {
                        if k.starts_with(&suffix.to_ascii_uppercase())
                            && k != suffix.to_ascii_uppercase()
                        {
                            choices.push((format!("{k}    {}", levels[i]), format!("level={k}")));
                        }
                    }
                }
            }
            if !choices.is_empty() {
                if r.changed() || r.clicked() {
                    self.choice = 0;
                    ui.memory_mut(|m| m.open_popup(id));
                }
                self.choice = self.choice.min(choices.len() - 1);
                let mut scroll = false;
                if active {
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                    {
                        self.choice = (self.choice + 1) % choices.len();
                        scroll = true;
                    }
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                        self.choice = (self.choice + choices.len() - 1) % choices.len();
                        scroll = true;
                    }
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)) {
                        replace = Some(format!(
                            "{}{}",
                            &q[..q.len() - prefix.len()],
                            choices[self.choice].1
                        ));
                        ui.memory_mut(|m| m.close_popup());
                    }
                }
                egui::popup_below_widget(
                    ui,
                    id,
                    r,
                    egui::PopupCloseBehavior::CloseOnClickOutside,
                    |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(170.)
                            .show(ui, |ui| {
                                for (i, (label, value)) in choices.into_iter().enumerate() {
                                    let item = ui.selectable_label(i == self.choice, label);
                                    if scroll && i == self.choice {
                                        item.scroll_to_me(None);
                                    }
                                    if item.clicked() {
                                        ui.memory_mut(|m| m.close_popup());
                                        replace = Some(format!(
                                            "{}{value}",
                                            &q[..q.len() - prefix.len()]
                                        ));
                                    }
                                }
                            });
                    },
                );
            } else if ui.memory(|m| m.is_popup_open(id)) {
                ui.memory_mut(|m| m.close_popup());
            }
        }
        let label = self
            .parts
            .as_ref()
            .filter(|p| !p.is_empty())
            .map(|p| format!("条件 {}/{} ▾", p.iter().filter(|p| p.0).count(), p.len()))
            .unwrap_or_else(|| "条件 ▾".into());
        ui.menu_button(label, |ui| {
            if let Some(parts) = &mut self.parts {
                let mut remove = None;
                let mut changed = false;
                for (i, (on, label)) in parts.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(on, label.as_str()).changed();
                        if ui.small_button("×").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    parts.remove(i);
                    changed = true;
                }
                if changed {
                    *q = parts
                        .iter()
                        .filter(|t| t.0)
                        .map(|t| t.1.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    self.previous = q.clone();
                }
            } else {
                ui.weak("复杂表达式请在输入框中编辑");
            }
            ui.separator();
            ui.menu_button("查询历史", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(280.)
                    .show(ui, |ui| {
                        for item in &self.history {
                            if ui.button(item).clicked() {
                                replace = Some(item.clone());
                                ui.close_menu();
                            }
                        }
                    });
            });
        });
        if let Some(value) = replace {
            *q = value;
            edit.state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(
                    egui::text::CCursor::new(q.chars().count()),
                )));
            edit.state.store(ui.ctx(), r.id);
            r.request_focus();
        }
        edit.response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_completion_inserts_a_nested_field() {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let d = s.open_text("demo.jsonl", "{\"req\":{\"amount\":5}}\n");
        let v = s.create_doc_view(d).unwrap();
        let ctx = egui::Context::default();
        let mut query = String::new();
        let mut bar = Bar::default();
        for (n, events) in [
            vec![],
            vec![egui::Event::Text("field:".to_string())],
            vec![],
            vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ]
        .into_iter()
        .enumerate()
        {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            bar.editor(ui, &mut query, &s, Some(v), 420., [0; 6], n == 0);
                        });
                    });
                },
            );
        }
        assert_eq!(query, "field:req.amount=");
    }

    #[test]
    fn fields_and_logic_keep_complex_queries_intact() {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let doc = s.open_text("data.log", "id=abc x=5\n{\"request\":{\"cost\":25}}\n");
        let v = s.create_doc_view(doc).unwrap();
        assert_eq!(sample_fields(&s, v), ["id", "request.cost", "x"]);
        assert!(simple("error OR timeout").is_none());
        assert!(simple("error !debug").is_some());
        assert_eq!(append("a OR b", "c", Join::Not), "(a OR b) !(c)");
        assert!(parse_query("level:error").is_ok());
        assert!(parse_query("level:broken").is_err());
        let mut bar = Bar::default();
        for i in 0..40 {
            bar.remember(&i.to_string());
        }
        bar.remember("30");
        assert_eq!(bar.history.len(), 24);
        assert_eq!(bar.history[0], "30");
    }
}
