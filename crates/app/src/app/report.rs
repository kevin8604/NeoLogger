use super::linked::{coordinates, Sample};
use super::*;
use std::io::{self, Write};
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn ts(s: &Session, l: LineRef) -> String {
    s.line_time(l).map_or_else(|| "—".into(), format_ts)
}
fn write_sample(w: &mut impl Write, data: &Sample, opts: Options) -> io::Result<()> {
    let safe = |text: &str| esc(&opts.mask(text));
    write!(w,"<h2>MCAP 属性变化</h2><p>{} · 目标 {} · 采样 {}</p><table><tr><th>属性<th>前值<th>当前值<th>变化",safe(&data.name),format_ts(data.target),format_ts(data.time))?;
    for (k, a, b, d) in &data.attrs {
        if opts.hidden(k) {
            continue;
        }
        write!(
            w,
            "<tr><td>{}<td>{}<td>{}<td>{}",
            safe(k),
            safe(a),
            safe(b),
            safe(d)
        )?
    }
    write!(w, "</table>")?;
    if opts.hidden(&data.field) {
        return Ok(());
    }
    if let (Some(first), Some(last)) = (data.points.first(), data.points.last()) {
        let min = data
            .points
            .iter()
            .map(|v| v.1)
            .fold(f64::INFINITY, f64::min);
        let max = data
            .points
            .iter()
            .map(|v| v.1)
            .fold(f64::NEG_INFINITY, f64::max);
        write!(w,"<h3>{} · {} 个采样</h3><p>{} — {} · 最小 {} · 最大 {}</p><svg viewBox='0 0 1000 190'><polyline fill='none' stroke='#007877' stroke-width='2' points='",safe(&data.field),data.points.len(),format_ts(first.0),format_ts(last.0),min,max)?;
        for (x, y) in coordinates(&data.points) {
            write!(w, "{:.2},{:.2} ", 5. + x * 990., 5. + 180. * y)?
        }
        write!(
            w,
            "'/></svg><details><summary>曲线原始采样</summary><table>"
        )?;
        for &(t, val) in &data.points {
            write!(w, "<tr><td>{}<td>{val}", format_ts(t))?
        }
        write!(w, "</table></details>")?;
    }
    Ok(())
}
fn html(
    s: &Session,
    v: ViewId,
    data: Option<&Sample>,
    opts: Options,
    w: &mut impl Write,
    c: &neolog_core::session::ScanControl,
) -> io::Result<()> {
    let safe = |text: &str| esc(&opts.mask(text));
    let n = if opts.rows { s.visible_len(v) } else { 0 };
    let node = s.view(v).ok_or(io::ErrorKind::InvalidInput)?;
    write!(w,"<!doctype html><html lang=zh-CN><meta charset=utf-8><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>NeoLogger 排障报告</title><style>body{{font:14px system-ui;color:#203648;max-width:1200px;margin:auto;padding:3%}}h2{{color:#007877}}table{{border-collapse:collapse;width:100%}}tr:nth-child(even),svg{{background:#f1f6f8}}td,th{{padding:6px;text-align:left;vertical-align:top;overflow-wrap:anywhere;white-space:pre-wrap}}td:first-child{{min-width:160px}}th{{background:#184054;color:white}}svg{{width:100%}}</style><h1>NeoLogger · 排障报告</h1><p>{} · {} 行 · {}</p><p>条件 {} · {}</p>",safe(&node.title),n,chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z"),safe(&node.query),safe(&node.note))?;
    let mut marks = vec![];
    if opts.clocks {
        write!(w, "<h2>文件与校时</h2><ul>")?;
    }
    for d in s.docs().iter().filter(|d| !d.retired) {
        if opts.clocks {
            write!(
                w,
                "<li>{} · {} · 校正 {:+.3} ms · UTC 偏移 {} 分钟</li>",
                safe(&d.short_name()),
                safe(&d.plugin_id),
                d.offset_ns as f64 / 1e6,
                d.zone_minutes
            )?;
        }
        if !opts.marks {
            continue;
        }
        for line in s.bookmark_list(d.id) {
            if (line as usize) < d.len() {
                let l = LineRef { doc: d.id, line };
                marks.push((s.line_time(l), l))
            }
        }
    }
    if opts.clocks {
        write!(w, "</ul>")?;
    }
    if opts.marks {
        marks.sort_unstable();
        write!(w,"<h2>工作区书签与备注 · {}</h2><table><tr><th>时间<th>文件与行号<th>分组 / 标签 / 备注<th>事件",marks.len())?;
        for (_, l) in marks {
            let note = s
                .note(l)
                .map(|n| format!("{} / {}", n.group, n.label))
                .unwrap_or_default();
            write!(
                w,
                "<tr><td>{}<td>{}:{}<td>{}<td>{}",
                ts(s, l),
                safe(&s.doc(l.doc).unwrap().short_name()),
                l.line + 1,
                safe(&note),
                if opts.context {
                    let d = s.doc(l.doc).unwrap();
                    let (a, b) = d.event_bounds(l.line as usize);
                    safe(
                        &(a.saturating_sub(3)..(b + 3).min(d.len()))
                            .map(|i| d.line_text(i).to_string())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    safe(&s.event_text(l))
                }
            )?;
        }
        write!(w, "</table>")?;
    }
    if let Some(data) = data.filter(|_| opts.curve) {
        write_sample(w, data, opts)?
    }
    if !opts.rows {
        return write!(w, "</html>");
    }
    write!(
        w,
        "<h2>当前视图时间线</h2><table><tr><th>校准时间<th>文件与行号<th>日志"
    )?;
    for i in 0..n {
        if i.is_multiple_of(512) {
            c.report(i, n);
            if c.cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
        if let Some(l) = s.line_ref(v, i) {
            write!(
                w,
                "<tr><td>{}<td>{}:{}<td>{}",
                ts(s, l),
                safe(&s.doc(l.doc).unwrap().short_name()),
                l.line + 1,
                safe(&s.line_text(l))
            )?;
        }
    }
    write!(w, "</table></html>")
}
impl NeoLogApp {
    pub(super) fn export_case_report(&mut self) {
        let Some(&v) = self.active.last() else { return };
        if self.link.open && self.link.job_pending() {
            self.status = "请等待 MCAP 采样完成再导出".into();
            return;
        }
        if self.report.is_some() {
            self.status = "正在生成报告".into();
            return;
        }
        self.report_options = Some((v, Options::default()));
    }
    fn write_report(&mut self, v: ViewId, opts: Options) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("导出当前视图、工作区书签及已展开的联动曲线")
            .add_filter("离线 HTML", &["html"])
            .set_file_name("NeoLogger-排障报告.html")
            .save_file()
        else {
            return;
        };
        let data = self
            .link
            .data
            .clone()
            .filter(|_| self.link.open && opts.curve && self.active.last() == Some(&v));
        let s = self.session.clone();
        self.report = Some(crate::jobs::Job::start(move |c| {
            let staged = export::Staged::write(&s, path.clone(), s.visible_len(v), |w| {
                html(&s, v, data.as_deref(), opts, w, &c)
            })
            .map_err(|e| e.to_string())?;
            if c.cancelled() {
                return Err("已取消报告".into());
            }
            staged.publish().map_err(|e| e.to_string())?;
            Ok(path)
        }))
    }
    pub(super) fn poll_report(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.report.as_ref().and_then(|j| j.poll(ctx)) {
            self.report = None;
            self.status = match result.and_then(|r| r) {
                Ok(path) => format!("已导出排障报告 · {}", path.display()),
                Err(e) => format!("导出失败 · {e}"),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn report_escapes_logs_includes_notes_and_numeric_curve() {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text("file", "10:00:00 ERROR <script>bad()</script>\n  stack\n");
        let v = s.create_doc_view(d).unwrap();
        let l = LineRef::new(d, 0);
        s.toggle_bookmark(l);
        s.set_note(
            l,
            neolog_core::persist::BookmarkNote {
                label: "fault & note".into(),
                group: "G".into(),
                color: None,
            },
        );
        let mut out = vec![];
        let sample = Sample {
            field: "rpm".into(),
            points: vec![(50, 1.), (55, 5.)],
            attrs: vec![("rpm".into(), "1".into(), "5".into(), "+4".into())],
            ..Default::default()
        };
        html(
            &s,
            v,
            Some(&sample),
            Options::default(),
            &mut out,
            &Default::default(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        for wanted in [
            "<polyline",
            "fault &amp; note",
            "&lt;script&gt;",
            "stack",
            "rpm",
            "+4",
        ] {
            assert!(text.contains(wanted), "{wanted}")
        }
        assert!(!text.contains("<script>"))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    rows: bool,
    marks: bool,
    clocks: bool,
    curve: bool,
    context: bool,
    ip: bool,
    secret: bool,
    device: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            rows: true,
            marks: true,
            clocks: true,
            curve: true,
            context: false,
            ip: true,
            secret: true,
            device: false,
        }
    }
}
impl Options {
    fn mask(&self, s: &str) -> String {
        use regex::Regex;
        use std::sync::LazyLock;
        static IP: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(?:\d{1,3}\.){3}\d{1,3}\b|(?:[a-f0-9]{1,4}:){2,7}:[a-f0-9:]*|(?:[a-f0-9]{1,4}:){7}[a-f0-9]{1,4}").unwrap()
        });
        static SECRET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)(\b(?:[a-z0-9_-]*token|password|passwd|pwd|secret|api[_-]?key|authorization|密码)\b["']?\s*[:=]\s*)(?:"(?:\\.|[^"\\])*"|'[^']*'|(?:bearer\s+|basic\s+)?[^\s,;}]+)"#).unwrap()
        });
        static DEVICE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)(\b(?:device(?:[_-]?id)?|serial(?:[_-]?(?:number|no))?|sn|设备编号)\b["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;}]+)"#).unwrap()
        });
        let mut out = std::borrow::Cow::Borrowed(s);
        for (active, regex, replacement) in [
            (self.secret, &SECRET, "$1[已隐藏]"),
            (self.ip, &IP, "[IP]"),
            (self.device, &DEVICE, "$1[设备]"),
        ] {
            if active {
                if let std::borrow::Cow::Owned(text) = regex.replace_all(&out, replacement) {
                    out = std::borrow::Cow::Owned(text);
                }
            }
        }
        out.into_owned()
    }
    fn hidden(&self, k: &str) -> bool {
        let test = format!("{k}=value");
        self.mask(&test) != test
    }
}
impl NeoLogApp {
    pub(super) fn report_dialog(&mut self, ctx: &egui::Context) {
        let Some((v, mut opts)) = self.report_options.take() else {
            return;
        };
        let Some(view) = self.session.view(v) else {
            return;
        };
        let mut open = true;
        let mut export = false;
        egui::Window::new("预览排障报告")
            .default_width(610.)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(
                        &mut opts.rows,
                        format!("当前视图 {} 行", self.session.visible_len(v)),
                    );
                    ui.checkbox(
                        &mut opts.marks,
                        format!(
                            "工作区书签及备注 {} 条",
                            self.session
                                .doc_ids()
                                .map(|d| self.session.bookmark_count(d))
                                .sum::<usize>()
                        ),
                    );
                    ui.checkbox(&mut opts.clocks, "文件与校时");
                    ui.add_enabled(
                        self.link.data.is_some() && self.link.open,
                        egui::Checkbox::new(&mut opts.curve, "MCAP 联动"),
                    );
                    ui.checkbox(&mut opts.context, "书签前后各 3 行");
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("隐藏");
                    ui.checkbox(&mut opts.ip, "IP 地址");
                    ui.checkbox(&mut opts.secret, "Token 和密码");
                    ui.checkbox(&mut opts.device, "设备编号");
                });
                ui.separator();
                ui.label(format!(
                    "{} · {}",
                    opts.mask(&view.title),
                    opts.mask(&view.query)
                ));
                ui.weak("以下是部分内容。自动脱敏仅覆盖常见格式，分享前请复核导出文件。");
                egui::ScrollArea::both().max_height(265.).show(ui, |ui| {
                    if opts.marks {
                        for lr in self
                            .session
                            .doc_ids()
                            .flat_map(|d| {
                                self.session
                                    .bookmark_list(d)
                                    .into_iter()
                                    .map(move |line| LineRef { doc: d, line })
                            })
                            .take(4)
                        {
                            let label = self.session.note(lr).map_or("", |n| n.label.as_str());
                            ui.monospace(
                                opts.mask(&format!("★ {label}  {}", self.session.line_text(lr))),
                            );
                        }
                    }
                    if opts.curve && self.link.open {
                        if let Some(data) = self.link.data.as_ref() {
                            ui.label(opts.mask(&format!("MCAP · {} · {}", data.name, data.field)));
                        }
                    }
                    if opts.rows {
                        for i in 0..self.session.visible_len(v).min(15) {
                            if let Some(l) = self.session.line_ref(v, i) {
                                ui.monospace(truncate_chars(
                                    &opts.mask(&self.session.line_text(l)),
                                    600,
                                ));
                            }
                        }
                    }
                });
                export = ui
                    .add_enabled(
                        opts.rows
                            || opts.marks
                            || opts.clocks
                            || (opts.curve && self.link.open && self.link.data.is_some()),
                        egui::Button::new("导出离线 HTML…"),
                    )
                    .clicked();
            });
        if export {
            self.write_report(v, opts);
        } else if open {
            self.report_options = Some((v, opts));
        }
    }
}

#[cfg(test)]
mod privacy_tests {
    use super::*;
    #[test]
    fn masks_json_headers_notes_and_omitted_sections() {
        let opts = Options {
            device: true,
            ..Default::default()
        };
        let input = r#"{"password":"my secret","device_id":"ABC123","token":"token987"} Authorization: Bearer abcdef ip=10.0.0.2"#;
        let safe = opts.mask(input);
        for key in ["my secret", "ABC123", "token987", "abcdef", "10.0.0.2"] {
            assert!(!safe.contains(key), "{safe}");
        }
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text("test.log", &format!("{input}\n"));
        let v = s.create_doc_view(d).unwrap();
        let mut out = vec![];
        html(
            &s,
            v,
            None,
            Options {
                marks: false,
                clocks: false,
                ..opts
            },
            &mut out,
            &Default::default(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("my secret"));
        assert!(!text.contains("文件与校时"));
        assert!(!text.contains("工作区书签"));
        assert!(text.contains("[设备]"));
    }
}
