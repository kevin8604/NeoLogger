use super::*;
use cases::Tool;
#[derive(Default)]
pub(super) struct Chrome {
    pub recent: Vec<PathBuf>,
    pub commands: Vec<String>,
    pub palette: Option<Palette>,
    pub notices: std::collections::VecDeque<String>,
    pub last: String,
    pub quick: Option<super::quick::Popup>,
}
#[derive(Default)]
pub(super) struct Palette {
    files: bool,
    query: String,
    choice: usize,
    focused: bool,
}
impl NeoLogApp {
    pub(super) fn resume_tail(&mut self) {
        self.monitor.stopped = None;
        self.tail = Default::default();
        self.selection = None;
        self.pending_scroll = Some(log_view::Scroll::End);
        self.status = "已恢复自动滚动".into();
    }
    pub(super) fn toolbar_actions(&mut self, ui: &mut Ui, compact: bool) {
        ui.spacing_mut().button_padding.x = 4.;
        ui.menu_button("＋", |ui| {
            if menu_item(ui, theme::ICON_OPEN_FILE, "打开文件…", Some("Ctrl+O"), true) {
                self.open_requested = true;
            }
            if menu_item(
                ui,
                theme::ICON_OPEN_DIR,
                "打开目录…",
                Some("Ctrl+Shift+O"),
                true,
            ) {
                self.pick_dir();
            }
            if menu_item(
                ui,
                theme::ICON_RELOAD,
                "恢复关闭的标签",
                Some("Ctrl+Alt+T"),
                !self.tabs.closed.is_empty(),
            ) {
                self.reopen_closed();
            }
            if !self.chrome.recent.is_empty() {
                ui.separator();
                ui.weak("最近打开");
                let mut open = None;
                for p in &self.chrome.recent {
                    if ui
                        .button(truncate_chars(
                            &p.file_name().unwrap_or_default().to_string_lossy(),
                            45,
                        ))
                        .on_hover_text(p.display().to_string())
                        .clicked()
                    {
                        open = Some(p.clone());
                        ui.close_menu();
                    }
                }
                if let Some(p) = open {
                    self.open_paths(vec![p]);
                }
                if ui.small_button("清空记录").clicked() {
                    self.chrome.recent.clear();
                    self.save_user_state();
                    ui.close_menu();
                }
            }
        })
        .response
        .on_hover_text("打开文件、目录或最近使用的日志");
        let label = |icon: char, name: &str| {
            if compact {
                icon.to_string()
            } else {
                theme::marked(icon, name)
            }
        };
        if !self.active.is_empty() {
            ui.menu_button(label(theme::ICON_FIND, "查找"), |ui| {
                if menu_item(ui, theme::ICON_FIND, "当前视图查找", Some("Ctrl+F"), true) {
                    self.open_find();
                }
                if menu_item(
                    ui,
                    theme::ICON_GLOBAL,
                    "全局搜索",
                    Some("Ctrl+Shift+F"),
                    true,
                ) {
                    self.open_global_search();
                }
                if menu_item(ui, theme::ICON_FILTER, "过滤", Some("Ctrl+L"), true) {
                    self.focus_filter();
                }
            })
            .response
            .on_hover_text("查找 / 全局搜索");
            let modes = [
                (Reading::Plain, theme::ICON_PLAIN, "原文"),
                (Reading::Wrap, theme::ICON_WRAP, "换行"),
                (Reading::Fold, theme::ICON_FOLD, "折叠"),
                (Reading::Columns, theme::ICON_COLUMNS, "分列"),
            ];
            let (_, icon, name) = modes
                .iter()
                .find(|x| x.0 == self.reading())
                .copied()
                .unwrap();
            ui.menu_button(label(icon, name), |ui| {
                for (m, i, t) in modes {
                    if ui
                        .selectable_label(self.reading() == m, theme::marked(i, t))
                        .clicked()
                    {
                        self.set_reading(m);
                        ui.close_menu();
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("−").clicked() {
                        self.zoom_font(-1.);
                    }
                    if ui
                        .button(format!("字号 {:.0}", self.font_size))
                        .on_hover_text("恢复默认")
                        .clicked()
                    {
                        self.reset_zoom();
                    }
                    if ui.button("＋").clicked() {
                        self.zoom_font(1.);
                    }
                });
                ui.menu_button("阅读密度", |ui| self.density_menu(ui));
                ui.checkbox(&mut self.read_prefs.line_numbers, "显示行号");
                ui.checkbox(&mut self.read_prefs.delta, "显示相邻行时间差");
                ui.checkbox(&mut self.read_prefs.ruler, "行概览");
                ui.checkbox(&mut self.read_prefs.quick_actions, "选区快捷操作");
            })
            .response
            .on_hover_text("阅读模式、字号和行号");
            let paused = self.follow && self.tail.paused;
            let text = if paused {
                "恢复"
            } else if self.follow {
                "实时"
            } else {
                "跟随"
            };
            if ui
                .add(egui::Button::new(label(theme::ICON_FOLLOW, text)).selected(self.follow))
                .on_hover_text(if paused {
                    "恢复自动滚动 · End"
                } else if self.follow {
                    "停止接收新日志"
                } else {
                    "开始跟随文件更新"
                })
                .clicked()
            {
                if paused {
                    self.resume_tail()
                } else {
                    self.set_follow(!self.follow)
                }
            }
        }
        ui.menu_button("⋯", |ui| {
            if ui.button("命令面板    Ctrl+Shift+P").clicked() {
                self.launch_palette(false);
                ui.close_menu();
            }
            ui.menu_button("工作区布局", |ui| self.layout_menu(ui));
            if ui.button("切换视图    Ctrl+P").clicked() {
                self.launch_palette(true);
                ui.close_menu();
            }
            if !self.active.is_empty() {
                ui.separator();
                ui.menu_button("当前视图", |ui| self.tree_menu(ui));
                ui.menu_button("故障分析", |ui| self.case_menu(ui));
                if ui.button("导出当前视图…").clicked() {
                    self.export_open = true;
                    ui.close_menu();
                }
                if self.follow && ui.button("停止跟随").clicked() {
                    self.set_follow(false);
                    ui.close_menu();
                }
            }
        })
        .response
        .on_hover_text("命令面板和当前视图操作");
    }

