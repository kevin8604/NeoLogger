use crate::theme;
use eframe::egui::{self, RichText, Ui};
use neolog_core::{
    format_ts,
    persist::{BookmarkNote, RuleSnapshot},
    HighlightRule, LineRef, Rgb, RuleScope, Session, ViewId,
};
use std::{
    collections::{BTreeSet, HashSet},
    io::Write,
    path::PathBuf,
};

pub const PALETTE: [Rgb; 8] = [
    Rgb(255, 119, 109),
    Rgb(249, 184, 66),
    Rgb(64, 194, 137),
    Rgb(78, 166, 255),
    Rgb(188, 140, 255),
    Rgb(51, 200, 206),
    Rgb(238, 131, 183),
    Rgb(189, 196, 93),
];

pub fn delta(a: i64, b: i64) -> String {
    let d = b as i128 - a as i128;
    let sign = if d < 0 { "−" } else { "" };
    let x = d.abs();
    match x {
        0..=999 => format!("{sign}{x} ns"),
        1000..=999_999 => format!("{sign}{:.3} µs", x as f64 / 1000.),
        1_000_000..=999_999_999 => format!("{sign}{:.3} ms", x as f64 / 1e6),
        _ => format!("{sign}{:.6} s", x as f64 / 1e9),
    }
}
#[derive(Default)]
pub struct Anchors {
    pub lines: [Option<LineRef>; 2],
}
impl Anchors {
    pub fn invalidate(&mut self, doc: u32) {
        for line in &mut self.lines {
            if line.is_some_and(|l| l.doc == doc) {
                *line = None;
            }
        }
    }
    pub fn times(&self, s: &Session) -> Option<(i64, i64)> {
        Some((s.line_time(self.lines[0]?)?, s.line_time(self.lines[1]?)?))
    }
    pub fn derive(&self, s: &mut Session, v: ViewId) -> Result<ViewId, String> {
        let (a, b) = self.times(s).ok_or("请先选择有时间戳的 A 和 B")?;
        let ids = s.view_docs(v);
        let root = if self.lines.iter().flatten().all(|l| ids.contains(&l.doc)) {
            *s.view_path(v).first().ok_or("缺少来源视图")?
        } else {
            s.all_files_root()?
        };
        s.derive_range(
            root,
            a.min(b),
            a.max(b).saturating_add(1),
            &[],
            neolog_core::McapClock::LogTime,
            None,
        )
    }
}

