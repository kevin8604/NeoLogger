//! ROS 2 type overrides are validated on an actual sample before publication.
use super::*;
use crate::jobs::Job;
use neolog_core::mcap::{
    ros2::{self, Definitions},
    McapBag,
};
use std::sync::Arc;

mod directories;
mod scan;
mod versions;
use directories::Directories;

pub(super) struct Library {
    dirs: Directories,
    path: PathBuf,
    saved: Arc<Definitions>,
    load_error: Option<String>,
    editor: Option<Editor>,
}

type Preview = Vec<(String, String)>;
struct Editor {
    versions: versions::Versions,
    doc: DocId,
    generation: u64,
    id: u16,
    line: Option<usize>,
    name: String,
    source: String,
    dirty: bool,
    error: Option<String>,
    preview: Option<Preview>,
    job: Option<Job<Result<Preview, String>>>,
    pending: Option<Definitions>,
}
fn read_msg(path: &Path) -> Result<String, String> {
    if std::fs::metadata(path).map_err(|e| e.to_string())?.len() > ros2::MAX_SOURCE as u64 {
        return Err("消息定义超过 1 MiB".into());
    }
    std::fs::read_to_string(path).map_err(|e| format!("无法读取 {} · {e}", path.display()))
}

fn is_idl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("idl"))
}

fn type_from_path(path: &Path, default_package: Option<&str>) -> Option<String> {
    let parent = path.parent()?;
    let package = if parent.ends_with("msg") {
        parent
            .parent()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
    } else {
        None
    }
    .or(default_package)?;
    let stem = path.file_stem()?.to_str()?;
    ros2::type_name(&format!("{package}/{stem}")).ok()
}

impl Editor {
    fn new(
        doc: DocId,
        b: &McapBag,
        defs: &Definitions,
        id: u16,
        requested: Option<usize>,
    ) -> Option<Self> {
        let ch = b.ros_channels().find(|c| c.id == id)?;
        let matches = |&i: &usize| {
            b.channel_for_line(i) == Some(id) && b.payload_kind(i) == Some(McapPayloadKind::Message)
        };
        let line = requested
            .filter(matches)
            .or_else(|| b.topic_lines(ch.topic).find(matches));
        let name = ros2::type_name(ch.name)
            .ok()
            .or_else(|| defs.topics.get(ch.topic).cloned())
            .unwrap_or_default();
        let versions = versions::Versions::new(defs, &ch, &name);
        let source = versions
            .source()
            .or_else(|| defs.source(&name))
            .or(ch.embedded)
            .unwrap_or_default()
            .to_owned();
        Some(Self {
            doc,
            generation: b.generation(),
            versions,
            id,
            line,
            name,
            source,
            dirty: false,
            error: None,
            preview: None,
            job: None,
            pending: None,
        })
    }
    fn invalidate(&mut self) {
        self.error = None;
        self.preview = None;
        self.job = None;
        self.pending = None;
    }
    fn import(&mut self, path: &Path) -> Result<(), String> {
        let source = read_msg(path)?;
        let mut inferred = type_from_path(path, None);
        if is_idl(path) {
            let package = self
                .name
                .split_once('/')
                .or_else(|| inferred.as_deref()?.split_once('/'))
                .map(|(pkg, _)| pkg);
            let blocks = ros2::idl::parse(&source, package)?;
            if !self.name.is_empty() && !blocks.contains_key(&ros2::type_name(&self.name)?) {
                return Err(format!("IDL 未声明 {}", self.name));
            }
            if self.name.is_empty() {
                let stem = path.file_stem().and_then(|s| s.to_str());
                let mut matches = blocks
                    .keys()
                    .filter(|ty| blocks.len() == 1 || ty.rsplit('/').next() == stem);
                inferred = matches.next().cloned().filter(|_| matches.next().is_none());
            }
        }
        if self.name.is_empty() {
            self.name = inferred.unwrap_or_default();
        }
        self.source = source;
        self.dirty = true;
        Ok(())
    }
    fn append_dependency(&mut self, path: &Path) -> Result<(), String> {
        let source = read_msg(path)?;
        let inferred = type_from_path(path, self.name.split('/').next());
        let mut blocks = String::new();
        if is_idl(path) {
            let package = inferred.as_deref().and_then(|ty| ty.split('/').next());
            for (ty, body) in ros2::idl::parse(&source, package)? {
                blocks.push_str(&format!("\n========\nMSG: {ty}\n{body}"));
            }
        } else {
            let ty = inferred.ok_or("请先填写消息类型，或从 包名/msg/类型.msg 导入依赖")?;
            blocks.push_str(&format!("\n========\nMSG: {ty}\n{source}\n"));
        }
        // An editable .msg bundle can combine dependencies of both formats.
        let normalized = ros2::idl::normalize(&self.name, &self.source)?;
        if normalized.as_deref().unwrap_or(&self.source).len() + blocks.len() > ros2::MAX_SOURCE {
            return Err("含依赖的定义超过 1 MiB".into());
        }
        if let Some(text) = normalized {
            self.source = text;
        }
        self.source.push_str(&blocks);
        Ok(())
    }
    fn draft(&self, saved: &Definitions, ch: &ros2::Channel) -> Result<Definitions, String> {
        let name = ros2::type_name(&self.name)?;
        if self.source.trim().is_empty() {
            return Err("请导入或粘贴 .msg 或 .idl 定义".into());
        }
        let mut draft = saved.clone();
        if ros2::type_name(ch.name).is_err() {
            draft.topics.insert(ch.topic.into(), name.clone());
        }
        // Binding an unnamed channel to a directory type must keep it live.
        if saved.types.contains_key(&name) || saved.directory.get(&name) != Some(&self.source) {
            draft.types.insert(name, self.source.clone());
        }
        Ok(draft)
    }
    fn start(
        &mut self,
        file: &neolog_core::LogDoc,
        mut draft: Definitions,
        apply: bool,
    ) -> Result<(), String> {
        self.invalidate();
        let line = self.line.ok_or("该通道没有可试解的样本")?;
        draft.file = file.path.to_string_lossy().into_owned();
        let file = file.clone();
        if apply {
            self.pending = Some(draft.clone());
        }
        self.job = Some(Job::start(move |ctl| {
            versions::validate(&file, &draft, line, &ctl)
        }));
        Ok(())
    }
}

