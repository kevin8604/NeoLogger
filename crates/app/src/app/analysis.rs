use super::*;
use neolog_core::time::{parse_time_of_day, NS_PER_DAY};

#[derive(Default)]
pub(super) struct Analysis {
    pub target: Option<ViewId>,
    pub jump_error: String,
    pub clock: Option<(DocId, String, i32)>,
    pub excluded: HashSet<DocId>,
    pub sort: usize,
}
fn target_time(input: &str, base: Option<i64>) -> Option<i64> {
    if input.starts_with(['+', '-']) {
        let (n, factor) = [("ms", 1e6), ("s", 1e9), ("m", 60e9), ("h", 3600e9)]
            .into_iter()
            .find_map(|(suffix, k)| Some((input.strip_suffix(suffix)?, k)))?;
        let delta = n.parse::<f64>().ok()? * factor;
        if !delta.is_finite() {
            return None;
        }
        return base?.checked_add(delta.round() as i64);
    }
    if let Some(t) = parse_time_of_day(input) {
        let day = base?.div_euclid(NS_PER_DAY);
        return day.checked_mul(NS_PER_DAY)?.checked_add(t);
    }
    chrono::NaiveDateTime::parse_from_str(&input.replace('T', " "), "%Y-%m-%d %H:%M:%S%.f")
        .ok()?
        .and_utc()
        .timestamp_nanos_opt()
}
pub(super) fn nearest(s: &Session, v: ViewId, time: i64) -> Option<usize> {
    let n = s.visible_len(v);
    let stamp = |i| s.line_time(s.line_ref(v, i)?);
    let root = s.view(*s.view_path(v).first()?)?;
    let sorted = match root.base {
        Base::Doc(d) => s.doc(d)?.time_sorted(),
        Base::Merged(_) => {
            !matches!(
                root.filters.order,
                Some(
                    neolog_core::filter::SearchOrder::File
                        | neolog_core::filter::SearchOrder::Level
                )
            ) && stamp(0).is_some()
        }
        _ => false,
    };
    let candidate = |i| Some((stamp(i)?.abs_diff(time), i));
    if !sorted {
        return (0..n).filter_map(candidate).min().map(|(_, i)| i);
    }
    let lower = |target| {
        let (mut a, mut b) = (0, n);
        while a < b {
            let mid = a + (b - a) / 2;
            if stamp(mid).is_some_and(|t| t < target) {
                a = mid + 1
            } else {
                b = mid
            }
        }
        a
    };
    let i = lower(time);
    let (_, row) = [i.checked_sub(1), (i < n).then_some(i)]
        .into_iter()
        .flatten()
        .filter_map(candidate)
        .min()?;
    Some(lower(stamp(row)?))
}
fn destination(
    s: &Session,
    v: ViewId,
    input: &str,
    base: Option<i64>,
) -> Result<(usize, String), String> {
    let n = s.visible_len(v);
    if n == 0 {
        return Err("目标视图为空".into());
    }
    let row = if let Some(num) = input.strip_suffix('%') {
        let pct = num
            .parse::<f64>()
            .ok()
            .filter(|x| (0.0..=100.).contains(x))
            .ok_or("百分比范围 0–100%")?;
        ((n - 1) as f64 * pct / 100.).round() as usize
    } else if let Ok(i) = input.parse::<usize>() {
        if i == 0 || i > n {
            return Err(format!("行号范围 1–{n}"));
        }
        i - 1
    } else {
        let t = target_time(input, base).ok_or("请输入有效时间，时刻或相对跳转需要时间基准")?;
        let i = nearest(s, v, t).ok_or("目标视图没有时间戳")?;
        let actual = s.line_time(s.line_ref(v, i).unwrap()).unwrap();
        return Ok((
            i,
            format!(
                "目标 {} → {} · Δ {:+.3} ms",
                format_ts(t),
                format_ts(actual),
                actual.saturating_sub(t) as f64 / 1e6
            ),
        ));
    };
    Ok((row, format!("第 {} 行 · 共 {n} 行", row + 1)))
}
impl NeoLogApp {
    pub(super) fn goto_jump(&mut self) {
        let Some(&source) = self.active.last() else {
            return;
        };
        let v = self.analysis.target.unwrap_or(source);
        let base = self
            .selected
            .and_then(|lr| self.session.line_time(lr))
            .or_else(|| {
                self.session
                    .line_time(self.session.line_ref(source, self.top_row)?)
            })
            .or_else(|| self.session.line_time(self.session.line_ref(v, 0)?));
        match destination(&self.session, v, self.goto_input.trim(), base) {
            Err(e) => self.analysis.jump_error = e,
            Ok((i, msg)) => {
                if v != source {
                    self.set_active_path(self.session.view_path(v))
                } else {
                    self.checkpoint()
                }
                self.selected = self.session.line_ref(v, i);
                self.selection = None;
                self.pending_scroll = Some(log_view::Scroll::Row(i));
                if self.side_sync {
                    if let Some(side) = self.side_view {
                        self.side_scroll =
                            Some(log_view::Scroll::Row(sync_row(&self.session, v, i, side)));
                    }
                }
                if self.follow {
                    self.tail.paused = true
                }
                self.status = msg;
                self.goto_open = false;
            }
        }
    }
    pub(super) fn jump_options(&mut self, ui: &mut Ui) {
        let target = self.analysis.target.and_then(|v| self.session.view(v));
        egui::ComboBox::from_label("目标视图")
            .selected_text(target.map_or("当前视图", |v| v.title.as_str()))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.analysis.target, None, "当前视图");
                for node in self.session.views().filter(|v| v.query != "templates:") {
                    let name = self
                        .session
                        .view_path(node.id)
                        .iter()
                        .filter_map(|&v| Some(self.session.view(v)?.title.as_str()))
                        .collect::<Vec<_>>()
                        .join(" / ");
                    ui.selectable_value(&mut self.analysis.target, Some(node.id), name);
                }
            });
        ui.small("行号 · 80% · 14:32:15.350 · +5s · -500ms");
        ui.small("2026-12-28 14:32:15 · 时刻以选中行或首屏行当天为准");
        if !self.analysis.jump_error.is_empty() {
            ui.colored_label(egui::Color32::LIGHT_RED, &self.analysis.jump_error);
        }
    }
    pub(super) fn open_clock(&mut self, selected: Option<DocId>) {
        let id = selected
            .or_else(|| self.selected.map(|lr| lr.doc))
            .or_else(|| {
                self.session
                    .view_docs(*self.active.last()?)
                    .first()
                    .copied()
            });
        let Some(d) = id
            .and_then(|id| self.session.doc(id))
            .filter(|d| d.bag().is_none() && !d.ephemeral)
            .or_else(|| {
                self.session
                    .docs()
                    .iter()
                    .find(|d| d.bag().is_none() && !d.ephemeral)
            })
        else {
            return;
        };
        self.analysis.clock = Some((d.id, (d.offset_ns as f64 / 1e6).to_string(), d.zone_minutes));
    }
    pub(super) fn clock_window(&mut self, ctx: &egui::Context) {
        let Some((id, mut ms, mut zone)) = self.analysis.clock.take() else {
            return;
        };
        let Some(d) = self.session.doc(id) else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut next = id;
        egui::Window::new("文件时间校准")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                egui::ComboBox::from_label("文件")
                    .selected_text(d.short_name())
                    .show_ui(ui, |ui| {
                        for doc in self
                            .session
                            .docs()
                            .iter()
                            .filter(|d| d.bag().is_none() && !d.ephemeral)
                        {
                            ui.selectable_value(&mut next, doc.id, doc.short_name())
                                .on_hover_text(doc.path.display().to_string());
                        }
                    });
                if d.plugin_id == "syslog" {
                    ui.horizontal(|ui| {
                        ui.label("无时区时间 · UTC 偏移（分钟）");
                        ui.add(egui::DragValue::new(&mut zone).range(-840..=840));
                    });
                    ui.small("北京时间填 480。已带时区的时间戳按原时区解析。");
                }
                ui.horizontal(|ui| {
                    ui.label("校正量（毫秒）");
                    ui.add(TextEdit::singleline(&mut ms).desired_width(155.));
                });
                if let Some(raw) = d.raw_time_at(
                    self.selected
                        .filter(|l| l.doc == id)
                        .map_or(0, |l| l.line as usize),
                ) {
                    ui.label(format!(
                        "原始 {} · 已校正 {}",
                        format_ts(raw),
                        format_ts(raw.saturating_add(d.offset_ns))
                    ));
                }
                ui.small("在两份日志中右键同一事件 → 时间测量 → 分别设 A、B");
                if let [Some(a), Some(b)] = self.anchors.lines {
                    if let (Some(ta), Some(tb), Some(db)) = (
                        self.session.line_time(a),
                        self.session.line_time(b),
                        self.session.doc(b.doc),
                    ) {
                        if a.doc != b.doc
                            && db.bag().is_none()
                            && ui
                                .button(format!(
                                    "将 {} 的 B 对齐 A · Δ {:+.3} ms",
                                    db.short_name(),
                                    ta.saturating_sub(tb) as f64 / 1e6
                                ))
                                .clicked()
                        {
                            next = b.doc;
                            zone = db.zone_minutes;
                            ms = (db.offset_ns.saturating_add(ta.saturating_sub(tb)) as f64 / 1e6)
                                .to_string();
                            save = true;
                        }
                    }
                }
                ui.horizontal(|ui| {
                    if ui.button("恢复原始时间").clicked() {
                        ms = "0".into();
                        zone = 0;
                        save = true;
                    }
                    if ui.button("应用").clicked() {
                        save = true
                    }
                });
                if !ms
                    .parse::<f64>()
                    .is_ok_and(|v| v.is_finite() && v.abs() < 9.22e12)
                {
                    ui.small("请输入正负毫秒数");
                }
            });
        if save {
            if let Some(delta) = ms
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && n.abs() < 9.22e12)
            {
                self.start_edit(Edit::Calibrate(next, (delta * 1e6).round() as i64, zone));
                return;
            }
        }
        if next != id {
            self.open_clock(Some(next))
        } else if open {
            self.analysis.clock = Some((id, ms, zone))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jumps_respect_filtered_rows_duplicates_missing_times_and_out_of_order() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let a=s.open_text("a","2026-12-28 14:32:15.350 WARN one\n stack\n2026-12-28 14:32:17 INFO two\n2026-12-28 14:32:16 ERROR three\n");
        let root = s.create_doc_view(a).unwrap();
        let base = s.doc(a).unwrap().time_at(0);
        for (input, i) in [
            ("2", 1),
            ("80%", 2),
            ("0%", 0),
            ("100%", 3),
            ("14:32:15.350", 0),
            ("2026-12-28 14:32:16", 3),
            ("+500ms", 3),
            ("-500ms", 0),
            ("+5s", 2),
        ] {
            assert_eq!(destination(&s, root, input, base).unwrap().0, i, "{input}");
        }
        for input in ["0", "5", "101%", "invalid", "+5", "25:00:00"] {
            assert!(destination(&s, root, input, base).is_err())
        }
        let v = s.fork_view(root, "level>=WARN").unwrap();
        assert_eq!(destination(&s, v, "+500ms", base).unwrap().0, 2);
        let d = s.open_text("b", "no time\n");
        let v = s.create_doc_view(d).unwrap();
        assert!(destination(&s, v, "+1s", base).is_err());
    }
    #[test]
    fn cross_view_jump_restores_history_and_syncs_side() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text("a", "10:00:00 A\n10:00:02 B\n10:00:04 C\n");
        let v = s.create_doc_view(d).unwrap();
        let e = s.open_text("b", "10:00:00 A\n10:00:05 C\n");
        let r = s.create_doc_view(e).unwrap();
        let child = s.fork_view(r, "C").unwrap();
        let mut app = NeoLogApp::with_session(s, vec![v], Default::default(), Default::default());
        app.selected = Some(LineRef::new(d, 0));
        app.side_view = Some(v);
        app.side_sync = true;
        app.analysis.target = Some(child);
        app.goto_input = "+5s".into();
        app.goto_jump();
        assert_eq!(app.selected, Some(LineRef::new(e, 1)));
        assert!(matches!(app.side_scroll, Some(log_view::Scroll::Row(2))));
        assert!(app.navigation.can(false));
    }
}
