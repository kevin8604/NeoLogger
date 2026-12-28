use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct Part {
    on: bool,
    or: bool,
    word: String,
}
fn atom(t: &str) -> bool {
    let word = t.strip_prefix('!').unwrap_or(t);
    !word.is_empty()
        && !word.starts_with('!')
        && !word.contains(['(', ')', '"', '|', '\\', '&'])
        && !word.chars().any(char::is_whitespace)
        && !["order:", "context:", "ctx:", "around:"]
            .iter()
            .any(|p| word.starts_with(p))
        && !["AND", "OR", "NOT"]
            .iter()
            .any(|op| op.eq_ignore_ascii_case(word))
        && parse_query(t).is_ok()
}
fn simple(q: &str) -> Option<Vec<Part>> {
    if !q.is_empty() {
        parse_query(q).ok()?;
    }
    let mut list = vec![];
    let mut join = None;
    for t in q.split_whitespace() {
        if t.eq_ignore_ascii_case("OR") || t.eq_ignore_ascii_case("AND") {
            if join.is_some() || list.is_empty() {
                return None;
            }
            join = Some(t.eq_ignore_ascii_case("OR"));
        } else if atom(t) {
            list.push(Part {
                word: t.into(),
                on: true,
                or: join.take().unwrap_or(false),
            });
        } else {
            return None;
        }
    }
    if join.is_some() {
        None
    } else {
        Some(list)
    }
}
fn render(parts: &[Part]) -> String {
    let mut q = String::new();
    for p in parts.iter().filter(|p| p.on) {
        if !q.is_empty() {
            q.push_str(if p.or { " OR " } else { " " });
        }
        q.push_str(&p.word);
    }
    q
}

#[derive(Default)]
struct Preview {
    key: Option<(ViewId, u64, u64, u64, String)>,
    due: Option<Instant>,
    job: Option<crate::jobs::Job<String>>,
    label: String,
}
impl Preview {
    fn poll(&mut self, ctx: &egui::Context, s: &Session, v: ViewId, q: &str) -> String {
        if q.trim().is_empty() {
            *self = Self::default();
            return format!("{} 行", s.visible_len(v));
        }
        let key = (
            v,
            s.rows_rev(v),
            s.bookmark_rev(),
            s.highlight_rev(),
            q.into(),
        );
        if self.key.as_ref() != Some(&key) {
            *self = Self {
                key: Some(key),
                due: Some(Instant::now() + Duration::from_millis(175)),
                label: "估算中…".into(),
                ..Default::default()
            };
        }
        if let Some(due) = self.due {
            if due > Instant::now() {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            } else {
                self.due = None;
                let s = s.clone();
                let text = q.to_string();
                self.job = Some(crate::jobs::Job::start(move |c| {
                    let start = Instant::now();
                    let Ok(q) = parse_query(&text) else {
                        return "条件有误".into();
                    };
                    let n = s.visible_len(v);
                    let mut hits = 0usize;
                    let mut total = 0usize;
                    let mut events = 0;
                    let mut last = None;
                    for i in (0..n).step_by(n.div_ceil(1024).max(1)) {
                        if c.cancelled() {
                            break;
                        }
                        let Some(lr) = s.line_ref(v, i) else { continue };
                        if s.doc(lr.doc).is_some_and(|d| d.bag().is_some()) {
                            return "录包请执行过滤".into();
                        }
                        let head = s.event_head(lr);
                        let head_text = (head != lr).then(|| s.line_text(head));
                        let line = s.line_text(lr);
                        total += 1;
                        if q.matches(&MatchCtx {
                            event_head: head_text.as_deref(),
                            text: &line,
                            plugin: s.plugin_for(lr.doc),
                            time: s.line_time(lr).unwrap_or(0),
                            highlighted: q.uses_highlights()
                                && s.rules_for(lr).any(|r| r.is_match(&line)),
                            bookmarked: s.is_bookmarked(lr),
                        }) {
                            hits += 1;
                            if last != Some(head) {
                                events += 1;
                                last = Some(head);
                            }
                        }
                    }
                    let prefix = if total < n {
                        format!("估计 {} 行", hits.saturating_mul(n) / total.max(1))
                    } else {
                        format!("{events} 事件 · {hits} 行")
                    };
                    format!(
                        "{prefix} · {:.1}% · {}ms",
                        100. * hits as f64 / total.max(1) as f64,
                        start.elapsed().as_millis()
                    )
                }));
            }
        }
        if let Some(result) = self.job.as_ref().and_then(|job| job.poll(ctx)) {
            self.label = result.unwrap_or_default();
            self.job = None;
        }
        self.label.clone()
    }
}