    pub(super) fn launch_palette(&mut self, files: bool) {
        self.chrome.palette = Some(Palette {
            files,
            ..Default::default()
        });
        self.chrome.quick = None;
    }
    pub(super) fn palette_keys(&mut self, ctx: &egui::Context) -> bool {
        let commands = ctx.input_mut(|i| i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::P));
        if commands || ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::P)) {
            ctx.memory_mut(|m| m.close_popup());
            self.launch_palette(!commands);
        }
        if self.chrome.palette.is_none() {
            return false;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.chrome.palette = None;
        }
        true
    }
    pub(super) fn palette_ui(&mut self, ctx: &egui::Context) {
        let Some(mut p) = self.chrome.palette.take() else {
            return;
        };
        let first = !p.focused;
        let mut chosen = None;
        let mut close = false;
        let direction = ctx.input_mut(|i| {
            i.consume_key(Modifiers::NONE, Key::ArrowDown) as i32
                - i.consume_key(Modifiers::NONE, Key::ArrowUp) as i32
        });
        let enter = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let area = egui::Area::new("command-palette".into())
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_TOP, egui::vec2(0., 36.))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width((ctx.screen_rect().width() - 50.).clamp(160., 560.));
                    ui.horizontal(|ui| {
                        let old = p.files;
                        ui.selectable_value(&mut p.files, false, "命令");
                        ui.selectable_value(&mut p.files, true, "文件与视图");
                        if old != p.files {
                            p.choice = 0;
                            p.focused = false;
                        }
                        ui.weak("↑ ↓ 选择    Enter 执行    Esc 关闭");
                        if ui.small_button("×").clicked() {
                            close = true;
                        }
                    });
                    let r = ui.add(
                        TextEdit::singleline(&mut p.query)
                            .hint_text("搜索名称或英文关键词…")
                            .desired_width(f32::INFINITY),
                    );
                    if !p.focused {
                        r.request_focus();
                        p.focused = true;
                    }
                    let mut items = self.matches_for(&p);
                    items.sort_by_key(|e| e.rank);
                    if r.changed() {
                        p.choice = 0;
                    }
                    if items.is_empty() {
                        ui.weak("没有匹配项");
                        return;
                    }
                    p.choice =
                        (p.choice as i32 + direction).rem_euclid(items.len() as i32) as usize;
                    egui::ScrollArea::vertical()
                        .max_height((ctx.screen_rect().height() - 190.).clamp(90., 350.))
                        .show(ui, |ui| {
                            for (idx, item) in items.iter().enumerate() {
                                let selected = idx == p.choice;
                                let msg = item.reason.unwrap_or(item.hint);
                                let button = egui::Button::new(&item.name)
                                    .shortcut_text(msg)
                                    .selected(selected)
                                    .frame(selected)
                                    .truncate();
                                let resp = ui
                                    .add_enabled_ui(item.reason.is_none(), |ui| {
                                        ui.add_sized([ui.available_width(), 25.], button)
                                    })
                                    .inner;
                                if selected && (first || r.changed() || direction != 0) {
                                    resp.scroll_to_me(None);
                                }
                                if item.reason.is_none() && (resp.clicked() || (enter && selected))
                                {
                                    chosen = Some((item.run, item.name.clone()));
                                }
                            }
                        });
                });
            });
        if let Some((run, name)) = chosen {
            if self.focus_reading && name != "专注阅读" {
                self.toggle_focus_reading();
            }
            match run {
                Run::View(v) => self.set_active_path(self.session.view_path(v)),
                Run::Command(f) => {
                    self.chrome.commands.retain(|s| s != &name);
                    self.chrome.commands.insert(0, name);
                    self.chrome.commands.truncate(12);
                    f(self);
                }
            }
        } else if !(close || (!first && area.response.clicked_elsewhere())) {
            self.chrome.palette = Some(p);
        }
    }
}
#[derive(Clone, Copy)]
enum Run {
    Command(fn(&mut NeoLogApp)),
    View(ViewId),
}
struct Entry {
    name: String,
    hint: &'static str,
    reason: Option<&'static str>,
    run: Run,
    rank: i32,
}
fn fuzzy(needle: &str, haystack: &str) -> Option<i32> {
    let h = haystack.to_lowercase();
    let q = needle.trim().to_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    if h.starts_with(&q) {
        return Some(-100);
    }
    if h.contains(&q) {
        return Some(-60);
    }
    let mut chars = h.chars();
    let mut cost = 0;
    for c in q.chars().filter(|c| !c.is_whitespace()) {
        cost += chars.position(|x| x == c)? as i32;
    }
    Some(cost)
}
impl NeoLogApp {
    fn matches_for(&self, p: &Palette) -> Vec<Entry> {
        let mut out = vec![];
        if p.files {
            for n in self.session.views() {
                let path = self
                    .session
                    .view_path(n.id)
                    .iter()
                    .filter_map(|&id| self.session.view(id).map(|v| v.title.as_str()))
                    .collect::<Vec<_>>()
                    .join(" › ");
                let file = if let Base::Doc(d) = n.base {
                    self.session
                        .doc(d)
                        .map(|d| d.path.display().to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                if let Some(rank) = fuzzy(&p.query, &format!("{path} {} {file}", n.query)) {
                    out.push(Entry {
                        name: format!("{path}   ·  {} 行", self.session.visible_len(n.id)),
                        hint: if n.parent.is_none() {
                            "文件 / 根视图"
                        } else {
                            "子视图"
                        },
                        reason: None,
                        run: Run::View(n.id),
                        rank,
                    });
                }
            }
            return out;
        }
        let log = self.active.is_empty().then_some("请先打开日志");
        let selected = self.focused_line().is_none().then_some("请先选择事件");
        let bag = self.active_bag().is_none().then_some("请切换到 MCAP 文件");
        let mut cmd = |name: &'static str,
                       en: &str,
                       key: &'static str,
                       why: Option<&'static str>,
                       boost: bool,
                       run: fn(&mut NeoLogApp)| {
            if let Some(mut rank) = fuzzy(&p.query, &format!("{name} {en} {key}")) {
                let recent = self.chrome.commands.iter().position(|s| s == name);
                rank += if why.is_some() {
                    150
                } else if let Some(i) = recent {
                    i as i32 - 30
                } else if boost {
                    -10
                } else {
                    0
                };
                out.push(Entry {
                    name: name.into(),
                    hint: key,
                    reason: why,
                    run: Run::Command(run),
                    rank,
                });
            }
        };
        cmd("打开文件", "open file", "Ctrl+O", None, false, |a| {
            a.open_requested = true
        });
        cmd(
            "打开目录",
            "open folder directory",
            "Ctrl+Shift+O",
            None,
            false,
            Self::pick_dir,
        );
        cmd(
            "恢复关闭的标签",
            "reopen closed tab",
            "Ctrl+Alt+T",
            self.tabs.closed.is_empty().then_some("没有关闭的标签"),
            false,
            Self::reopen_closed,
        );
        cmd("工作区管理", "workspace", "", None, false, |a| {
            a.spaces.open = true
        });
        cmd("重新加载", "reload", "F5", log, false, Self::reload_all);
        cmd("查找", "find", "Ctrl+F", log, false, Self::open_find);
        cmd(
            "全局搜索",
            "global search",
            "Ctrl+Shift+F",
            log,
            false,
            Self::open_global_search,
        );
        cmd(
            "过滤条件",
            "filter query",
            "Ctrl+L",
            log,
            bag.is_some(),
            Self::focus_filter,
        );
        cmd("查询预设", "preset", "", log, false, |a| {
            a.preset_open = true
        });
        cmd("过滤语法", "syntax", "", None, false, |a| {
            a.filter_help = true
        });
        cmd(
            "跳转",
            "goto line time",
            "Ctrl+G",
            log,
            false,
            Self::open_goto,
        );
        cmd(
            "选区高亮",
            "highlight selection",
            "Ctrl+H",
            self.selection
                .filter(|s| !s.is_empty())
                .is_none()
                .then_some("请先选中文字"),
            true,
            Self::highlight_selection,
        );
        cmd(
            "切换书签",
            "toggle bookmark",
            "Ctrl+F2",
            selected,
            false,
            Self::toggle_selected_bookmark,
        );
        cmd("下一书签", "next bookmark", "F2", log, false, |a| {
            a.step_mark(true, true)
        });
        cmd(
            "上一书签",
            "previous bookmark",
            "Shift+F2",
            log,
            false,
            |a| a.step_mark(true, false),
        );
        cmd("查看全部书签", "bookmarks", "", log, false, |a| {
            a.workspace_page = true;
            a.tool_page = 3;
            a.set_sidebar(true);
        });
        cmd(
            "仅书签视图",
            "bookmark filter",
            "",
            log,
            false,
            Self::fork_bookmarks,
        );
        cmd(
            "重命名与备注",
            "rename tab",
            "Alt+F2",
            log,
            false,
            Self::rename_active,
        );
        cmd("原文模式", "plain", "", log, false, |a| {
            a.set_reading(Reading::Plain)
        });
        cmd("自动换行", "wrap", "", log, false, |a| {
            a.set_reading(Reading::Wrap)
        });
        cmd("重复折叠", "fold", "", log, false, |a| {
            a.set_reading(Reading::Fold)
        });
        cmd("分列显示", "columns", "", log, false, |a| {
            a.set_reading(Reading::Columns)
        });
        cmd(
            "固定到右侧对照",
            "split compare",
            "",
            log,
            false,
            |a| {
                if let Some(&v) = a.active.last() {
                    a.place_side(v)
                }
            },
        );
        cmd(
            "专注阅读",
            "focus",
            "F11",
            None,
            false,
            Self::toggle_focus_reading,
        );
        cmd("侧栏", "sidebar", "F9", None, false, Self::toggle_sidebar);
        cmd("原文预览", "peek", "Alt+Enter", selected, true, |a| {
            a.tools.peek = a.focused_line()
        });
        cmd("事件详情", "details", "F8", log, false, |a| {
            a.details.open = !a.details.open
        });
        cmd(
            "分析工作台",
            "workbench",
            "F7",
            log,
            false,
            Self::toggle_analysis,
        );
        cmd("时间导航", "timeline", "F6", log, false, |a| {
            a.timeline.open = !a.timeline.open
        });
        cmd("时间校准", "clock offset", "", log, false, |a| {
            a.open_clock(None)
        });
        cmd("切换实时跟随", "follow tail", "", log, false, |a| {
            a.set_follow(!a.follow)
        });
        cmd("实时监控", "monitor", "", log, self.follow, |a| {
            a.monitor.open = true
        });
        cmd(
            "模板分析",
            "patterns templates",
            "Ctrl+Shift+T",
            log,
            false,
            Self::open_patterns,
        );
        cmd(
            "提取故障时段",
            "incident window",
            "Ctrl+Shift+I",
            selected,
            true,
            |a| a.case_open(Tool::Window, a.focused_line()),
        );
        cmd(
            "分析调用链",
            "trace request chain",
            "Ctrl+Shift+J",
            selected,
            true,
            |a| a.case_open(Tool::Trace, a.focused_line()),
        );
        cmd("模板对比", "compare templates", "", log, false, |a| {
            a.case_open(Tool::Compare, None)
        });
        cmd("组合异常规则", "rules alerts", "", log, false, |a| {
            a.case_open(Tool::Rules, None)
        });
        cmd(
            "MCAP 联动",
            "link mcap",
            "Ctrl+Shift+M",
            selected.or_else(|| {
                (!self.session.docs().iter().any(|d| d.bag().is_some()))
                    .then_some("请打开 MCAP 录包")
            }),
            true,
            |a| a.show_link(a.focused_line()),
        );
        cmd("MCAP 健康摘要", "health", "", bag, true, |a| {
            a.mcap_health_doc = a.active_bag()
        });
        cmd("MCAP 主题与节点", "topic node", "", bag, true, |a| {
            if let Some(d) = a.active_bag() {
                a.show_topics(d)
            }
        });
        cmd(
            "导出当前视图",
            "export csv json",
            "",
            log,
            false,
            |a| a.export_open = true,
        );
        cmd(
            "导出排障报告",
            "report html",
            "",
            log,
            false,
            Self::export_case_report,
        );
        cmd("保存会话", "save session", "Ctrl+S", None, false, |a| {
            a.save_session(false)
        });
        cmd(
            "快捷键与提示",
            "help shortcuts",
            "F1",
            None,
            false,
            |a| a.help_open = true,
        );
        out
    }
}
impl NeoLogApp {
    pub(super) fn relocate_button(&mut self, ui: &mut Ui, d: DocId) {
        if ui.button("重新定位文件…").clicked() {
            if let Some(path) = rfd::FileDialog::new().pick_file() {
                self.start_edit(Edit::Relocate(d, path));
            }
        }
    }
    pub(super) fn status_controls(&mut self, ui: &mut Ui) {
        ui.spacing_mut().button_padding = egui::vec2(3., 1.);
        ui.spacing_mut().item_spacing.x = 4.;
        if self.status != self.chrome.last {
            self.chrome.last = self.status.clone();
            if !self.status.is_empty() {
                self.chrome.notices.push_front(format!(
                    "{}  {}",
                    chrono::Local::now().format("%H:%M:%S"),
                    self.status
                ));
                self.chrome.notices.truncate(60);
            }
        }
        let lr = if self.details.side && self.side_view.is_some() {
            self.side_selected
        } else {
            self.selected
        };
        let doc = lr.map(|l| l.doc).or_else(|| {
            self.active
                .last()
                .and_then(|&v| self.session.view_docs(v).first().copied())
        });
        let d = doc.and_then(|id| self.session.doc(id));
        let missing = d.is_some_and(|d| d.missing);
        let live = self.follow
            && d.is_some_and(|d| {
                !d.ephemeral && d.archive_member.is_none() && !self.monitor.ignored.contains(&d.id)
            });
        let (label, tint) = if missing {
            ("⚠ 文件不可用".into(), theme::ink(Severity::Error.color()))
        } else if live && self.tail.paused {
            (
                format!("Ⅱ 暂停滚动 +{}", self.tail.added),
                theme::ink(Severity::Warn.color()),
            )
        } else if live {
            ("● 实时".into(), theme::p().ok)
        } else {
            ("静态".into(), theme::p().dim)
        };
        let mut resume = false;
        ui.menu_button(RichText::new(label).size(11.).color(tint), |ui| {
            if self.follow {
                if self.tail.paused
                    && ui
                        .button(format!(
                            "继续滚动 · 新增 {} 行 / {} 错误",
                            self.tail.added, self.tail.errors
                        ))
                        .clicked()
                {
                    resume = true;
                    ui.close_menu();
                }
                self.monitor_status(ui);
                if ui.button("停止跟随").clicked() {
                    self.set_follow(false);
                    ui.close_menu();
                }
            } else if ui.button("开启跟随").clicked() {
                self.set_follow(true);
                ui.close_menu();
            }
            if ui.button("重新加载 · F5").clicked() {
                self.reload_all();
                ui.close_menu();
            }
        })
        .response
        .on_hover_text("接收状态、滚动、监控和快照");
        if resume {
            self.resume_tail();
        }
        let pending = self.pending_tasks();
        let busy = self.task_status();
        let loading = self.loader.status();
        let caption = busy.as_ref().or(loading.as_ref()).unwrap_or(&self.status);
        let urgent =
            caption.contains("失败") || caption.contains("错误") || self.filter_error.is_some();
        let max = if ui.available_width() > 920. {
            25
        } else if ui.available_width() > 630. {
            14
        } else {
            7
        };
        if !pending.is_empty() {
            ui.spinner();
        }
        let summary = if caption.is_empty() {
            "通知".into()
        } else {
            truncate_chars(caption, max)
        };
        ui.menu_button(
            RichText::new(summary).size(11.).color(if urgent {
                theme::ink(Severity::Error.color())
            } else {
                theme::p().dim
            }),
            |ui| {
                ui.set_width(355.);
                ui.strong("后台任务");
                if let Some(progress) = self.loader.fraction() {
                    ui.add(egui::ProgressBar::new(progress).show_percentage());
                }
                if !self.status.is_empty() && ui.small_button("复制诊断信息").clicked() {
                    ui.ctx().copy_text(self.status.clone());
                }
                if pending.is_empty() {
                    ui.weak("没有进行中的任务");
                }
                for task in pending {
                    ui.label(task);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong("通知历史");
                    if ui.small_button("清空").clicked() {
                        self.chrome.notices.clear();
                    }
                });
                egui::ScrollArea::vertical()
                    .max_height(250.)
                    .show(ui, |ui| {
                        for msg in &self.chrome.notices {
                            ui.label(msg);
                        }
                    });
            },
        )
        .response
        .on_hover_text(format!("{caption}\n点击查看任务与通知"));
        if busy.is_some() && ui.small_button("取消").clicked() {
            self.cancel_task();
        }
        if loading.is_some() && ui.small_button("取消加载").clicked() {
            self.loader.cancel();
        }
        self.case_status(ui);
        if ui.available_width() > 500. {
            self.measure_status(ui);
        }
        if let Some(d) = doc.and_then(|id| self.session.doc(id)) {
            let id = d.id;
            let path = d.path.display().to_string();
            let name = d.short_name().to_string();
            let encoding = d.encoding;
            let clocks = lr.and_then(|l| {
                d.bag().filter(|_| (l.line as usize) < d.len()).map(|b| {
                    let i = l.line as usize;
                    let log = b.clock_time(i, neolog_core::McapClock::LogTime);
                    let header = b.clock_time(i, neolog_core::McapClock::HeaderStamp);
                    format!(
                        "录制 {} · 消息（缺失用录制） {} · 偏差 {:+.3} ms",
                        format_ts(log),
                        format_ts(header),
                        header.saturating_sub(log) as f64 / 1e6
                    )
                })
            });
            let offset = d.offset_ns;
            let zone = d.zone_minutes;
            let bytes = d
                .bag()
                .map_or_else(|| d.indexed_bytes(), |b| b.health().file_bytes);
            let can_change = !d.ephemeral && !missing && d.bag().is_none();
            let is_bag = d.bag().is_some();
            if ui.available_width() > 190. {
                ui.menu_button(RichText::new(truncate_chars(&name, 18)).size(11.), |ui| {
                    ui.set_max_width(420.);
                    ui.label(&path);
                    if let Some(c) = &clocks {
                        ui.label(c);
                    }
                    ui.label(format!(
                        "{} · {} 行 · {}",
                        d.plugin_id,
                        d.len(),
                        format_bytes(bytes)
                    ));
                    ui.label(format!(
                        "时钟校正 {:+.3} ms · 时区偏移 {zone} 分钟",
                        offset as f64 / 1e6
                    ));
                    if ui.button("复制路径").clicked() {
                        ui.ctx().copy_text(path.clone());
                        ui.close_menu();
                    }
                });
            }
            if let Some(l) = lr {
                if ui
                    .small_button(format!("#{}", l.line + 1))
                    .on_hover_text("跳转 · Ctrl+G")
                    .clicked()
                {
                    self.open_goto();
                }
                if let Some(t) = self
                    .session
                    .line_time(l)
                    .filter(|_| ui.available_width() > 325.)
                {
                    let suffix = if offset != 0 || zone != 0 {
                        format!(" {:+.1}ms", offset as f64 / 1e6)
                    } else {
                        String::new()
                    };
                    if ui
                        .small_button(format!("{}{suffix}", format_ts(t)))
                        .on_hover_text("校准时间 · 点击调整")
                        .clicked()
                    {
                        self.open_clock(Some(id));
                    }
                }
            }
            if ui.available_width() > 270. {
                if can_change {
                    ui.menu_button(encoding.label(), |ui| {
                        for choice in [TextEncoding::Utf8, TextEncoding::Gb18030] {
                            if ui
                                .selectable_label(choice == encoding, choice.label())
                                .on_hover_ui(|ui| {
                                    if let Ok(file) = std::fs::File::open(&path) {
                                        let mut sample = vec![];
                                        if file.take(1024).read_to_end(&mut sample).is_ok() {
                                            let decoded = match choice {
                                                TextEncoding::Utf8 => {
                                                    String::from_utf8_lossy(&sample)
                                                }
                                                TextEncoding::Gb18030 => {
                                                    encoding_rs::GB18030.decode(&sample).0
                                                }
                                            };
                                            ui.set_max_width(480.);
                                            ui.monospace(truncate_chars(&decoded, 400));
                                        }
                                    }
                                })
                                .clicked()
                            {
                                self.start_edit(Edit::Encoding(id, choice));
                                ui.close_menu();
                            }
                        }
                    });
                } else if is_bag {
                    ui.small("MCAP");
                }
                ui.small(format_bytes(bytes));
            }
            if let Some(&v) = self.active.last().filter(|_| ui.available_width() > 245.) {
                let n = self.session.visible_len(v);
                let label = if self.session.view(v).is_some_and(|n| !n.query.is_empty()) {
                    theme::marked(theme::ICON_FILTER, &format!("{n} 行"))
                } else {
                    format!("{n} 行")
                };
                if ui
                    .small_button(label)
                    .on_hover_text("编辑过滤条件")
                    .clicked()
                {
                    self.focus_filter();
                }
            }
        }
    }
}
