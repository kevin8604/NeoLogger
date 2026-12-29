//! Explicit scan, separate from opening the recording. Keep only bounded
//! examples per channel, even if every sample in a large recording is invalid.
use super::*;
use crate::jobs::Job;
use neolog_core::{mcap::McapBag, session::ScanControl, LogDoc};

#[derive(serde::Serialize)]
struct Channel {
    channel: u16,
    topic: String,
    message: String,
    source: String,
    conflict: bool,
    first_line: Option<usize>,
    total: usize,
    failed: usize,
    examples: Vec<(usize, String)>,
}
#[derive(Default, serde::Serialize)]
struct Report {
    total: usize,
    failed: usize,
    channels: Vec<Channel>,
}
fn scan(b: &McapBag, ctl: &ScanControl) -> Report {
    let mut r = Report::default();
    for ch in b.ros_channels() {
        let source = b.ros_source(ch.id);
        let mut c = Channel {
            channel: ch.id,
            topic: ch.topic.into(),
            message: ch.name.into(),
            source: source.clone().unwrap_or_else(|e| e),
            conflict: b.version_conflict(&ch),
            first_line: None,
            total: 0,
            failed: 0,
            examples: vec![],
        };
        for line in b.channel_lines(ch.id) {
            if ctl.cancelled() {
                return Report::default();
            }
            if r.total % 128 == 0 {
                ctl.report(r.total, b.len());
            }
            c.first_line.get_or_insert(line + 1);
            c.total += 1;
            r.total += 1;
            let error = match &source {
                Ok(_) => b.verify_ros(line).err(),
                Err(e) => Some(e.clone()),
            };
            if let Some(error) = error {
                c.failed += 1;
                r.failed += 1;
                if c.examples.len() < 16 {
                    c.examples.push((line + 1, error));
                }
            }
        }
        r.channels.push(c);
    }
    r.channels
        .sort_by_key(|c| (c.failed == 0, !c.conflict, c.channel));
    r
}

pub(super) struct Window {
    doc: DocId,
    key: (u64, u64),
    job: Option<Job<Report>>,
    report: Option<Report>,
    error: Option<String>,
    only_errors: bool,
    filter: String,
}
impl Window {
    pub(super) fn new(file: &LogDoc) -> Self {
        let b = file.bag().unwrap();
        let key = (b.generation(), b.definition_revision());
        let file = file.clone();
        Self {
            doc: file.id,
            key,
            job: Some(Job::start(move |ctl| scan(file.bag().unwrap(), &ctl))),
            report: None,
            error: None,
            only_errors: false,
            filter: String::new(),
        }
    }
}

