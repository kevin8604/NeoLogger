use super::*;
impl Panel {
    pub(super) fn desk_buttons(&mut self, ui: &mut Ui) {
        ui.toggle_value(
            &mut self.desk.searching,
            theme::marked(theme::ICON_FIND, "全局属性"),
        )
        .on_hover_text("当前录包所有节点和 Topic · 名称 / 类型 / 当前值");
        ui.toggle_value(
            &mut self.desk.watching,
            format!("监视 {}", self.desk.watches.len()),
        );
        ui.toggle_value(&mut self.desk.conditions, "条件");
        ui.toggle_value(&mut self.desk.navigation, "异常定位");
        self.visual_menu(ui);
    }
    fn open_field(&mut self, ix: &Index, field: &Field, layout: &mut Layout) {
        if ix.stream(field).is_none() {
            return;
        }
        self.select_node(&field.node);
        self.anchors = [None, None];
        self.carry = None;
        self.hold = false;
        self.mode = Mode::All;
        self.mini = false;
        self.max = false;
        self.tree_mode = true;
        self.tree_search.clear();
        self.favorites_only = false;
        self.changed_only = false;
        layout.hide_tree = false;
        for path in ancestors(&field.node) {
            self.collapsed.remove(path);
        }
        self.fields = vec![field.clone()];
        self.search = field.name.clone();
        self.focus_pages(ix);
        self.reveal = true;
        self.data.table = None;
    }
    fn watch_button(
        &mut self,
        ui: &mut Ui,
        field: &Field,
        compact: bool,
        out: &mut Outcome,
    ) -> bool {
        let pos = self.desk.watches.iter().position(|w| &w.field == field);
        let label = match (pos.is_some(), compact) {
            (true, true) => "−",
            (false, true) => "+",
            (true, false) => "移出监视",
            _ => "加入监视",
        };
        if ui
            .button(label)
            .on_hover_text(if pos.is_some() {
                "移出监视"
            } else {
                "加入监视"
            })
            .clicked()
        {
            if let Some(i) = pos {
                self.desk.watches.remove(i);
            } else {
                self.desk.watches.push(Watch {
                    field: field.clone(),
                    group: self.desk.group.clone().unwrap_or_default(),
                    ..Default::default()
                });
                self.desk.watching = true;
            }
            out.save = true;
            return true;
        }
        false
    }
    pub(super) fn field_actions(&mut self, ui: &mut Ui, c: &Cell, out: &mut Outcome) {
        if self.watch_button(ui, &c.field, false, out) {
            ui.close_menu();
        }
        self.condition_menu(ui, c);
        if ui.button("变化和异常导航").clicked() {
            self.fields = vec![c.field.clone()];
            self.mini = false;
            self.desk.navigation = true;
            ui.close_menu();
        }
    }
    pub(in crate::mcap_snapshot) fn workbench(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        ix: Arc<Index>,
        layout: &mut Layout,
        out: &mut Outcome,
    ) {
        let window = |name| {
            egui::Window::new(name)
                .id(ui.id().with(name))
                .default_width(600.)
                .constrain(true)
        };
        if self.desk.searching {
            let mut open = true;
            window("全局属性搜索")
                .open(&mut open)
                .show(ui.ctx(), |ui| self.search_ui(ui, f, &ix, layout, out));
            self.desk.searching &= open;
        }
        if !self.desk.searching {
            self.data.desk.search = Default::default();
            self.desk.focus_search = true;
        }
        if self.desk.watching {
            let mut open = true;
            window("属性监视")
                .default_pos(pos2(30., 180.))
                .open(&mut open)
                .show(ui.ctx(), |ui| self.watch_ui(ui, f, &ix, layout, out));
            self.desk.watching = open;
        } else {
            self.data.desk.watch = Default::default();
        }
        self.query_window(ui, out);
        self.navigation_window(ui, f, ix, out);
    }
    fn search_ui(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        ix: &Arc<Index>,
        layout: &mut Layout,
        out: &mut Outcome,
    ) {
        let e = ui.add(
            egui::TextEdit::singleline(&mut self.desk.search)
                .desired_width(f32::INFINITY)
                .hint_text(
                    "名称 / 节点 / Topic / 类型 / 值，可指定 name:、node:、topic:、type:、value:",
                ),
        );
        if self.desk.focus_search {
            e.request_focus();
            self.desk.focus_search = false;
        }
        let query = self.desk.search.trim().to_owned();
        if query.is_empty() {
            self.data.desk.search = Default::default();
            ui.weak("搜索所有 Topic，未对齐时只匹配名称和类型。点击结果定位并打开历史。");
            return;
        }
        let (row, align) = (self.row, self.align);
        let cache = &mut self.data.desk.search;
        let Some(result) = cache.get(ui, (row, align, query.clone()), || {
            let (doc, ix) = (f.s.doc(f.id).unwrap().clone(), ix.clone());
            Job::start(move |ctl| Results::find(&ix, doc.bag().unwrap(), row, align, &query, &ctl))
        }) else {
            cache.status(ui, "搜索中");
            return;
        };
        ui.weak(format!(
            "{} 条 · {} 未对齐 · {} 解码失败 · {}",
            result.hits.len(),
            result.missing,
            result.skipped,
            short(ix.time(f.b, row))
        ));
        if result.truncated {
            ui.colored_label(alarm(), "仅列出前 10000 条，请缩小范围");
        }
        ScrollArea::vertical().max_height(360.).show_rows(
            ui,
            24.,
            result.hits.len(),
            |ui, range| {
                for i in range {
                    let h = &result.hits[i];
                    ui.push_id(i, |ui| {
                        ui.horizontal(|ui| {
                            self.watch_button(ui, &h.field, true, out);
                            let label = format!(
                                "{}  ·  {}  /  {}    [{}]  {}",
                                h.field.node, h.field.topic, h.field.name, h.ty, h.value
                            );
                            if ui
                                .add(egui::Label::new(&label).truncate().sense(Sense::click()))
                                .on_hover_text(format!("{}\n{}", stamp(ix.time(f.b, h.row)), label))
                                .clicked()
                            {
                                self.open_field(ix, &h.field, layout);
                                if !h.aligned {
                                    self.jump(h.row);
                                }
                                self.desk.searching = false;
                            }
                        });
                    });
                }
            },
        );
    }

