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
fn write_sample(w: &mut impl Write, data: &Sample) -> io::Result<()> {
    write!(w,"<h2>MCAP 属性变化</h2><p>{} · 目标 {} · 采样 {}</p><table><tr><th>属性<th>前值<th>当前值<th>变化",esc(&data.name),format_ts(data.target),format_ts(data.time))?;
    for (k, a, b, d) in &data.attrs {
        write!(
            w,
            "<tr><td>{}<td>{}<td>{}<td>{}",
            esc(k),
            esc(a),
            esc(b),
            esc(d)
        )?
    }
    write!(w, "</table>")?;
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
        write!(w,"<h3>{} · {} 个采样</h3><p>{} — {} · 最小 {} · 最大 {}</p><svg viewBox='0 0 1000 190'><polyline fill='none' stroke='#007877' stroke-width='2' points='",esc(&data.field),data.points.len(),format_ts(first.0),format_ts(last.0),min,max)?;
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
    w: &mut impl Write,
    c: &neolog_core::session::ScanControl,
) -> io::Result<()> {
    let n = s.visible_len(v);
    let node = s.view(v).ok_or(io::ErrorKind::InvalidInput)?;
    write!(w,"<!doctype html><html lang=zh-CN><meta charset=utf-8><meta http-equiv='Content-Security-Policy' content=\"default-src 'none'; style-src 'unsafe-inline'\"><title>NeoLogger 排障报告</title><style>body{{font:14px system-ui;color:#203648;max-width:1200px;margin:auto;padding:3%}}h2{{color:#007877}}table{{border-collapse:collapse;width:100%}}tr:nth-child(even),svg{{background:#f1f6f8}}td,th{{padding:6px;text-align:left;vertical-align:top;overflow-wrap:anywhere;white-space:pre-wrap}}td:first-child{{min-width:160px}}th{{background:#184054;color:white}}svg{{width:100%}}</style><h1>NeoLogger · 排障报告</h1><p>{} · {} 行 · {}</p><p>条件 {} · {}</p>",esc(&node.title),n,chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z"),esc(&node.query),esc(&node.note))?;
    let mut marks = vec![];
    write!(w, "<h2>文件与校时</h2><ul>")?;
    for d in s.docs().iter().filter(|d| !d.retired) {
        write!(
            w,
            "<li>{} · {} · 校正 {:+.3} ms · UTC 偏移 {} 分钟</li>",
            esc(&d.short_name()),
            esc(&d.plugin_id),
            d.offset_ns as f64 / 1e6,
            d.zone_minutes
        )?;
        for line in s.bookmark_list(d.id) {
            if (line as usize) < d.len() {
                let l = LineRef { doc: d.id, line };
                marks.push((s.line_time(l), l))
            }
        }
    }
    marks.sort_unstable();
    write!(w,"</ul><h2>工作区书签与备注 · {}</h2><table><tr><th>时间<th>文件与行号<th>分组 / 标签 / 备注<th>事件",marks.len())?;
    for (_, l) in marks {
        let note = s
            .note(l)
            .map(|n| format!("{} / {}", n.group, n.label))
            .unwrap_or_default();
        write!(
            w,
            "<tr><td>{}<td>{}:{}<td>{}<td>{}",
            ts(s, l),
            esc(&s.doc(l.doc).unwrap().short_name()),
            l.line + 1,
            esc(&note),
            esc(&s.event_text(l))
        )?;
    }
    write!(w, "</table>")?;
    if let Some(data) = data {
        write_sample(w, data)?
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
                esc(&s.doc(l.doc).unwrap().short_name()),
                l.line + 1,
                esc(&s.line_text(l))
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
        let Some(path) = rfd::FileDialog::new()
            .set_title("导出当前视图、工作区书签及已展开的联动曲线")
            .add_filter("离线 HTML", &["html"])
            .set_file_name("NeoLogger-排障报告.html")
            .save_file()
        else {
            return;
        };
        let data = self.link.data.clone().filter(|_| self.link.open);
        let s = self.session.clone();
        self.report = Some(crate::jobs::Job::start(move |c| {
            let staged = export::Staged::write(&s, path.clone(), s.visible_len(v), |w| {
                html(&s, v, data.as_deref(), w, &c)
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
        html(&s, v, Some(&sample), &mut out, &Default::default()).unwrap();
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
