use super::*;
use crate::{
    annotations::{self, NoteAction, Scheme},
    log_fields::Action,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogShortcut {
    ToggleBookmark,
    NextBookmark,
    PreviousBookmark,
    Rename,
    NextHighlight,
    PreviousHighlight,
}

pub(super) fn log_shortcut(ctx: &egui::Context) -> Option<LogShortcut> {
    use LogShortcut::*;
    ctx.input_mut(|input| {
        // consume_key accepts extra Shift/Alt. Match the event itself so the
        // former Ctrl+Shift+F2 shortcut cannot toggle a bookmark by accident.
        let (index, action) = input.events.iter().enumerate().find_map(|(index, event)| {
            let egui::Event::Key {
                key,
                modifiers,
                pressed: true,
                ..
            } = event
            else {
                return None;
            };
            let action = match key {
                Key::F2 if modifiers.matches_exact(Modifiers::CTRL) => ToggleBookmark,
                Key::F2 if modifiers.matches_exact(Modifiers::NONE) => NextBookmark,
                Key::F2 if modifiers.matches_exact(Modifiers::SHIFT) => PreviousBookmark,
                Key::F2 if modifiers.matches_exact(Modifiers::ALT) => Rename,
                Key::F3 if modifiers.matches_exact(Modifiers::CTRL) => NextHighlight,
                Key::F3 if modifiers.matches_exact(Modifiers::CTRL | Modifiers::SHIFT) => {
                    PreviousHighlight
                }
                _ => return None,
            };
            Some((index, action))
        })?;
        input.events.remove(index);
        Some(action)
    })
}

impl NeoLogApp {
    fn side_focused(&self) -> bool {
        self.details.side && self.side_view.is_some() && !self.focus_reading
    }
    pub(super) fn focused_line(&self) -> Option<LineRef> {
        if self.side_focused() {
            self.side_selected
        } else {
            self.selected
        }
    }
    fn jump_row(&mut self, v: ViewId, row: usize, side: bool) {
        let Some(line) = self.session.line_ref(v, row) else {
            return;
        };
        self.details.side = side;
        if side {
            self.side_scroll = Some(log_view::Scroll::Row(row));
            self.side_selected = Some(line);
            self.side_selection = None;
        } else {
            self.checkpoint();
            if self.follow {
                self.tail.paused = true;
            }
            self.selected = Some(line);
            self.selection = None;
            self.pending_scroll = Some(log_view::Scroll::Row(row));
        }
        self.status = format!("已定位到第 {} 行", line.line as usize + 1);
    }

    pub(super) fn step_event(&mut self, forward: bool) {
        let side = self.side_focused();
        let Some(v) = (if side {
            self.side_view
        } else {
            self.active.last().copied()
        }) else {
            return;
        };
        let top = if side { self.side_top } else { self.top_row };
        let current = self
            .focused_line()
            .and_then(|l| self.session.row_index_of(v, l));
        let row = current.map_or(top, |i| {
            if forward {
                i.saturating_add(1)
            } else {
                i.saturating_sub(1)
            }
        });
        if row >= self.session.visible_len(v) {
            return;
        }
        let end = if side {
            self.side_bottom
        } else {
            self.bottom_row
        };
        if row < top || row >= end {
            self.jump_row(v, row, side);
        } else if side {
            self.side_selected = self.session.line_ref(v, row);
            self.side_selection = None;
        } else {
            if self.follow {
                self.tail.paused = true;
            }
            self.selected = self.session.line_ref(v, row);
            self.selection = None;
        }
    }
    pub(super) fn step_mark(&mut self, marks: bool, forward: bool) {
        let side = self.side_focused();
        let Some(v) = (if side {
            self.side_view
        } else {
            self.active.last().copied()
        }) else {
            return;
        };
        let top = if side { self.side_top } else { self.top_row };
        let selected = self.focused_line();
        let row = if marks {
            self.notes.step(&self.session, v, selected, top, forward)
        } else {
            if self.session.rules().iter().all(|r| r.disabled) {
                self.status = "当前没有启用的高亮规则".into();
                return;
            }
            let n = self.session.visible_len(v);
            let start = selected
                .and_then(|l| self.session.row_index_of(v, l))
                .unwrap_or_else(|| {
                    if forward {
                        top.checked_sub(1).unwrap_or(n.saturating_sub(1))
                    } else {
                        top
                    }
                });
            (1..=n)
                .map(|d| {
                    if forward {
                        (start + d) % n
                    } else {
                        (start + n - d) % n
                    }
                })
                .find(|&i| {
                    self.session.line_ref(v, i).is_some_and(|l| {
                        let text = self.session.line_text(l);
                        self.session.rules_for(l).any(|r| r.is_match(&text))
                    })
                })
        };
        if let Some(row) = row {
            self.jump_row(v, row, side);
        } else {
            self.status = if marks {
                "当前视图没有书签"
            } else {
                "当前视图没有高亮命中"
            }
            .into();
        }
    }
    pub(super) fn auto_color(&mut self, word: &str, scope: RuleScope) {
        if word.trim().is_empty() {
            return;
        }
        self.session.add_rule(annotations::color_rule(
            word,
            scope,
            self.session.rules().len(),
        ));
        self.status = format!("已高亮 {}", truncate_chars(word, 42));
    }
    pub(super) fn highlight_selection(&mut self) {
        let (sel, v, fold) = if self.side_focused() {
            (self.side_selection, self.side_view, &self.side_fold)
        } else {
            (
                self.selection,
                self.active.last().copied(),
                &self.fold_cache,
            )
        };
        self.status = "请在一行内选中要高亮的文字".into();
        let (Some(sel), Some(v)) = (sel, v) else {
            return;
        };
        let ((row, a), (end, b)) = sel.bounds();
        if row != end || a == b {
            return;
        }
        if let Some(l) = fold.context.line(&self.session, v, row) {
            let word = {
                let t = self.session.line_text(l);
                t[floor_char(&t, a)..floor_char(&t, b)].to_owned()
            };
            self.auto_color(&word, RuleScope::Doc(l.doc));
        }
    }
    pub(super) fn color_keywords(&mut self) {
        let scope = self.active_scope();
        for word in self
            .keyword_input
            .clone()
            .split([',', '，', ';', '；', '\n'])
            .map(str::trim)
        {
            self.auto_color(word, scope.clone());
        }
    }
    pub(super) fn show_results(&mut self) {
        if self.focus_reading {
            self.toggle_focus_reading();
        }
        self.mcap_analysis.collapse();
        self.workbench.results();
    }
    pub(super) fn text_panel(&mut self, ctx: &egui::Context) {
        if self.mcap_analysis.is_open() {
            self.workbench.close();
        }
        if !self.workbench.open {
            return;
        }
        let Some(&v) = self.active.last() else { return };
        if self.workbench.tab == crate::text_workbench::Tab::Results {
            self.ensure_find();
        }
        if let Some(action) = self.workbench.show(
            ctx,
            &self.session,
            v,
            self.selected,
            &self.find_cache.matches,
            &self.find_input,
        ) {
            self.text_action(v, action);
            if let Some(note) = self.workbench.note.take() {
                self.status = note;
            }
        }
    }
    pub(super) fn text_action(&mut self, v: ViewId, a: Action) {
        match a {
            Action::Find => self.open_find(),
            Action::Query(q) => self.fork_from(
                v,
                q,
                self.active.last() != Some(&v) && self.side_view == Some(v),
            ),
            Action::Named(q, title) => {
                self.start_edit(Edit::Named(v, q, truncate_chars(&title, 40), title, false))
            }
            Action::History(key, chart) => {
                if self.active.last() != Some(&v) {
                    self.set_active_path(self.session.view_path(v));
                }
                self.mcap_analysis.collapse();
                self.workbench.history(key, chart);
            }
            Action::Locate(l) => self.activate_doc_line(l.doc, l.line),
            Action::Jump(i) => {
                if self.workbench.tab == crate::text_workbench::Tab::Results {
                    self.find_cache.cursor = self.find_cache.matches.binary_search(&i).ok();
                }
                self.jump_row(v, i, false);
            }
            Action::MarkAll => {
                let n = self.session.mark_iter(v, self.find_cache.matches.iter());
                self.status = format!("已为查找结果新增 {n} 条事件书签");
            }
            Action::ResultsView => {
                let q = neolog_core::filter::search_term(&self.find_input, self.find_options);
                self.start_edit(Edit::Named(
                    v,
                    q,
                    format!("查找 {}", truncate_chars(&self.find_input, 32)),
                    self.find_input.clone(),
                    true,
                ));
            }
            Action::Range(a, b) => self.start_edit(Edit::Range(v, a, b)),
        }
    }
    pub(super) fn measure(&mut self, v: ViewId) {
        self.start_edit(Edit::Measure(v, self.anchors.lines));
    }
    pub(super) fn measure_status(&mut self, ui: &mut Ui) {
        let (sel, v, fold) = if self.side_focused() {
            (self.side_selection, self.side_view, &self.side_fold)
        } else {
            (
                self.selection,
                self.active.last().copied(),
                &self.fold_cache,
            )
        };
        if let (Some(sel), Some(v)) = (sel, v) {
            let ((a, _), (b, _)) = sel.bounds();
            if a != b {
                let time = |i| {
                    fold.context
                        .line(&self.session, v, i)
                        .and_then(|l| self.session.line_time(l))
                };
                let diff = time(a)
                    .zip(time(b))
                    .map(|(x, y)| annotations::delta(x, y))
                    .unwrap_or_else(|| "无时间".into());
                ui.small(format!("选中 {} 行 · Δ {diff}", b - a + 1));
            }
        }
        if self.anchors.lines.iter().all(Option::is_none) {
            return;
        }
        let positions = self
            .anchors
            .lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| {
                let l = (*l)?;
                Some(format!(
                    "{}  {} #{}  {}",
                    ["A", "B"][i],
                    self.session.doc(l.doc)?.short_name(),
                    l.line as usize + 1,
                    format_ts(self.session.line_time(l)?)
                ))
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Some((a, b)) = self.anchors.times(&self.session) {
            if ui
                .small_button(format!("A → B  Δ {}", annotations::delta(a, b)))
                .on_hover_text(format!("{positions}\n点击提取区间日志"))
                .clicked()
            {
                if let Some(v) = v {
                    self.measure(v);
                }
            }
        } else {
            ui.small(if self.anchors.lines[0].is_some() {
                "已设 A · 待设 B"
            } else {
                "已设 B · 待设 A"
            })
            .on_hover_text(positions);
        }
        if ui.small_button("×").on_hover_text("清除时间锚点").clicked() {
            self.anchors = Default::default();
        }
    }
    pub(super) fn bookmarks_panel(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("上一书签").clicked() {
                self.details.side = false;
                self.step_mark(true, false);
            }
            if ui.small_button("下一书签").clicked() {
                self.details.side = false;
                self.step_mark(true, true);
            }
            if ui
                .small_button("清空全部书签")
                .on_hover_text("工作区全部书签和备注 · Ctrl+Z 可撤销")
                .clicked()
            {
                self.session.restore_marks(&Default::default());
                self.status = "已清空书签 · Ctrl+Z 撤销".into();
            }
            if ui.small_button("仅书签").clicked() {
                self.fork_bookmarks();
            }
        });
        let Some(&v) = self.active.last() else { return };
        match self.notes.panel(ui, &self.session, v, self.selected) {
            Some(NoteAction::Jump(i)) => {
                self.jump_row(v, i, false);
                if !self.sidebar_pinned {
                    self.set_sidebar(false);
                }
            }
            Some(NoteAction::Anchor(l, i)) => {
                self.anchors.lines[i] = Some(l);
            }
            Some(NoteAction::Locate(l)) => {
                self.activate_doc_line(l.doc, l.line);
                if !self.sidebar_pinned {
                    self.set_sidebar(false);
                }
            }
            Some(NoteAction::Delete(l)) => {
                self.session.toggle_bookmark(l);
            }
            Some(NoteAction::Export) => {
                let Some(path) = rfd::FileDialog::new()
                    .set_file_name("bookmarks.txt")
                    .save_file()
                else {
                    return;
                };
                if path.canonicalize().ok().is_some_and(|p| {
                    self.session
                        .docs()
                        .iter()
                        .any(|d| d.path.canonicalize().as_ref().ok() == Some(&p))
                }) {
                    self.status = "不能覆盖已打开的日志".into();
                    return;
                }
                self.status = match std::fs::File::create(&path).and_then(|f| {
                    self.notes
                        .write(&self.session, v, std::io::BufWriter::new(f))
                }) {
                    Ok(()) => format!("书签已导出到 {}", path.display()),
                    Err(e) => format!("导出失败 {e}"),
                };
            }
            None => {}
        }
    }
    pub(super) fn schemes_panel(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("上一高亮").clicked() {
                self.step_mark(false, false);
            }
            if ui.small_button("下一高亮").clicked() {
                self.step_mark(false, true);
            }
            if ui.small_button("仅高亮").clicked() {
                if let Some(&v) = self.active.last() {
                    self.fork_from(v, "hl:".into(), false);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.keyword_input)
                    .hint_text("关键词，用逗号分隔")
                    .desired_width(145.),
            );
            if ui.button("自动分色").clicked() {
                self.color_keywords();
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.scheme_name)
                    .hint_text("项目方案名")
                    .desired_width(145.),
            );
            let name = self.scheme_name.trim();
            if ui
                .add_enabled(
                    !name.is_empty(),
                    egui::Button::new(if self.schemes.iter().any(|s| s.name == name) {
                        "更新方案"
                    } else {
                        "保存方案"
                    }),
                )
                .clicked()
            {
                self.schemes.retain(|s| s.name != name);
                self.schemes
                    .push(Scheme::capture(&self.session, name.into()));
                self.save_user_state();
            }
        });
        let mut remove = None;
        let doc = match self.active_scope() {
            RuleScope::Doc(d) => Some(d),
            _ => None,
        };
        for (i, scheme) in self.schemes.iter().enumerate() {
            ui.push_id(i, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .small_button("套用")
                        .on_hover_text("替换当前规则，找不到原文件时映射到当前文件")
                        .clicked()
                    {
                        self.status = match scheme.apply(&mut self.session, doc) {
                            Ok(()) => {
                                self.scheme_name = scheme.name.clone();
                                format!("已套用 {}", scheme.name)
                            }
                            Err(e) => e,
                        };
                    }
                    if ui.small_button("删除").clicked() {
                        remove = Some(i);
                    }
                    ui.add(egui::Label::new(&scheme.name).truncate());
                })
            });
        }
        if let Some(i) = remove {
            self.schemes.remove(i);
            self.save_user_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_shortcuts_match_exact_modifiers_and_leave_find_keys_alone() {
        use LogShortcut::*;
        for (key, mods, expected) in [
            (Key::F2, Modifiers::CTRL, Some(ToggleBookmark)),
            (Key::F2, Modifiers::NONE, Some(NextBookmark)),
            (Key::F2, Modifiers::SHIFT, Some(PreviousBookmark)),
            (Key::F2, Modifiers::ALT, Some(Rename)),
            (Key::F2, Modifiers::CTRL | Modifiers::SHIFT, None),
            (Key::F2, Modifiers::CTRL | Modifiers::ALT, None),
            (Key::F3, Modifiers::NONE, None),
            (Key::F3, Modifiers::SHIFT, None),
            (Key::F3, Modifiers::CTRL, Some(NextHighlight)),
            (
                Key::F3,
                Modifiers::CTRL | Modifiers::SHIFT,
                Some(PreviousHighlight),
            ),
        ] {
            let ctx = egui::Context::default();
            let _ = ctx.run(
                egui::RawInput {
                    modifiers: mods,
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: mods,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    assert_eq!(log_shortcut(ctx), expected);
                    assert_eq!(
                        ctx.input_mut(|i| i.consume_key(mods, key)),
                        expected.is_none()
                    );
                },
            );
        }
    }
}