    fn watch_ui(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        ix: &Arc<Index>,
        layout: &mut Layout,
        out: &mut Outcome,
    ) {
        let d = &mut self.desk;
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut d.plan)
                    .desired_width(100.)
                    .hint_text("方案名"),
            );
            let name = d.plan.trim().to_owned();
            if ui
                .add_enabled(
                    !name.is_empty(),
                    egui::Button::new(if d.plans.contains_key(&name) {
                        "覆盖方案"
                    } else {
                        "保存方案"
                    }),
                )
                .clicked()
            {
                d.plans.insert(name, d.watches.clone());
                out.checkpoint = true;
                out.save = true;
            }
            ui.menu_button("载入", |ui| {
                if d.plans.is_empty() {
                    ui.weak("尚未保存方案");
                }
                for (name, items) in &d.plans {
                    if ui.button(name).clicked() {
                        d.plan = name.clone();
                        d.watches = items.clone();
                        d.group = None;
                        d.edit = None;
                        out.save = true;
                        ui.close_menu();
                    }
                }
            });
            if ui
                .add_enabled(
                    d.plans.contains_key(d.plan.trim()),
                    egui::Button::new("删除方案"),
                )
                .clicked()
            {
                d.plans.remove(d.plan.trim());
                out.checkpoint = true;
                out.save = true;
            }
            let groups = d
                .watches
                .iter()
                .map(|w| w.group.clone())
                .collect::<std::collections::BTreeSet<_>>();
            let title = |s: &str| {
                if s.is_empty() {
                    "未分组".to_owned()
                } else {
                    s.to_owned()
                }
            };
            if d.group.as_ref().is_some_and(|g| !groups.contains(g)) {
                d.group = None;
            }
            egui::ComboBox::from_id_salt("groups")
                .selected_text(d.group.as_deref().map(title).unwrap_or("全部分组".into()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut d.group, None, "全部分组");
                    for g in groups {
                        ui.selectable_value(&mut d.group, Some(g.clone()), title(&g));
                    }
                });
        });
        if let Some(w) = d
            .watches
            .iter_mut()
            .find(|w| Some(&w.field) == d.edit.as_ref())
        {
            ui.horizontal_wrapped(|ui| {
                for (k, v) in [
                    ("分组", &mut w.group),
                    ("别名", &mut w.alias),
                    ("单位", &mut w.unit),
                ] {
                    ui.label(k);
                    out.save |= ui
                        .add(egui::TextEdit::singleline(v).desired_width(80.))
                        .changed();
                }
                let mut fixed = w.precision.is_some();
                if ui.checkbox(&mut fixed, "小数位").changed() {
                    w.precision = fixed.then_some(2);
                    out.save = true;
                }
                if let Some(v) = &mut w.precision {
                    out.save |= ui.add(egui::DragValue::new(v).range(0..=12)).changed();
                }
                if ui.button("完成").clicked() {
                    d.edit = None;
                    d.group = None;
                }
            });
        }
        let ids = d
            .watches
            .iter()
            .enumerate()
            .filter(|(_, w)| d.group.as_ref().is_none_or(|g| g == &w.group))
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        let fields = ids
            .iter()
            .map(|&i| d.watches[i].field.clone())
            .collect::<Vec<_>>();
        if fields.is_empty() {
            ui.weak("在属性右键菜单或全局搜索结果中加入监视。");
            self.data.desk.watch = Default::default();
            return;
        }
        let (row, align) = (self.row, self.align);
        ui.horizontal(|ui| {
            ui.weak(format!(
                "{} · 当前值 / 增量 / 近 16 次采样",
                short(ix.time(f.b, row))
            ));
            if ui.button("叠加曲线").clicked() {
                self.fields = fields
                    .iter()
                    .filter(|v| ix.stream(v).is_some())
                    .cloned()
                    .collect();
                self.hold = true;
                self.carry = None;
                self.list = false;
                self.mini = false;
                self.normalize = true;
            }
        });
        let cache = &mut self.data.desk.watch;
        let Some(cells) = cache.get(ui, (row, align, fields.clone()), || {
            let (doc, ix) = (f.s.doc(f.id).unwrap().clone(), ix.clone());
            Job::start(move |ctl| monitor(&ix, doc.bag().unwrap(), row, align, fields, &ctl))
        }) else {
            cache.status(ui, "正在对齐监视属性");
            return;
        };
        let mut edit = None;
        let mut select = None;
        let mut remove = None;
        let mut reorder = None;
        ScrollArea::both()
            .max_height(360.)
            .show_rows(ui, 25., ids.len(), |ui, range| {
                for j in range {
                    let i = ids[j];
                    let (c, w) = (&cells[j], &self.desk.watches[i]);
                    let response = ui
                        .push_id(i, |ui| {
                            ui.horizontal(|ui| {
                                ui.add(egui::Label::new("⠿").sense(Sense::drag()))
                                    .on_hover_text("拖动排序")
                                    .dnd_set_drag_payload((f.id, i));
                                let label = if w.alias.is_empty() {
                                    format!(
                                        "{} · {} · {}",
                                        w.field.node, w.field.topic, w.field.name
                                    )
                                } else {
                                    w.alias.clone()
                                };
                                let path = format!(
                                    "{} · {} · {}",
                                    w.field.node, w.field.topic, w.field.name
                                );
                                if ui
                                    .selectable_label(
                                        self.fields.contains(&w.field),
                                        format!("{}  {}", w.group, label),
                                    )
                                    .on_hover_text(path)
                                    .clicked()
                                {
                                    select = Some(w.field.clone());
                                }
                                let value = match (&c.value, w.precision) {
                                    (Some(v), Some(n)) if v.is_number() => {
                                        format!("{:.*}", n.min(12), v.as_f64().unwrap())
                                    }
                                    (Some(v), _) => display(v),
                                    _ => "—".into(),
                                };
                                let color =
                                    if c.value.as_ref().and_then(Value::as_f64).is_some_and(|v| {
                                        self.limits.get(&w.field).is_some_and(|b| b.alarm(v))
                                    }) {
                                        alarm()
                                    } else if c.changed() {
                                        theme::p().accent_strong
                                    } else {
                                        ui.visuals().text_color()
                                    };
                                ui.colored_label(color, format!("{value} {}", w.unit))
                                    .on_hover_text(self.sampling(f, c.sample).0);
                                if let Some(x) = c.delta() {
                                    ui.label(format!("{x:+.3}"));
                                } else if c.changed() {
                                    ui.label("变化");
                                }
                                let (r, _) = ui.allocate_exact_size(vec2(76., 18.), Sense::hover());
                                spark(ui, r, &c.spark);
                                if ui.small_button("编辑").clicked() {
                                    edit = Some(w.field.clone());
                                }
                                if ui.small_button("×").clicked() {
                                    remove = Some(i);
                                }
                            })
                        })
                        .response;
                    if let Some(payload) = response.dnd_release_payload::<(DocId, usize)>() {
                        if payload.0 == f.id && payload.1 < self.desk.watches.len() {
                            reorder = Some((payload.1, i));
                        }
                    }
                }
            });
        if edit.is_some() {
            self.desk.edit = edit;
        }
        if let Some(i) = remove {
            self.desk.watches.remove(i);
            out.save = true;
        } else if let Some((a, b)) = reorder {
            let item = self.desk.watches.remove(a);
            self.desk.watches.insert(b, item);
            out.save = true;
        }
        if let Some(field) = select {
            self.open_field(ix, &field, layout);
        }
    }
}

