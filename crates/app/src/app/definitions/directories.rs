use super::scan::{self, Changes, Report};
use super::*;
use notify::{EventKind, RecursiveMode, Watcher};
use std::sync::Mutex;

#[derive(Default)]
struct Pending {
    at: Option<Instant>,
    changes: Changes,
}
impl Pending {
    fn event(&mut self, event: notify::Result<notify::Event>) {
        if let Ok(event) = event {
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            if event.need_rescan() || event.paths.is_empty() {
                self.changes.full = true;
            } else {
                let mut relevant = false;
                for path in event.paths {
                    if scan::is_definition(&path) || path.ends_with("package.xml") {
                        relevant = true;
                        if self.changes.paths.len() < 256 {
                            self.changes.paths.insert(path);
                        } else {
                            self.changes.full = true;
                        }
                    } else if matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(notify::event::ModifyKind::Name(_))
                    ) && !path.is_file()
                    {
                        relevant = true;
                    }
                }
                if !relevant {
                    return;
                }
            }
        } else {
            self.changes.full = true;
        }
        self.at
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
    }
}

pub(super) struct Directories {
    path: PathBuf,
    roots: Vec<PathBuf>,
    watcher: Option<notify::RecommendedWatcher>,
    pending: Arc<Mutex<Pending>>,
    next_check: Option<Instant>,
    job: Option<Job<Report>>,
    obsolete: bool,
    pub report: Option<Arc<Report>>,
    pub open: bool,
    watch_errors: Vec<String>,
    error: Option<String>,
    load_failed: bool,
    filter: String,
}
impl Directories {
    pub fn load(path: PathBuf) -> Self {
        let mut error = None;
        let roots = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                error = Some(format!("无法解析 {} · {e}", path.display()));
                vec![]
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => {
                error = Some(e.to_string());
                vec![]
            }
        };
        let mut dirs = Self {
            path,
            roots,
            watcher: None,
            pending: Arc::default(),
            next_check: None,
            job: None,
            obsolete: false,
            report: None,
            open: false,
            watch_errors: vec![],
            load_failed: error.is_some(),
            error,
            filter: String::new(),
        };
        if !dirs.roots.is_empty() {
            dirs.schedule(false);
        }
        dirs
    }
    #[cfg(test)]
    pub fn simulate_missed_notification(&mut self) {
        self.watcher = None;
        self.next_check = Some(Instant::now());
        self.pending = Arc::default();
    }
    pub fn job_active(&self) -> bool {
        self.job.is_some()
    }
    pub fn schedule(&mut self, force: bool) {
        self.obsolete = self.job.is_some();
        let mut p = self.pending.lock().unwrap();
        p.at = Some(Instant::now());
        p.changes.full |= force;
        p.changes.revalidate = true;
    }
    pub fn configure(&mut self, roots: Vec<PathBuf>) -> Result<(), String> {
        if self.load_failed {
            return Err("请修复目录配置文件后重启，原文件已保留".into());
        }
        if roots == self.roots {
            return Ok(());
        }
        config::save_atomic(
            &self.path,
            &serde_json::to_string_pretty(&roots).map_err(|e| e.to_string())?,
        )?;
        self.roots = roots;
        self.watcher = None;
        self.watch_errors.clear();
        self.next_check = None;
        self.schedule(false);
        Ok(())
    }
    fn watch(&mut self, ctx: &egui::Context) {
        self.watch_errors.clear();
        let pending = self.pending.clone();
        let ctx = ctx.clone();
        match notify::recommended_watcher(move |event| {
            let repaint = {
                let mut p = pending.lock().unwrap();
                p.event(event);
                p.at.is_some()
            };
            if repaint {
                ctx.request_repaint_after(Duration::from_millis(260));
            }
        }) {
            Ok(mut watcher) => {
                for root in &self.roots {
                    if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
                        self.watch_errors
                            .push(format!("{} · {e}，定时重试", root.display()));
                    }
                }
                self.watcher = Some(watcher);
            }
            Err(e) => self
                .watch_errors
                .push(format!("通知不可用 · {e}，定时重试")),
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context, defs: &Arc<Definitions>) -> bool {
        let mut updated = false;
        if let Some(done) = self.job.as_ref().and_then(|job| job.poll(ctx)) {
            self.job = None;
            if !self.obsolete {
                match done {
                    Ok(report) => {
                        updated = !Arc::ptr_eq(&defs.directory, &report.valid)
                            && *defs.directory != *report.valid;
                        self.report = Some(Arc::new(report));
                    }
                    Err(e) => self.error = Some(e),
                }
            }
        }
        if self.job.is_some() {
            return updated;
        }
        let now = Instant::now();
        let check = self.next_check.is_some_and(|t| t <= now);
        let changes = {
            let mut p = self.pending.lock().unwrap();
            if !check && p.at.is_none_or(|t| t > now) {
                if let Some(t) = p.at.or(self.next_check) {
                    ctx.request_repaint_after(t.saturating_duration_since(now));
                }
                return updated;
            }
            std::mem::take(&mut *p).changes
        };
        if !self.roots.is_empty() {
            if self.watcher.is_none()
                || !self.watch_errors.is_empty()
                || (check && self.roots.iter().any(|p| !p.is_dir()))
            {
                self.watch(ctx);
            }
            // Recover from a missing root, coalesced events and network shares.
            self.next_check =
                Some(now + Duration::from_secs(if self.watch_errors.is_empty() { 30 } else { 3 }));
        } else {
            self.next_check = None;
        }
        let roots = self.roots.clone();
        let cache = self.path.with_file_name("ros2-directory-cache.json");
        let previous = self.report.clone();
        let manual = defs.clone();
        self.obsolete = false;
        self.job = Some(Job::start(move |ctl| {
            scan::scan(&roots, &cache, previous.as_deref(), changes, &manual, &ctl)
        }));
        ctx.request_repaint();
        updated
    }

    pub fn dialog(&mut self, ctx: &egui::Context, defs: &Definitions) {
        if !self.open {
            return;
        }
        let mut open = true;
        let mut roots = self.roots.clone();
        egui::Window::new("ROS 2 消息目录")
            .open(&mut open)
            .default_width(660.)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("导入消息目录…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            if !roots.contains(&dir) {
                                roots.push(dir);
                            }
                        }
                    }
                    if ui
                        .add_enabled(!roots.is_empty(), egui::Button::new("重新扫描"))
                        .on_hover_text("忽略文件缓存，重新读取所有 .msg 和 .idl")
                        .clicked()
                    {
                        self.schedule(true);
                    }
                    if self.job.is_some() {
                        ui.spinner();
                        ui.label("正在扫描…");
                    } else if !self.roots.is_empty() && self.watch_errors.is_empty() {
                        ui.weak("自动更新已开启");
                    }
                });
                ui.weak(
                    "按列表从上到下查找同名类型。自动模式优先手动定义、有效内嵌定义，再用目录。可在消息定义中绑定版本。",
                );
                egui::ScrollArea::vertical()
                    .id_salt("roots")
                    .max_height(112.)
                    .show(ui, |ui| {
                        for (i, dir) in self.roots.iter().enumerate() {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(i > 0, egui::Button::new("↑"))
                                    .on_hover_text("提高优先级")
                                    .clicked()
                                {
                                    roots.swap(i, i - 1);
                                }
                                if ui
                                    .small_button("移除")
                                    .on_hover_text("停止使用该目录，保留磁盘文件")
                                    .clicked()
                                {
                                    roots.remove(i);
                                }
                                ui.add(egui::Label::new(dir.display().to_string()).truncate())
                                    .on_hover_text(dir.display().to_string());
                            });
                        }
                    });
                if let Some(e) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                for e in &self.watch_errors {
                    ui.colored_label(ui.visuals().warn_fg_color, e);
                }
                ui.separator();
                let Some(r) = &self.report else {
                    ui.label("选择工作区、包或 msg 文件夹，自动查找 .msg、.idl 和跨包依赖。");
                    return;
                };
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!(
                        "{} 个可用类型 · {} 个问题",
                        r.valid.len(),
                        r.issues.len()
                    ));
                    ui.weak(format!("本次读取 {} · 缓存复用 {}", r.reads, r.reused));
                });
                if !r.issues.is_empty() {
                    egui::ScrollArea::vertical()
                        .id_salt("issues")
                        .max_height(116.)
                        .show(ui, |ui| {
                            for err in &r.issues {
                                ui.colored_label(ui.visuals().warn_fg_color, err);
                            }
                        });
                }
                ui.add(
                    TextEdit::singleline(&mut self.filter)
                        .hint_text("按包名、类型或路径筛选")
                        .desired_width(f32::INFINITY),
                );
                let needle = self.filter.trim().to_lowercase();
                let rows = r
                    .sources
                    .iter()
                    .filter(|(ty, path)| {
                        needle.is_empty()
                            || ty.to_lowercase().contains(&needle)
                            || path.to_string_lossy().to_lowercase().contains(&needle)
                    })
                    .collect::<Vec<_>>();
                egui::ScrollArea::vertical()
                    .id_salt("sources")
                    .max_height(245.)
                    .show_rows(
                        ui,
                        ui.text_style_height(&egui::TextStyle::Body),
                        rows.len(),
                        |ui, range| {
                            for &(ty, path) in &rows[range] {
                                let status = if defs.types.contains_key(ty) {
                                    "手动覆盖"
                                } else if !r.valid.contains_key(ty) {
                                    "不可用"
                                } else {
                                    "目录"
                                };
                                ui.add(
                                    egui::Label::new(format!(
                                        "{status}  ·  {ty}  ·  {}",
                                        path.display()
                                    ))
                                    .truncate(),
                                )
                                .on_hover_text(path.display().to_string());
                            }
                        },
                    );
            });
        if roots != self.roots {
            self.error = self.configure(roots).err();
            ctx.request_repaint();
        }
        self.open = open;
    }
}