#[derive(Default)]
pub struct Notes {
    pub edit: Option<(LineRef, BookmarkNote)>,
    cached: Option<(ViewId, u64, u64)>,
    rows: std::sync::Arc<Vec<usize>>,
    filtered: Option<(String, std::sync::Arc<Vec<usize>>)>,
    group: Option<String>,
    context: usize,
}
pub enum NoteAction {
    Jump(usize),
    Export,
    Delete(LineRef),
}
impl Notes {
    pub fn new() -> Self {
        Self {
            context: 3,
            ..Default::default()
        }
    }
    fn ensure(&mut self, s: &Session, v: ViewId) {
        let key = Some((v, s.rows_rev(v), s.bookmark_rev()));
        if self.cached == key {
            return;
        }
        if self.cached.is_none_or(|(id, _, _)| id != v) {
            self.group = None;
        }
        self.cached = key;
        self.filtered = None;
        let rows = std::sync::Arc::make_mut(&mut self.rows);
        rows.clear();
        let mut seen = HashSet::new();
        for i in s.bookmarked_rows(v) {
            if let Some(lr) = s.line_ref(v, i) {
                if seen.insert(s.event_head(lr)) {
                    rows.push(i);
                }
            }
        }
    }
    pub fn step(
        &mut self,
        s: &Session,
        v: ViewId,
        selected: Option<LineRef>,
        top: usize,
        forward: bool,
    ) -> Option<usize> {
        self.ensure(s, v);
        let n = self.rows.len();
        if n == 0 {
            return None;
        }
        if let Some(lr) = selected.filter(|&l| s.is_bookmarked(l)) {
            let key = s.event_head(lr);
            if let Some(cur) = self
                .rows
                .iter()
                .position(|&i| s.line_ref(v, i).is_some_and(|l| s.event_head(l) == key))
            {
                return Some(
                    self.rows[if forward {
                        (cur + 1) % n
                    } else {
                        (cur + n - 1) % n
                    }],
                );
            }
        }
        let row = selected.and_then(|lr| s.row_index_of(v, lr)).unwrap_or(top);
        let pos = self.rows.partition_point(|&i| i < row);
        Some(self.rows[if forward { pos % n } else { (pos + n - 1) % n }])
    }
    pub fn start(&mut self, s: &Session, l: LineRef) {
        let lr = s.event_head(l);
        self.edit = Some((lr, s.note(lr).cloned().unwrap_or_default()));
    }
    pub fn dialog(&mut self, ctx: &egui::Context, s: &mut Session) {
        let Some((lr, note)) = &mut self.edit else {
            return;
        };
        let mut open = true;
        let mut save = false;
        egui::Window::new("书签笔记")
            .open(&mut open)
            .collapsible(false)
            .default_width(340.)
            .show(ctx, |ui| {
                if let Some(d) = s.doc(lr.doc) {
                    ui.label(format!("{}  #{}", d.short_name(), lr.line as usize + 1));
                }
                ui.horizontal(|ui| {
                    for color in PALETTE {
                        if ui
                            .selectable_label(
                                note.color == Some(color),
                                RichText::new("●").color(theme::color(color)),
                            )
                            .clicked()
                        {
                            note.color = Some(color);
                        }
                    }
                    if ui.small_button("默认").clicked() {
                        note.color = None;
                    }
                });
                ui.add(
                    egui::TextEdit::singleline(&mut note.group).hint_text("分组，例如 首次故障"),
                );
                ui.add(
                    egui::TextEdit::multiline(&mut note.label)
                        .desired_rows(3)
                        .hint_text("记录现象、结论或待验证项"),
                );
                save = ui.button("保存书签").clicked();
            });
        if save {
            s.set_note(*lr, note.clone());
        }
        if save || !open {
            self.edit = None;
        }
    }
    fn visible(&mut self, s: &Session, v: ViewId) -> std::sync::Arc<Vec<usize>> {
        let Some(group) = &self.group else {
            return self.rows.clone();
        };
        if let Some((key, rows)) = &self.filtered {
            if key == group {
                return rows.clone();
            }
        }
        let rows = std::sync::Arc::new(
            self.rows
                .iter()
                .copied()
                .filter(|&i| {
                    s.line_ref(v, i)
                        .and_then(|lr| s.note(lr))
                        .map_or("", |n| n.group.as_str())
                        == group
                })
                .collect::<Vec<_>>(),
        );
        self.filtered = Some((group.clone(), rows.clone()));
        rows
    }
    pub fn panel(
        &mut self,
        ui: &mut Ui,
        s: &Session,
        v: ViewId,
        selected: Option<LineRef>,
    ) -> Option<NoteAction> {
        self.ensure(s, v);
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("mark-groups")
                .selected_text(
                    self.group
                        .as_deref()
                        .map(|g| if g.is_empty() { "未分组" } else { g })
                        .unwrap_or("全部分组"),
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.group, None, "全部分组");
                    let groups: BTreeSet<_> = self
                        .rows
                        .iter()
                        .filter_map(|&i| s.line_ref(v, i))
                        .map(|lr| s.note(lr).map_or("", |n| n.group.as_str()))
                        .collect();
                    for g in groups {
                        ui.selectable_value(
                            &mut self.group,
                            Some(g.into()),
                            if g.is_empty() { "未分组" } else { g },
                        );
                    }
                });
            if let Some(l) = selected {
                if ui.small_button("记笔记").clicked() {
                    self.start(s, l);
                }
            }
            ui.menu_button("导出…", |ui| {
                ui.horizontal(|ui| {
                    ui.label("前后各");
                    ui.add(egui::DragValue::new(&mut self.context).range(0..=100));
                    ui.label("行");
                });
                if ui.button("导出本组书签与上下文").clicked() {
                    action = Some(NoteAction::Export);
                    ui.close_menu();
                }
            });
        });
        let rows = self.visible(s, v);
        ui.weak(format!(
            "{} 条 · Ctrl+F2 下一条 · 加 Shift 上一条",
            rows.len()
        ));
        if rows.is_empty() {
            ui.weak("按 Ctrl+B 或点行号旁的圆点添加书签");
        }
        egui::ScrollArea::vertical().id_salt("bookmarks").show_rows(
            ui,
            42.,
            rows.len(),
            |ui, range| {
                for i in range {
                    let row = rows[i];
                    let lr = s.line_ref(v, row).unwrap();
                    let note = s.note(lr);
                    let label = note.map(|n| n.label.as_str()).filter(|t| !t.is_empty());
                    let color = note
                        .and_then(|n| n.color)
                        .map(theme::color)
                        .unwrap_or(theme::p().bookmark);
                    let time = s.line_time(lr);
                    let diff = i
                        .checked_sub(1)
                        .and_then(|p| s.line_ref(v, rows[p]))
                        .and_then(|l| s.line_time(l))
                        .zip(time)
                        .map(|(a, b)| delta(a, b))
                        .unwrap_or_default();
                    let doc = s.doc(lr.doc).unwrap().short_name();
                    let text = s.line_text(lr);
                    let short: String = label.unwrap_or(&text).chars().take(100).collect();
                    ui.push_id(("mark", row), |ui| {
                        ui.horizontal(|ui| {
                            ui.colored_label(color, "●");
                            if ui.small_button("编辑").clicked() {
                                self.start(s, lr);
                            }
                            if ui.small_button("×").clicked() {
                                action = Some(NoteAction::Delete(lr));
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "{}  #{}   {diff}",
                                        doc,
                                        lr.line as usize + 1
                                    ))
                                    .small(),
                                )
                                .truncate(),
                            )
                            .on_hover_text(time.map(format_ts).unwrap_or_default());
                        });
                        if ui
                            .add(
                                egui::Button::new(short)
                                    .selected(selected == Some(lr))
                                    .frame(false)
                                    .truncate(),
                            )
                            .on_hover_text(label.unwrap_or(&text))
                            .clicked()
                        {
                            action = Some(NoteAction::Jump(row));
                        }
                    });
                }
            },
        );
        action
    }
    pub fn write(&mut self, s: &Session, v: ViewId, mut w: impl Write) -> std::io::Result<()> {
        self.ensure(s, v);
        let mut prev = None;
        for &row in self.visible(s, v).iter() {
            let lr = s.line_ref(v, row).unwrap();
            let doc = s.doc(lr.doc).unwrap();
            let note = s.note(lr).cloned().unwrap_or_default();
            let now = s.line_time(lr);
            let diff = prev.zip(now).map(|(a, b)| delta(a, b)).unwrap_or_default();
            prev = now;
            let color = note
                .color
                .map(|Rgb(r, g, b)| format!("#{r:02x}{g:02x}{b:02x}"))
                .unwrap_or_default();
            writeln!(
                w,
                "{}  #{}  {}  Δ {diff}\n[{}] {color} {}",
                doc.path.display(),
                lr.line as usize + 1,
                now.map(format_ts).unwrap_or_default(),
                note.group,
                note.label
            )?;
            let (a, b) = doc.event_bounds(lr.line as usize);
            for j in a.saturating_sub(self.context)..(b + self.context).min(doc.len()) {
                writeln!(
                    w,
                    "{} {:>7}  {}",
                    if (a..b).contains(&j) { ">" } else { " " },
                    j + 1,
                    &*doc.line_text(j)
                )?;
            }
            writeln!(w)?;
        }
        w.flush()
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Scheme {
    pub name: String,
    rules: Vec<(RuleSnapshot, Option<PathBuf>)>,
}
impl Scheme {
    pub fn capture(s: &Session, name: String) -> Self {
        let rules = s
            .rules()
            .iter()
            .map(|r| {
                let path = if let RuleScope::Doc(id) = r.scope {
                    s.doc(id).map(|d| d.path.clone())
                } else {
                    None
                };
                (RuleSnapshot::from(r), path)
            })
            .collect();
        Self { name, rules }
    }
    pub fn apply(&self, s: &mut Session, current: Option<u32>) -> Result<(), String> {
        let mut rules = Vec::new();
        for (saved, path) in &self.rules {
            let mut r = saved.to_rule()?;
            if matches!(r.scope, RuleScope::Doc(_)) {
                let doc = path
                    .as_ref()
                    .and_then(|p| s.docs().iter().find(|d| d.path == *p).map(|d| d.id))
                    .or(current)
                    .ok_or("请先选择方案对应的日志文件")?;
                r.scope = RuleScope::Doc(doc);
            }
            rules.push(r);
        }
        s.replace_rules(rules);
        Ok(())
    }
}
pub fn color_rule(word: &str, scope: RuleScope, index: usize) -> HighlightRule {
    let color = PALETTE[index % PALETTE.len()];
    HighlightRule::plain(
        word,
        scope,
        word,
        false,
        neolog_core::TextStyle {
            fg: Some(color),
            bold: true,
            ..Default::default()
        },
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Session, ViewId, u32) {
        let mut s = Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ));
        let d=s.open_text("a.log","2026-10-01 10:00:00 ERROR load\n  stack\n2026-10-01 10:00:02 INFO restart\n2026-10-01 10:00:03 WARN late\n");
        let v = s.create_doc_view(d).unwrap();
        (s, v, d)
    }
    #[test]
    fn cycle_events_batch_bookmark_and_export_context() {
        let (mut s, v, d) = fixture();
        let marks = s.fork_view(v, "bm:").unwrap();
        let frame = LineRef::new(d, 1);
        assert_eq!(s.mark_many(v, &[0, 1, 3, 3]), 2);
        assert_eq!(s.mark_many(v, &[1, 3]), 0);
        assert_eq!(s.visible_len(marks), 3);
        s.set_note(
            frame,
            BookmarkNote {
                label: "故障".into(),
                group: "首轮".into(),
                color: Some(PALETTE[0]),
            },
        );
        assert_eq!(s.note(frame), s.note(LineRef::new(d, 0)));
        let mut notes = Notes {
            context: 1,
            ..Default::default()
        };
        assert_eq!(notes.step(&s, v, Some(frame), 0, true), Some(3));
        assert_eq!(notes.step(&s, v, Some(frame), 0, false), Some(3));
        assert_eq!(
            notes.step(&s, v, Some(LineRef::new(d, 3)), 3, true),
            Some(0)
        );
        assert_eq!(notes.step(&s, marks, Some(frame), 0, true), Some(2));
        notes.group = Some("首轮".into());
        let mut out = Vec::new();
        notes.write(&s, marks, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("故障")
                && text.contains("首轮")
                && text.contains("restart")
                && !text.contains("late")
        );
        assert_eq!(text.matches("stack").count(), 1);
        s.toggle_bookmark(frame);
        assert_eq!(s.note(frame), None);
        assert_eq!(notes.step(&s, v, None, 0, true), Some(3));
    }
    #[test]
    fn reversed_cross_file_measure_includes_both_endpoints() {
        let (mut s, v, d) = fixture();
        let other = s.open_text(
            "b.log",
            "2026-10-01 10:00:01 INFO started\n2026-10-01 10:00:04 INFO exit\n",
        );
        s.create_doc_view(other).unwrap();
        let mut ab = Anchors {
            lines: [Some(LineRef::new(d, 3)), Some(LineRef::new(other, 0))],
        };
        let (a, b) = ab.times(&s).unwrap();
        assert_eq!(delta(a, b), "−2.000000 s");
        let result = ab.derive(&mut s, v).unwrap();
        assert_eq!(s.visible_len(result), 3);
        assert_eq!(s.line_ref(result, 0), ab.lines[1]);
        assert_eq!(s.line_ref(result, 2), ab.lines[0]);
        ab.invalidate(other);
        assert!(ab.derive(&mut s, v).is_err());
    }
    #[test]
    fn scheme_restores_scope_and_dynamic_highlight_children() {
        let (mut s, v, d) = fixture();
        let highlight = s.fork_view(v, "hl:").unwrap();
        let child = s.fork_view(highlight, "stack").unwrap();
        let id = s.add_rule(color_rule("load", RuleScope::Doc(d), 1));
        assert_eq!(s.visible_len(child), 2);
        let scheme = Scheme::capture(&s, "项目".into());
        s.set_rule_enabled(id, false);
        assert_eq!(s.visible_len(child), 0);
        assert!(s.rules_for(LineRef::new(d, 0)).next().is_none());
        let json = serde_json::to_string(&scheme).unwrap();
        serde_json::from_str::<Scheme>(&json)
            .unwrap()
            .apply(&mut s, None)
            .unwrap();
        assert_eq!(s.visible_len(child), 2);
        s.replace_rules(vec![]);
        assert_eq!(s.visible_len(highlight), 0);
    }
}