fn neighbours(rows: &[u32], row: u32) -> [Option<u32>; 3] {
    [
        rows.first().copied(),
        rows.partition_point(|&r| r < row)
            .checked_sub(1)
            .map(|i| rows[i]),
        rows.get(rows.partition_point(|&r| r <= row)).copied(),
    ]
}
impl Panel {
    fn condition_menu(&mut self, ui: &mut Ui, c: &Cell) {
        ui.menu_button("生成属性条件", |ui| {
            let key = neolog_core::filter::attribute_path(&c.field.name);
            let suffix = match self.clock {
                McapClock::LogTime => "",
                McapClock::PublishTime => "@publish",
                McapClock::HeaderStamp => "@header",
            };
            let mut options = vec![
                ("存在", format!("exists:{key}")),
                ("发生变化", format!("changed{suffix}:{key}")),
            ];
            let lit = |v: &Value| {
                v.as_str().map_or_else(
                    || v.to_string(),
                    |s| format!("str:{}", neolog_core::filter::attribute_path(s)),
                )
            };
            if let Some(v) = &c.value {
                options.push(("等于当前值", format!("attr:{key}={}", lit(v))));
                if v.is_number() {
                    options.push(("大于当前值", format!("attr:{key}>{v}")));
                    options.push(("小于当前值", format!("attr:{key}<{v}")));
                    options.push(("增量大于…", format!("delta{suffix}:{key}>0")));
                    options.push(("每秒变化率大于…", format!("rate{suffix}:{key}>0")));
                }
                if let Some(prev) = &c.prev {
                    options.push((
                        "状态转换",
                        format!("transition{suffix}:{key}={}->{}", lit(prev), lit(v)),
                    ));
                }
            }
            for (title, term) in options {
                if ui.button(title).on_hover_text(&term).clicked() {
                    let topic = neolog_core::topics_query(std::slice::from_ref(&c.field.topic));
                    self.desk.query = format!("{topic} AND \"{term}\"");
                    self.desk.conditions = true;
                    ui.close_menu();
                }
            }
        });
    }
    fn query_window(&mut self, ui: &Ui, out: &mut Outcome) {
        if !self.desk.conditions {
            return;
        }
        let mut open = true;
        egui::Window::new("属性条件查询")
            .id(ui.id().with("condition"))
            .default_width(535.)
            .open(&mut open)
            .show(ui.ctx(), |ui| {
                let q = &mut self.desk.query;
                let response = ui.add(
                    egui::TextEdit::singleline(q)
                        .desired_width(f32::INFINITY)
                        .hint_text("attr:enabled=true AND attr:speed>50"),
                );
                ui.weak("比较同节点同 Topic 的相邻消息。默认录制时间，可用 @publish 或 @header。");
                ui.horizontal_wrapped(|ui| {
                    for term in [
                        "attr:speed=50..80",
                        "changed:mode",
                        "exists:code",
                        "delta:speed>10",
                        "rate@header:speed>2",
                        "transition:mode=idle->run",
                    ] {
                        if ui
                            .small_button(term)
                            .on_hover_text("追加示例条件")
                            .clicked()
                        {
                            if !q.is_empty() {
                                q.push_str(" AND ");
                            }
                            q.push_str(term);
                        }
                    }
                });
                let result = neolog_core::filter::parse_query(q);
                if let Err(e) = &result {
                    ui.colored_label(alarm(), e);
                }
                ui.horizontal(|ui| {
                    let ok = !q.trim().is_empty() && result.is_ok();
                    let enter =
                        response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .add_enabled(ok, egui::Button::new("筛选到子视图"))
                        .clicked()
                        || (ok && enter)
                    {
                        out.query = Some(q.clone());
                        self.desk.conditions = false;
                    }
                    if ui.button("复制").clicked() {
                        ui.ctx().copy_text(q.clone());
                    }
                    if ui.button("清空").clicked() {
                        q.clear();
                    }
                });
            });
        self.desk.conditions &= open;
    }
    fn navigation_window(&mut self, ui: &Ui, f: &Frame, ix: Arc<Index>, out: &mut Outcome) {
        if !self.desk.navigation {
            self.data.desk.events = Default::default();
            return;
        }
        let mut open = true;
        egui::Window::new("变化和异常导航")
            .id(ui.id().with("events"))
            .open(&mut open)
            .default_width(380.)
            .show(ui.ctx(), |ui| {
                let Some(field) = self.fields.first().cloned() else {
                    ui.weak("先选择一个属性，或在监视中点击目标属性。");
                    return;
                };
                let old = self.revision;
                self.rule_editor(ui, &field);
                let old_step = self.desk.step;
                threshold(ui, "突变 |Δ| 大于", &mut self.desk.step);
                if let Some(step) = &mut self.desk.step {
                    *step = step.max(0.);
                }
                out.save |= old != self.revision || old_step != self.desk.step;
                if self.data.history.key.as_ref() != Some(&self.fields) {
                    return;
                }
                let Some(hist) = self.data.history.data.clone() else {
                    self.data.history.status(ui, "等待完整历史");
                    return;
                };
                let bounds = self.limits.get(&field).copied().unwrap_or_default();
                let step = self.desk.step;
                let events = self.data.desk.events.get(ui, (field, bounds, step), || {
                    let (ix, h) = (ix.clone(), hist.clone());
                    Job::start(move |ctl| h.events(&ix, bounds, step, &ctl))
                });
                let mut target = None;
                let mut sequence = |ui: &mut Ui, name: &str, rows: &[u32]| {
                    ui.horizontal(|ui| {
                        let positions = neighbours(rows, self.row);
                        for (title, r) in ["首次", "上一个", "下一个"].into_iter().zip(positions)
                        {
                            if ui
                                .add_enabled(r.is_some(), egui::Button::new(title))
                                .on_hover_text(
                                    r.map_or("无匹配".into(), |r| stamp(ix.time(f.b, r))),
                                )
                                .clicked()
                            {
                                target = r;
                            }
                        }
                        ui.label(format!("{name}  {}", rows.len()));
                    });
                };
                sequence(ui, "变化", &hist.changes);
                if let Some(gaps) = hist.gaps.first() {
                    sequence(ui, "缺失段", gaps);
                }
                if let Some(e) = events {
                    if e.low.is_some() {
                        sequence(ui, "进入越界", &e.alarms);
                        sequence(ui, "恢复正常", &e.recoveries);
                        if step.is_some() {
                            sequence(ui, "突变", &e.jumps);
                        }
                        ui.horizontal_wrapped(|ui| {
                            for (name, point) in
                                [("最小", e.low), ("最大", e.high), ("最大 |Δ|", e.largest)]
                            {
                                if let Some((r, value)) = point {
                                    if ui
                                        .button(format!("{name} {value}"))
                                        .on_hover_text(stamp(ix.time(f.b, r)))
                                        .clicked()
                                    {
                                        target = Some(r);
                                    }
                                }
                            }
                        });
                    } else {
                        ui.weak("数值属性支持极值、越界、恢复和突变定位。");
                    }
                } else {
                    self.data.desk.events.status(ui, "定位异常");
                }
                if let Some(r) = target {
                    self.mode = Mode::All;
                    self.anchors = [None, None];
                    self.jump(r);
                    self.data.focus_table = Some(r);
                    self.data.chart.view = None;
                    self.data.detail = None;
                }
            });
        self.desk.navigation = open;
    }
}
