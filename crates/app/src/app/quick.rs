use super::*;
use log_view::Selection;

pub(super) struct Popup {
    at: egui::Pos2,
    due: Instant,
    v: ViewId,
    side: bool,
    sel: Selection,
    lr: LineRef,
    word: String,
    kind: Kind,
}
#[derive(PartialEq, Debug)]
enum Kind {
    Text,
    Id,
    Time,
    Number(String),
}

fn classify(s: &Session, lr: LineRef, value: &str) -> Kind {
    let text = s.line_text(lr);
    if neolog_core::correlation_ids(s.plugin_for(lr.doc), &text)
        .iter()
        .any(|x| x.value == value)
    {
        return Kind::Id;
    }
    if value.matches(':').count() >= 2
        && value
            .split(':')
            .take(3)
            .all(|seg| seg.chars().any(|c| c.is_ascii_digit()))
        && s.line_time(lr).is_some()
    {
        return Kind::Time;
    }
    if value.parse::<f64>().is_ok_and(f64::is_finite) {
        if let Some((key, _)) =
            crate::log_fields::fields(s, lr, false)
                .into_iter()
                .find(|(k, val)| {
                    val == value && !k.starts_with('@') && !k.contains(char::is_whitespace)
                })
        {
            return Kind::Number(key);
        }
    }
    Kind::Text
}
impl NeoLogApp {
    pub(super) fn offer_selection(
        &mut self,
        ui: &Ui,
        v: ViewId,
        side: bool,
        sel: Option<Selection>,
    ) {
        if !self.read_prefs.quick_actions
            || !ui.input(|i| i.pointer.primary_released())
            || !ui.ui_contains_pointer()
        {
            return;
        }
        let Some(sel) = sel.filter(|s| !s.is_empty() && s.anchor_row == s.focus_row) else {
            return;
        };
        if self
            .chrome
            .quick
            .as_ref()
            .is_some_and(|p| p.sel == sel && p.v == v && p.side == side)
        {
            return;
        }
        let ((row, a), (_, b)) = sel.bounds();
        if b == usize::MAX || b.saturating_sub(a) > 8192 {
            return;
        }
        let context = if side {
            &self.side_fold.context
        } else {
            &self.fold_cache.context
        };
        let Some(lr) = context.line(&self.session, v, row) else {
            return;
        };
        let line = self.session.line_text(lr);
        let Some(raw) = line.get(a..b) else { return };
        if raw.trim().is_empty() {
            return;
        }
        let Some(at) = ui.input(|i| i.pointer.interact_pos()) else {
            return;
        };
        let kind = classify(&self.session, lr, raw.trim());
        self.chrome.quick = Some(Popup {
            at,
            due: Instant::now() + Duration::from_millis(240),
            v,
            side,
            sel,
            lr,
            word: raw.to_string(),
            kind,
        });
        ui.ctx().request_repaint_after(Duration::from_millis(245));
    }
    pub(super) fn quick_ui(&mut self, ctx: &egui::Context, body: egui::Rect) {
        let Some(p) = self.chrome.quick.take() else {
            return;
        };
        if !self.read_prefs.quick_actions
            || self.chrome.palette.is_some()
            || ctx.input(|i| i.raw_scroll_delta != egui::Vec2::ZERO || i.key_pressed(Key::Escape))
        {
            return;
        }
        let (v, selection) = if p.side {
            (self.side_view, self.side_selection)
        } else {
            (self.active.last().copied(), self.selection)
        };
        if selection != Some(p.sel) || v != Some(p.v) {
            return;
        }
        if Instant::now() < p.due {
            ctx.request_repaint_after(p.due.saturating_duration_since(Instant::now()));
            self.chrome.quick = Some(p);
            return;
        }
        let mut action = "";
        let y = if p.at.y > body.top() + 60. {
            p.at.y - 52.
        } else {
            p.at.y + 24.
        };
        let bar = egui::Area::new("selection-actions".into())
            .order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(p.at.x - 45., y))
            .constrain_to(body)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut button = |name: &'static str| {
                            if ui.small_button(name).clicked() {
                                action = name
                            }
                        };
                        match &p.kind {
                            Kind::Id => {
                                button("调用链");
                                button("全局搜索");
                            }
                            Kind::Time => {
                                button("±5秒");
                                button("±30秒");
                                button("时间关联");
                                button("MCAP 联动");
                            }
                            Kind::Number(_) => {
                                button("趋势");
                                button("大于");
                                button("等于");
                            }
                            _ => {}
                        }
                        button("复制");
                        button("查找");
                        button("过滤");
                        button("排除");
                        button("高亮");
                        button("×");
                    });
                });
            });
        if action.is_empty() {
            if !bar.response.clicked_elsewhere() && !ctx.input(|i| i.pointer.secondary_pressed()) {
                self.chrome.quick = Some(p);
            }
            return;
        }
        let term = p.word.trim().to_owned();
        if self.focus_reading && matches!(action, "趋势" | "MCAP 联动") {
            self.toggle_focus_reading();
        }
        match action {
            "复制" => ctx.copy_text(p.word),
            "查找" => {
                if p.side {
                    self.set_active_path(self.session.view_path(p.v));
                }
                self.find_input = term;
                self.find_options = Default::default();
                self.open_find();
            }
            "全局搜索" => {
                self.find_input = term;
                self.find_options = Default::default();
                self.open_global_search();
            }
            "调用链" => self.trace_selection(p.lr, term),
            "时间关联" => self.open_time_window(p.lr),
            "MCAP 联动" => self.show_link(Some(p.lr)),
            "±5秒" | "±30秒" => {
                if let Some(t) = self.session.line_time(p.lr) {
                    let d = if action == "±5秒" {
                        5_000_000_000
                    } else {
                        30_000_000_000
                    };
                    self.start_edit(Edit::Range(
                        p.v,
                        t.saturating_sub(d),
                        t.saturating_add(d + 1),
                    ));
                }
            }
            "趋势" | "大于" | "等于" => {
                if let Kind::Number(k) = p.kind {
                    match action {
                        "趋势" => {
                            self.text_action(p.v, crate::log_fields::Action::History(k, true))
                        }
                        "大于" => self.fork_from(p.v, format!("field:{k}>{term}"), p.side),
                        _ => {
                            self.fork_from(p.v, neolog_core::filter::exact_term(&k, &term), p.side)
                        }
                    }
                }
            }
            "过滤" => self.fork_from(p.v, literal_query(&term), p.side),
            "排除" => self.fork_from(p.v, format!("!({})", literal_query(&term)), p.side),
            "高亮" => self.add_word_rule(p.lr, &term),
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classify_fields_including_request_and_timestamp() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text(
            "a.log",
            "2026-01-15 12:00:01.123 ERROR trace_id=xyz123 latency=85.6\n",
        );
        let lr = LineRef::new(d, 0);
        assert_eq!(classify(&s, lr, "xyz123"), Kind::Id);
        assert_eq!(classify(&s, lr, "85.6"), Kind::Number("latency".into()));
        assert_eq!(classify(&s, lr, "12:00:01.123"), Kind::Time);
        assert_eq!(classify(&s, lr, "ERROR"), Kind::Text);
    }
}