impl NeoLogApp {
    pub(super) fn start_diagnostics(&mut self, doc: DocId) {
        if let Some(file) = self.session.doc(doc).filter(|d| d.bag().is_some()) {
            self.ros_diagnostics = Some(Window::new(file));
        }
    }
    pub(super) fn diagnostics_window(&mut self, ctx: &egui::Context) {
        let Some(mut w) = self.ros_diagnostics.take() else {
            return;
        };
        let Some(file) = self.session.doc(w.doc) else {
            return;
        };
        let Some(b) = file.bag() else { return };
        if w.key != (b.generation(), b.definition_revision()) {
            w = Window::new(file);
        }
        if let Some(done) = w.job.as_ref().and_then(|j| j.poll(ctx)) {
            w.job = None;
            match done {
                Ok(report) => w.report = Some(report),
                Err(e) => w.error = Some(e),
            }
        }
        let (mut open, mut retry, mut jump, mut hex, mut edit) = (true, false, None, None, None);
        egui::Window::new("MCAP 解析诊断")
            .default_width(680.)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(file.short_name());
                    if ui.button("重新检查").clicked() {
                        retry = true;
                    }
                    if ui.button("重载目录定义").clicked() {
                        self.ros.reload();
                    }
                    if ui.button("依赖与目录…").clicked() {
                        self.ros.open_directories();
                    }
                    if let Some(report) = &w.report {
                        if ui.button("导出 JSON…").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .set_file_name("mcap-diagnostics.json")
                                .save_file()
                            {
                                match serde_json::to_vec_pretty(report)
                                    .map_err(|e| e.to_string())
                                    .and_then(|data| {
                                        std::fs::write(p, data).map_err(|e| e.to_string())
                                    }) {
                                    Ok(()) => {
                                        self.status = format!(
                                            "已导出 {} 个通道的诊断报告",
                                            report.channels.len()
                                        )
                                    }
                                    Err(err) => w.error = Some(err),
                                }
                            }
                        }
                    }
                });
                if let Some(error) = &w.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                if let Some(job) = &w.job {
                    ui.spinner();
                    ui.label(job.label("正在验证 CDR 消息，关闭窗口可取消"));
                    return;
                }
                let Some(r) = &w.report else { return };
                let success = if r.total == 0 {
                    "—".into()
                } else {
                    format!(
                        "{:.2}%",
                        100. * (r.total - r.failed) as f64 / r.total as f64
                    )
                };
                ui.label(format!(
                    "{} 个 CDR 通道 · {} 条 · 成功率 {success} · {} 条失败 · {} 个定义冲突",
                    r.channels.len(),
                    r.total,
                    r.failed,
                    r.channels.iter().filter(|c| c.conflict).count()
                ));
                ui.horizontal(|ui| {
                    ui.checkbox(&mut w.only_errors, "仅问题");
                    ui.add(TextEdit::singleline(&mut w.filter).hint_text("Topic / 类型 / 错误"));
                    ui.weak("每通道保留前 16 个失败样本");
                });
                let needle = w.filter.to_lowercase();
                egui::ScrollArea::vertical()
                    .max_height(400.)
                    .show(ui, |ui| {
                        for c in &r.channels {
                            if w.only_errors && c.failed == 0 && !c.conflict {
                                continue;
                            }
                            if !needle.is_empty()
                                && !format!(
                                    "{} {} {} {:?}",
                                    c.topic, c.message, c.source, c.examples
                                )
                                .to_lowercase()
                                .contains(&needle)
                            {
                                continue;
                            }
                            ui.separator();
                            ui.horizontal_wrapped(|ui| {
                                ui.strong(format!("#{}  {} · {}", c.channel, c.topic, c.message));
                                if c.conflict {
                                    ui.colored_label(ui.visuals().warn_fg_color, "定义冲突");
                                }
                                if let Some(n) = c.first_line {
                                    if ui.small_button("定义与差异").clicked() {
                                        edit = Some(n - 1);
                                    }
                                }
                            });
                            ui.label(format!("{} · 失败 {}/{}", c.source, c.failed, c.total));
                            for (n, reason) in &c.examples {
                                ui.horizontal(|ui| {
                                    if ui.link(format!("第 {n} 行")).clicked() {
                                        jump = Some(n - 1);
                                    }
                                    if ui.small_button("Hex").clicked() {
                                        hex = Some(n - 1);
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(reason)
                                                .color(ui.visuals().error_fg_color),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(reason);
                                });
                            }
                        }
                    });
            });
        if let Some(n) = edit {
            self.ros.open(&self.session, w.doc, Some(n));
        }
        if let Some(n) = jump {
            let node = match b.node(n) {
                "" | "-" => b.topic(n),
                v => v,
            }
            .to_owned();
            self.activate_doc_line(w.doc, n as u32);
            self.snapshots.reveal_node(w.doc, &node);
            open = false;
        }
        if let Some(n) = hex {
            self.inspect_payload(LineRef::new(w.doc, n));
            if let Some(view) = &mut self.payload_view {
                view.hex = true;
            }
        }
        if open {
            if retry {
                self.start_diagnostics(w.doc);
            } else {
                self.ros_diagnostics = Some(w);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostics_show_missing_schema_and_valid_samples() {
        for embedded in [false, true] {
            let s = crate::test_bag::ros2(
                if embedded {
                    "ok-diagnostic"
                } else {
                    "missing-diagnostic"
                },
                embedded,
            );
            let report = scan(s.doc(0).unwrap().bag().unwrap(), &ScanControl::default());
            assert_eq!(report.total, 3);
            assert_eq!(report.failed, if embedded { 0 } else { 3 });
            if !embedded {
                assert_eq!(report.channels[0].examples[0].0, 1);
            }
        }
    }
}
