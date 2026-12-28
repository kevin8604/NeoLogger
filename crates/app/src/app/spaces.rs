use super::*;
type Loaded = (String, Session, SessionSnapshot, usize);
#[derive(Default)]
pub(super) struct Spaces {
    pub open: bool,
    pub current: String,
    name: String,
    error: String,
    pending: Option<crate::jobs::Job<Result<Loaded, String>>>,
}
fn display(n: &str) -> &str {
    if n.is_empty() {
        "默认工作区"
    } else {
        n
    }
}
impl NeoLogApp {
    fn change_space(&mut self, name: String, new: bool, copy: bool) -> Result<(), String> {
        if self.report.is_some()
            || self.editing()
            || self.loader.status().is_some()
            || self.loader.needs_start()
            || self.task_status().is_some()
        {
            return Err("正在加载或导出，请等待任务完成".into());
        }
        if new && (!config::valid_name(&name) || name == "默认工作区") {
            return Err("请使用 1–48 个中英文字、数字、空格、短横线或下划线".into());
        }
        let path = config::workspace_path(&name);
        if new && path.exists() {
            return Err("已有同名工作区".into());
        }
        let current = self.snapshot();
        if !current.docs.is_empty() || !self.spaces.current.is_empty() {
            config::save_snapshot(&config::workspace_path(&self.spaces.current), &current)?;
        }
        if new {
            let empty = Session::new(self.session.plugins().clone()).snapshot();
            config::save_snapshot(&path, if copy { &current } else { &empty })?;
        }
        let mut s = Session::new(self.session.plugins().clone());
        self.spaces.open = true;
        self.spaces.pending = Some(crate::jobs::Job::start(move |_| {
            let snapshot = match config::load_snapshot(&path)? {
                Some(snap) => snap,
                None if name.is_empty() => s.snapshot(),
                None => return Err("工作区文件已不存在".into()),
            };
            let report = s.restore(&snapshot)?;
            Ok((name, s, snapshot, report.missing))
        }));
        Ok(())
    }
    fn accept_space(&mut self, (name, s, saved, missing): Loaded) -> Result<(), String> {
        let current = self.snapshot();
        if !current.docs.is_empty() || !self.spaces.current.is_empty() {
            config::save_snapshot(&config::workspace_path(&self.spaces.current), &current)?
        }
        config::save_atomic(&config::config_dir().join("current.txt"), &name)?;
        let path = saved
            .active
            .iter()
            .rev()
            .find(|&&v| s.view(v).is_some())
            .or_else(|| s.roots().last())
            .map(|&v| s.view_path(v))
            .unwrap_or_default();
        self.save_user_state();
        let mut app = Self::with_session(s, path, self.ui_prefs(), config::load_user());
        app.spaces.current = name.clone();
        app.navigation.load(saved.positions);
        app.leaves.extend(saved.leaves);
        app.prune_leaves();
        app.record_leaf();
        app.snapshots.restored = saved.mcap_panels;
        app.cases.rules = serde_json::from_value(saved.anomaly_rules).unwrap_or_default();
        if let Some(&v) = app.active.last() {
            app.restore_position(app.navigation.position(v));
            app.workspace_page = app.active_bag().is_none()
        }
        app.arm_watch();
        app.saved_structure = app.session.structure_rev();
        app.status = format!("已切换至 {} · {} 个文件不可用", display(&name), missing);
        *self = app;
        Ok(())
    }
    pub(super) fn spaces_window(&mut self, ctx: &egui::Context) {
        if !self.spaces.open {
            self.spaces.pending = None;
            return;
        }
        if let Some(result) = self.spaces.pending.as_ref().and_then(|j| j.poll(ctx)) {
            self.spaces.pending = None;
            if let Err(e) = result.and_then(|x| x).and_then(|x| self.accept_space(x)) {
                self.spaces.error = e;
                self.spaces.open = true
            }
            return;
        }
        let mut open = true;
        let mut action = None;
        egui::Window::new("工作区管理")
            .open(&mut open)
            .default_width(400.)
            .show(ctx, |ui| {
                if self.spaces.pending.is_some() {
                    ui.spinner();
                    ui.label("正在加载工作区…");
                    if ui.button("取消切换").clicked() {
                        self.spaces.pending = None
                    }
                    return;
                }
                let current = self.spaces.current.clone();
                ui.strong(format!("当前 · {}", display(&current)));
                ui.small("自动保存文件、视图、书签、校时和异常规则。临时结果和冻结快照请先导出。");
                ui.horizontal(|ui| {
                    ui.add(
                        TextEdit::singleline(&mut self.spaces.name)
                            .hint_text("设备或项目名")
                            .desired_width(170.),
                    );
                    for (copy, label) in [(false, "新建空白"), (true, "另存并切换")] {
                        if ui.button(label).clicked() {
                            action = Some((self.spaces.name.trim().to_owned(), true, copy))
                        }
                    }
                });
                let mut names = vec![String::new()];
                if let Ok(dir) = std::fs::read_dir(config::config_dir().join("workspaces")) {
                    for item in dir.flatten() {
                        let filename = item.file_name();
                        if let Some(n) = filename
                            .to_str()
                            .and_then(|n| n.strip_prefix("ws-")?.strip_suffix(".json"))
                            .filter(|n| config::valid_name(n))
                        {
                            names.push(n.to_owned())
                        }
                    }
                }
                names.sort();
                egui::ScrollArea::vertical()
                    .max_height(220.)
                    .show(ui, |ui| {
                        for name in names {
                            if ui
                                .selectable_label(current == name, display(&name))
                                .clicked()
                                && name != current
                            {
                                action = Some((name, false, false))
                            }
                        }
                    });
                if !self.spaces.error.is_empty() {
                    ui.colored_label(egui::Color32::LIGHT_RED, &self.spaces.error);
                }
            });
        if !open {
            self.spaces.pending = None
        }
        self.spaces.open = open;
        if let Some((name, new, copy)) = action {
            self.spaces.error = self.change_space(name, new, copy).err().unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switch_between_projects_keeps_their_filters_and_annotations_separate() {
        let root = std::env::temp_dir().join(format!(
            "neolog-spaces-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        std::fs::create_dir_all(&root).unwrap();
        config::TEST_CONFIG.with(|p| *p.borrow_mut() = Some(root.clone()));
        let path = root.join("test.log");
        std::fs::write(&path, "10:00:00 ERROR one\n10:00:01 INFO two\n").unwrap();
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_path(path).unwrap();
        let v = s.create_doc_view(d).unwrap();
        let f = s.fork_view(v, "ERROR").unwrap();
        s.toggle_bookmark(LineRef::new(d, 0));
        let mut app =
            NeoLogApp::with_session(s, vec![v, f], Default::default(), Default::default());
        app.cases.rules.push(Default::default());
        assert!(app.change_space("../bad".into(), true, false).is_err());
        let switch = |app: &mut NeoLogApp, name: &str, new, copy| {
            app.change_space(name.into(), new, copy).unwrap();
            let ctx = egui::Context::default();
            let limit = Instant::now() + Duration::from_secs(10);
            while app.spaces.pending.is_some() {
                assert!(Instant::now() < limit);
                let _ = ctx.run(Default::default(), |ctx| app.spaces_window(ctx));
                std::thread::yield_now()
            }
            assert_eq!(config::active_workspace(), name, "{}", app.spaces.error);
        };
        switch(&mut app, "机器人 A", true, true);
        assert_eq!(app.session.bookmark_count(d), 1);
        app.session.toggle_bookmark(LineRef::new(d, 0));
        switch(&mut app, "机器人 B", true, false);
        assert!(app.session.roots().is_empty());
        assert!(app.cases.rules.is_empty());
        switch(&mut app, "机器人 A", false, false);
        assert_eq!(app.session.bookmark_count(d), 0);
        switch(&mut app, "", false, false);
        assert_eq!(app.session.bookmark_count(d), 1);
        assert_eq!(app.cases.rules.len(), 1);
        assert_eq!(app.active, vec![v, f]);
        drop(app);
        config::TEST_CONFIG.with(|p| *p.borrow_mut() = None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