impl Library {
    pub(super) fn load() -> Self {
        Self::load_from(config::config_dir().join("ros2-messages.json"))
    }
    fn load_from(path: PathBuf) -> Self {
        let mut lib = Self {
            dirs: Directories::load(path.with_file_name("ros2-directories.json")),
            path,
            saved: Arc::default(),
            editor: None,
            load_error: None,
        };
        match std::fs::read_to_string(&lib.path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(defs) => lib.saved = Arc::new(defs),
                Err(e) => lib.load_error = Some(e.to_string()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => lib.load_error = Some(e.to_string()),
        }
        lib
    }
    pub(super) fn sync(&self, s: &Session) {
        if self.saved.types.is_empty()
            && self.saved.directory.is_empty()
            && self.saved.bindings.is_empty()
        {
            return;
        }
        self.apply(s, false);
    }
    fn apply(&self, s: &Session, force: bool) {
        for doc in s.docs() {
            if let Some(b) = doc.bag().filter(|b| force || b.definition_revision() == 0) {
                b.set_ros_definitions(self.saved.scoped(&doc.path));
            }
        }
    }
    pub(super) fn open(&mut self, s: &Session, doc: DocId, requested: Option<usize>) {
        let Some(b) = s.doc(doc).and_then(|d| d.bag()) else {
            return;
        };
        let id = requested
            .filter(|&i| b.is_cdr(i))
            .and_then(|i| b.channel_for_line(i))
            .or_else(|| b.ros_channels().map(|c| c.id).min());
        self.editor = id.and_then(|id| {
            Editor::new(doc, b, &self.saved.scoped(&s.doc(doc)?.path), id, requested)
        });
    }
    fn publish(&mut self, s: &Session, mut defs: Definitions) -> Result<(), String> {
        if let Some(e) = &self.load_error {
            return Err(format!(
                "无法读取 {}，为保留原文件已暂停写入 · {e}",
                self.path.display()
            ));
        }
        config::save_atomic(
            &self.path,
            &serde_json::to_string_pretty(&defs).map_err(|e| e.to_string())?,
        )?;
        defs.file.clear();
        self.saved = Arc::new(defs);
        if self.dirs.report.is_some() || self.dirs.job_active() {
            self.dirs.schedule(false);
        }
        self.apply(s, true);
        Ok(())
    }
    pub(super) fn reload(&mut self) {
        self.dirs.schedule(true);
    }
    pub(super) fn open_directories(&mut self) {
        self.dirs.open = true;
    }

    pub(super) fn dialog(&mut self, ctx: &egui::Context, s: &Session) -> Option<String> {
        if self.dirs.poll(ctx, &self.saved) {
            let report = self.dirs.report.as_ref().unwrap().clone();
            Arc::make_mut(&mut self.saved).directory = report.valid.clone();
            self.apply(s, true);
            if let Some(mut e) = self.editor.take() {
                if e.dirty {
                    e.invalidate();
                    e.error = Some("目录已更新，已保留草稿，请重新试解。".into());
                    self.editor = Some(e);
                } else if let Some(b) = s.doc(e.doc).and_then(|d| d.bag()) {
                    self.editor = Editor::new(
                        e.doc,
                        b,
                        &self.saved.scoped(&s.doc(e.doc)?.path),
                        e.id,
                        e.line,
                    );
                }
            }
            if self.editor.is_none() {
                self.dirs.dialog(ctx, &self.saved);
                return Some(format!(
                    "ROS 2 消息目录已更新 · {} 个类型 · {} 个问题",
                    report.valid.len(),
                    report.issues.len()
                ));
            }
        }
        self.dirs.dialog(ctx, &self.saved);
        let mut e = self.editor.take()?;
        let file = s.doc(e.doc)?;
        let b = file.bag()?;
        if b.generation() != e.generation {
            return Some("录包已更新，请重新打开消息定义".into());
        }
        let ch = b.ros_channels().find(|c| c.id == e.id)?;
        if let Some(res) = e.job.as_ref().and_then(|j| j.poll(ctx)) {
            e.job = None;
            match res.and_then(|r| r) {
                Err(err) => {
                    e.pending = None;
                    e.error = Some(err);
                }
                Ok(preview) => {
                    e.preview = Some(preview);
                    if let Some(draft) = e.pending.take() {
                        match self.publish(s, draft) {
                            Ok(()) => {
                                return Some(format!("已应用 {} · 点击节点属性查看历史", e.name))
                            }
                            Err(err) => e.error = Some(err),
                        }
                    }
                }
            }
        }
        let mut open = true;
        let mut id = e.id;
        let mut remove = false;
        let bound = self
            .saved
            .topics
            .get(ch.topic)
            .filter(|_| ros2::type_name(ch.name).is_err())
            .cloned();
        let saved_name = ros2::type_name(ch.name).ok().or_else(|| bound.clone());
        let from_dir = saved_name
            .as_ref()
            .is_some_and(|name| self.saved.directory.contains_key(name));
        let custom = saved_name
            .as_ref()
            .is_some_and(|name| self.saved.types.contains_key(name));
        egui::Window::new("ROS 2 消息定义")
            .open(&mut open)
            .default_width(590.)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("ros-channel")
                        .selected_text(format!("{} · #{}", ch.topic, ch.id))
                        .width(285.)
                        .show_ui(ui, |ui| {
                            let mut channels = b.ros_channels().collect::<Vec<_>>();
                            channels.sort_by_key(|c| (c.topic, c.id));
                            for c in channels {
                                ui.selectable_value(
                                    &mut id,
                                    c.id,
                                    format!("{} · {} · #{}", c.topic, c.name, c.id),
                                );
                            }
                        });
                    ui.weak(e.versions.label());
                    if let Some(i) = e.line {
                        ui.weak(format!("试解第 {} 行", i + 1));
                    }
                });
                if let Some(choice) = e.versions.draw(ui) {
                    let mut draft = (*self.saved).clone();
                    draft.file = file.path.to_string_lossy().into_owned();
                    let reset = choice == ros2::Choice::Auto;
                    draft.bind(&ch, e.versions.channel_only, choice);
                    if reset {
                        e.invalidate();
                        e.pending = Some(draft);
                    } else if let Err(err) = e.start(file, draft, true) {
                        e.error = Some(err);
                    }
                }
                if ros2::type_name(ch.name).is_err() {
                    if ui
                        .add(TextEdit::singleline(&mut e.name).hint_text("包名/msg/类型名"))
                        .changed()
                    {
                        e.invalidate();
                        e.dirty = true;
                        if let Ok(ty) = ros2::type_name(&e.name) {
                            if let Some(src) = self.saved.source(&ty) {
                                if e.source.is_empty() {
                                    e.source = src.to_owned();
                                }
                            }
                        }
                    }
                    if !self.saved.directory.is_empty() {
                        egui::ComboBox::from_id_salt("bind-type")
                            .selected_text("从消息目录选择类型…")
                            .show_ui(ui, |ui| {
                                for ty in self.saved.directory.keys() {
                                    if ui.selectable_label(e.name == *ty, ty).clicked() {
                                        e.invalidate();
                                        e.dirty = true;
                                        e.name = ty.clone();
                                        e.source =
                                            self.saved.source(ty).unwrap_or_default().to_owned();
                                    }
                                }
                            });
                    }
                    ui.weak("类型名缺失或不规范，按 Topic 绑定。定义在所有录包中按类型共享。");
                } else {
                    ui.label(format!("{}  ·  保存后对所有同类型消息生效", ch.name));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("消息目录…").clicked() {
                        self.dirs.open = true;
                    }
                    if ui.button("导入 .msg / .idl").clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("ROS 2", &["msg", "idl"])
                            .pick_file()
                        {
                            e.invalidate();
                            if let Err(err) = e.import(&path) {
                                e.error = Some(err);
                            }
                        }
                    }
                    if ui
                        .button("添加依赖…")
                        .on_hover_text(
                            "从 .msg 路径或 .idl 声明推断依赖名，合并为可编辑的 MSG: 定义",
                        )
                        .clicked()
                    {
                        if let Some(paths) = rfd::FileDialog::new()
                            .add_filter("ROS 2", &["msg", "idl"])
                            .pick_files()
                        {
                            e.invalidate();
                            e.dirty = true;
                            for path in paths {
                                if let Err(err) = e.append_dependency(&path) {
                                    e.error = Some(err);
                                    break;
                                }
                            }
                        }
                    }
                    if (custom || bound.is_some())
                        && ui
                            .button(if bound.is_some() {
                                "解除 Topic 绑定"
                            } else {
                                "删除本地覆盖"
                            })
                            .on_hover_text("删除后按目录、内嵌定义的顺序恢复解析")
                            .clicked()
                    {
                        remove = true;
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("ros-src")
                    .max_height((ctx.screen_rect().height() * 0.35).min(320.))
                    .show(ui, |ui| {
                        if ui
                            .add(
                                TextEdit::multiline(&mut e.source)
                                    .code_editor()
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(10)
                                    .hint_text(
                                        "粘贴 .msg 或 .idl 定义，例如\nfloat64 speed\nbool enabled",
                                    ),
                            )
                            .changed()
                        {
                            e.invalidate();
                            e.dirty = true;
                        }
                    });
                if from_dir && !custom && e.dirty {
                    ui.weak("保存修改会创建手动覆盖。可删除覆盖以恢复目录自动更新。");
                }
                ui.horizontal_wrapped(|ui| {
                    for (apply, title) in [(false, "试解当前消息"), (true, "验证并保存")]
                    {
                        if ui
                            .add_enabled(e.job.is_none(), egui::Button::new(title))
                            .clicked()
                        {
                            let result = e.draft(&self.saved, &ch).and_then(|mut defs| {
                                defs.file = file.path.to_string_lossy().into_owned();
                                if defs.choice(&ch) != &ros2::Choice::Auto
                                    && defs.types.contains_key(&ros2::type_name(&e.name)?)
                                {
                                    defs.bind(&ch, true, ros2::Choice::Manual);
                                }
                                e.start(file, defs, apply)
                            });
                            if let Err(err) = result {
                                e.error = Some(err);
                            }
                        }
                    }
                    if e.job.is_some() {
                        ui.spinner();
                        ctx.request_repaint();
                    }
                });
                if let Some(err) = &e.error {
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                if let Some(values) = &e.preview {
                    ui.strong("试解成功 · 最多预览 32 个属性");
                    egui::ScrollArea::vertical()
                        .id_salt("ros-preview")
                        .max_height(135.)
                        .show(ui, |ui| {
                            for (key, value) in values {
                                ui.monospace(format!("{key} = {value}"));
                            }
                        });
                }
            });
        if e.job.is_none() {
            if let Some(draft) = e.pending.take() {
                match self.publish(s, draft) {
                    Ok(()) => return Some("已解除消息版本绑定".into()),
                    Err(err) => e.error = Some(err),
                }
            }
        }
        if remove {
            let mut next = (*self.saved).clone();
            if bound.is_some() {
                next.topics.remove(ch.topic);
            } else if let Some(name) = saved_name {
                next.types.remove(&name);
                next.file = file.path.to_string_lossy().into_owned();
                if next.choice(&ch) == &ros2::Choice::Manual {
                    next.bind(&ch, true, ros2::Choice::Auto);
                }
            }
            match self.publish(s, next) {
                Ok(()) => return Some("已恢复默认解析".into()),
                Err(err) => e.error = Some(err),
            }
        }
        if open {
            self.editor = if id == e.id {
                Some(e)
            } else {
                Editor::new(e.doc, b, &self.saved.scoped(&file.path), id, None)
            };
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ros2_import_preview_save_reload_and_reject_bad_draft() {
        let s = crate::test_bag::ros2("edit-ros", false);
        let file = s.doc(0).unwrap();
        let bag = file.bag().unwrap();
        let base = std::env::temp_dir().join(format!(
            "neo-msg-{}-{}",
            std::process::id(),
            bag.generation()
        ));
        let folder = base.join("demo/msg");
        std::fs::create_dir_all(&folder).unwrap();
        let main = folder.join("Status.msg");
        let dep = folder.join("Drive.msg");
        std::fs::write(&main, "Drive drive\nbool enabled").unwrap();
        std::fs::write(&dep, "float64 speed").unwrap();
        let path = base.join("ros2-messages.json");
        let mut lib = Library::load_from(path.clone());
        lib.open(&s, 0, Some(2));
        let editor = lib.editor.as_mut().unwrap();
        assert_eq!(editor.line, Some(2));
        editor.name = type_from_path(&main, None).unwrap();
        editor.source = read_msg(&main).unwrap();
        editor.append_dependency(&dep).unwrap();
        let ch = bag.ros_channels().next().unwrap();
        let defs = editor.draft(&lib.saved, &ch).unwrap();
        editor.start(file, defs, true).unwrap();
        let ctx = egui::Context::default();
        let poll = |lib: &mut Library| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while lib.editor.as_ref().is_some_and(|e| e.job.is_some()) {
                assert!(Instant::now() < deadline);
                let _ = ctx.run(Default::default(), |ctx| {
                    lib.dialog(ctx, &s);
                });
            }
        };
        poll(&mut lib);
        assert!(lib.editor.is_none());
        assert_eq!(bag.attributes(2).unwrap()["drive.speed"], 18.25);
        let saved = std::fs::read(&path).unwrap();
        let mut restored = Library::load_from(path.clone());
        let reopened = crate::test_bag::ros2("restart-ros", false);
        restored.sync(&reopened);
        assert_eq!(
            reopened
                .doc(0)
                .unwrap()
                .bag()
                .unwrap()
                .attributes(1)
                .unwrap()["drive.speed"],
            13.
        );
        restored.open(&s, 0, Some(0));
        let e = restored.editor.as_mut().unwrap();
        e.source = "int16 wrong".into();
        e.start(file, e.draft(&restored.saved, &ch).unwrap(), true)
            .unwrap();
        poll(&mut restored);
        assert!(restored.editor.unwrap().error.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert_eq!(bag.attributes(0).unwrap()["drive.speed"], 12.5);
        for f in [main, dep, path] {
            std::fs::remove_file(f).unwrap();
        }
        for d in [folder, base.join("demo"), base] {
            std::fs::remove_dir(d).unwrap();
        }
    }
}
#[cfg(test)]
mod directory_tests;
