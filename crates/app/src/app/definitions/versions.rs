use super::*;
use ros2::{Choice, Version};

pub(super) struct Versions {
    active: Choice,
    entries: Vec<Version>,
    errors: Vec<String>,
    selected: usize,
    pub(super) channel_only: bool,
    freeze: bool,
}
impl Versions {
    pub(super) fn new(defs: &Definitions, ch: &ros2::Channel, name: &str) -> Self {
        let active = defs.active(ch);
        let mut entries = vec![];
        let mut errors = vec![];
        let mut candidates = vec![];
        if ch.embedded.is_some() {
            candidates.push(Choice::Embedded);
        }
        if defs.directory.contains_key(name) {
            candidates.push(Choice::Directory);
        }
        if defs.types.contains_key(name) {
            candidates.push(Choice::Manual);
        }
        if matches!(active, Choice::Frozen(_)) {
            candidates.push(active.clone());
        }
        for choice in candidates {
            match defs.version(ch, &choice) {
                Ok(v) => entries.push(v),
                Err(e) => errors.push(format!("{} · {e}", choice.label())),
            }
        }
        let selected = entries.iter().position(|v| v.source == active).unwrap_or(0);
        Self {
            active,
            entries,
            errors,
            selected,
            channel_only: true,
            freeze: false,
        }
    }
    pub(super) fn source(&self) -> Option<&str> {
        self.entries.get(self.selected).map(|v| v.text.as_str())
    }
    pub(super) fn label(&self) -> &'static str {
        if self.active == Choice::Auto {
            "缺少定义"
        } else {
            self.active.label()
        }
    }
    pub(super) fn draw(&mut self, ui: &mut Ui) -> Option<Choice> {
        let mut action = None;
        let conflict = self.entries.windows(2).any(|v| v[0].layout != v[1].layout);
        let title = if conflict {
            "⚠ 定义冲突 · 查看差异与绑定"
        } else {
            "版本、依赖与绑定"
        };
        ui.collapsing(title, |ui| {
            for error in &self.errors {
                ui.colored_label(ui.visuals().warn_fg_color, error);
            }
            for (i, v) in self.entries.iter().enumerate() {
                ui.selectable_value(
                    &mut self.selected,
                    i,
                    format!(
                        "{}  {}  {}",
                        v.source.label(),
                        v.fingerprint,
                        if v.source == self.active {
                            "当前"
                        } else {
                            ""
                        }
                    ),
                );
            }
            if let Some(v) = self.entries.get(self.selected) {
                let other = self.entries.iter().find(|a| a.layout != v.layout);
                if let Some(a) = other {
                    ui.weak(format!(
                        "− {}    + {}    ·    按声明顺序比较，含依赖",
                        a.source.label(),
                        v.source.label()
                    ));
                }
                egui::ScrollArea::both()
                    .id_salt("version-diff")
                    .max_height(110.)
                    .show(ui, |ui| {
                        let old = other.map_or(&v.layout, |a| &a.layout);
                        for i in 0..old.len().max(v.layout.len()) {
                            let (a, b) = (old.get(i), v.layout.get(i));
                            if a != b {
                                if let Some(a) = a {
                                    ui.colored_label(ui.visuals().warn_fg_color, format!("− {a}"));
                                }
                                if let Some(b) = b {
                                    ui.colored_label(theme::p().ok, format!("+ {b}"));
                                }
                            } else if other.is_none() {
                                if let Some(b) = b {
                                    ui.monospace(b);
                                }
                            }
                        }
                    });
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.channel_only, true, "本通道");
                    ui.selectable_value(&mut self.channel_only, false, "本录包同类型");
                    ui.checkbox(&mut self.freeze, "固定版本")
                        .on_hover_text("保存包含依赖的定义副本，目录变化时继续使用该副本");
                    if ui.button("验证并绑定").clicked() {
                        action = Some(if self.freeze {
                            Choice::Frozen(v.layout.join("\n"))
                        } else {
                            v.source.clone()
                        });
                    }
                });
            }
            if ui.button("解除所选范围绑定").clicked() {
                action = Some(Choice::Auto);
            }
        });
        action
    }
}

pub(super) fn validate(
    file: &neolog_core::LogDoc,
    draft: &Definitions,
    line: usize,
    ctl: &neolog_core::session::ScanControl,
) -> Result<Preview, String> {
    let bag = file.bag().ok_or("录包已关闭")?;
    let id = bag.channel_for_line(line).ok_or("通道不存在")?;
    let ch = bag
        .ros_channels()
        .find(|c| c.id == id)
        .ok_or("通道不存在")?;
    let attrs = bag.preview_ros(line, draft)?;
    let mut checked = 1;
    for channel in bag.ros_channels().filter(|c| {
        c.id == id
            || (!ch.name.is_empty() && c.name == ch.name && draft.choice(c) == draft.choice(&ch))
    }) {
        let mut first = None;
        let mut last = None;
        let mut count = 0;
        for i in bag.channel_lines(channel.id) {
            if ctl.cancelled() {
                return Err("验证已取消".into());
            }
            first.get_or_insert(i);
            last = Some(i);
            count += 1;
        }
        let mid = bag
            .channel_lines(channel.id)
            .take_while(|_| !ctl.cancelled())
            .nth(count / 2);
        let mut seen = HashSet::from([line]);
        for i in [first, mid, last].into_iter().flatten() {
            if seen.insert(i) {
                bag.preview_ros(i, draft)
                    .map_err(|e| format!("#{} 第 {} 行 · {e}", channel.id, i + 1))?;
                checked += 1;
            }
        }
    }
    let mut result = vec![("已验证样本数".into(), checked.to_string())];
    result.extend(
        attrs
            .into_iter()
            .take(32)
            .map(|(k, v)| (k, truncate_chars(&v.to_string(), 120))),
    );
    Ok(result)
}