#[derive(Default)]
struct Visual {
    enabled: bool,
    parts: Option<Vec<Part>>,
    draft: Option<(usize, String)>,
    preview: Preview,
    single: Preview,
}
impl Visual {
    fn chips(
        &mut self,
        ui: &mut Ui,
        width: f32,
        q: &mut String,
        s: &Session,
        v: ViewId,
    ) -> egui::Response {
        let parts = self.parts.as_mut().unwrap();
        let mut changed = false;
        let mut remove = None;
        let mut open = None;
        let mut r = ui
            .allocate_ui_with_layout(
                egui::vec2(width, 22.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("filter-chips")
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .max_height(22.)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.;
                                for (i, p) in parts.iter_mut().enumerate() {
                                    ui.push_id(i, |ui| {
                                        if i > 0
                                            && ui
                                                .small_button(if p.or { "OR" } else { "AND" })
                                                .on_hover_text("切换连接方式 · AND 优先于 OR")
                                                .clicked()
                                        {
                                            p.or = !p.or;
                                            changed = true;
                                        }
                                        let label = egui::RichText::new(
                                            p.word.chars().take(32).collect::<String>(),
                                        )
                                        .color(if p.on {
                                            theme::p().accent_strong
                                        } else {
                                            theme::p().faint
                                        });
                                        let btn = ui.selectable_label(
                                            p.on,
                                            if p.on { label } else { label.strikethrough() },
                                        );
                                        if btn.clicked() {
                                            open = Some((i, p.word.clone()));
                                        }
                                        btn.on_hover_text(format!(
                                            "{} · 点击编辑、排除或暂停",
                                            p.word
                                        ));
                                        if ui.small_button("×").clicked() {
                                            remove = Some(i);
                                        }
                                    });
                                }
                                if ui.small_button("＋ 条件").clicked() {
                                    open = Some((parts.len(), String::new()));
                                }
                            });
                        });
                },
            )
            .response;
        if let Some(i) = remove {
            parts.remove(i);
            self.draft = None;
            changed = true;
        }
        if open.is_some() {
            self.draft = open;
        }
        if let Some((i, mut word)) = self.draft.take() {
            let mut keep = true;
            let mut commit = false;
            let w = egui::Window::new("编辑过滤条件")
                .id(egui::Id::new("chip-edit"))
                .collapsible(false)
                .resizable(false)
                .default_pos(r.rect.left_bottom())
                .show(ui.ctx(), |ui| {
                    if let Some(p) = parts.get_mut(i) {
                        changed |= ui.checkbox(&mut p.on, "启用此条件").changed();
                    }
                    let e = ui.add(
                        TextEdit::singleline(&mut word)
                            .hint_text("timeout 或 level:error")
                            .desired_width(260.),
                    );
                    if ui
                        .button(if word.starts_with('!') {
                            "改为包含"
                        } else {
                            "改为排除"
                        })
                        .clicked()
                    {
                        word = word
                            .strip_prefix('!')
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("!{word}"));
                    }
                    let valid = atom(&word);
                    if valid {
                        ui.label(self.single.poll(ui.ctx(), s, v, &word));
                    } else {
                        ui.weak("请输入单个条件，复杂查询请切回表达式");
                    }
                    ui.horizontal(|ui| {
                        commit = ui.add_enabled(valid, egui::Button::new("应用")).clicked()
                            || (valid
                                && e.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                        if ui.button("关闭").clicked() {
                            keep = false;
                        }
                    });
                });
            if commit {
                if let Some(p) = parts.get_mut(i) {
                    p.word = word;
                } else {
                    parts.push(Part {
                        on: true,
                        word,
                        or: false,
                    });
                }
                changed = true;
            } else if keep
                && !ui.input(|i| i.key_pressed(egui::Key::Escape))
                && !w.is_some_and(|x| {
                    x.response.clicked_elsewhere()
                        && !r
                            .rect
                            .contains(ui.input(|i| i.pointer.hover_pos().unwrap_or_default()))
                })
            {
                self.draft = Some((i, word));
            }
        }
        if changed {
            *q = render(parts);
            r.mark_changed();
        }
        r
    }
}

pub fn relax(q: &str) -> Option<String> {
    let mut parts = simple(q)?;
    if parts.len() < 2 || parts.iter().any(|p| p.or) {
        return None;
    }
    parts.pop();
    Some(render(&parts))
}
#[cfg(test)]
mod visual_tests {
    use super::*;
    #[test]
    fn edits_keep_boolean_precedence_and_refuse_complex_syntax() {
        let mut list = simple("error OR timeout AND !network").unwrap();
        assert_eq!(render(&list), "error OR timeout !network");
        list[0].on = false;
        assert_eq!(render(&list), "timeout !network");
        assert!(simple("(a OR b) module:m").is_none());
        assert!(simple("timeout around:5").is_none());
        assert_eq!(relax("error module:m").as_deref(), Some("error"));
        assert!(relax("error OR warn").is_none());
    }
}
