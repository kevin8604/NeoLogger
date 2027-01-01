use super::*;

impl Panel {
    pub(super) fn mark(&mut self, f: &Frame, index: usize, r: u32) {
        self.anchors[index] = Some(Anchor::new(f.ix, f.b, r));
    }
    pub(super) fn anchor_buttons(&mut self, ui: &mut Ui, f: &Frame) {
        for (i, name) in ["A", "B"].iter().enumerate() {
            let r = self.anchors[i].and_then(|a| a.row(f.ix, f.b));
            let label = if let Some(r) = r {
                format!("{name} {}", short(f.ix.time(f.b, r)))
            } else {
                format!("设 {name}")
            };
            let resp = ui
                .selectable_label(r.is_some(), label)
                .on_hover_text("单击设置或更新为当前时间 · 右键定位或清除");
            if resp.clicked() {
                self.mark(f, i, self.row);
            }
            resp.context_menu(|ui| {
                if let Some(r) = r {
                    ui.label(stamp(f.ix.time(f.b, r)));
                    if ui.button("定位到时间点").clicked() {
                        self.mode = Mode::All;
                        self.jump(r);
                        ui.close_menu();
                    }
                    if ui.button("清除此点").clicked() {
                        self.anchors[i] = None;
                        ui.close_menu();
                    }
                } else {
                    ui.weak("单击设置当前时间");
                }
            });
        }
        if let Some((a, b)) = self.pair(f.ix, f.b) {
            if ui
                .small_button("⇄")
                .on_hover_text(format!(
                    "交换 A 与 B · 间隔 {}",
                    delta(f.ix.time(f.b, a), f.ix.time(f.b, b))
                ))
                .clicked()
            {
                self.anchors.swap(0, 1);
            }
        }
        if self.anchors.iter().any(Option::is_some)
            && ui
                .small_button("×")
                .on_hover_text("清除 A/B 对比")
                .clicked()
        {
            self.anchors = [None, None];
        }
    }
    pub(super) fn rule_editor(&mut self, ui: &mut Ui, field: &Field) {
        ui.label(format!("{} · {} · {}", field.node, field.topic, field.name));
        let mut bounds = self.limits.get(field).copied().unwrap_or_default();
        threshold(ui, "下限", &mut bounds.low);
        threshold(ui, "上限", &mut bounds.high);
        if bounds.low.zip(bounds.high).is_some_and(|(a, b)| a > b) {
            ui.colored_label(alarm(), "下限不能高于上限");
        } else {
            self.set_limit(field, bounds);
        }
        if self.limits.contains_key(field) && ui.small_button("移除规则").clicked() {
            self.set_limit(field, Bounds::default());
        }
    }
    pub(super) fn rules(&mut self, ui: &mut Ui) {
        let mut fields: Vec<_> = self.limits.keys().cloned().collect();
        fields.sort();
        for field in self.fields.iter().rev() {
            if !fields.contains(field) {
                fields.insert(0, field.clone());
            }
        }
        if fields.is_empty() {
            ui.weak("右键任意数值属性可设置阈值");
            return;
        }
        let current = self
            .rule
            .clone()
            .filter(|k| fields.contains(k))
            .or_else(|| self.fields.first().cloned())
            .unwrap_or_else(|| fields[0].clone());
        let mut chosen = current.clone();
        egui::ComboBox::from_id_salt("rules")
            .selected_text(format!("管理规则 · {} 条", self.limits.len()))
            .show_ui(ui, |ui| {
                for f in fields {
                    let title = format!("{} · {} · {}", f.node, f.topic, f.name);
                    ui.selectable_value(&mut chosen, f, title);
                }
            });
        if current != chosen {
            self.rule = Some(chosen.clone());
        }
        self.rule_editor(ui, &chosen);
        self.data.alarms.status(ui, "扫描越界采样");
    }
    pub(super) fn overview(&mut self, ui: &mut Ui, f: &Frame) {
        let p = theme::p();
        let n = f.ix.all.len();
        let first = f.ix.time(f.b, 0);
        let end = f.ix.time(f.b, n as u32 - 1);
        let span = (end as i128 - first as i128).max(1);
        let alerts = self.data.alarms.data.clone();
        let marks = self.data.bookmarks.data.clone();
        ui.horizontal(|ui| {
            for forward in [false, true] {
                let jump = alerts.as_ref().and_then(|v| {
                    if forward {
                        v.get(v.partition_point(|r| *r <= self.row))
                    } else {
                        v.partition_point(|r| *r < self.row)
                            .checked_sub(1)
                            .map(|i| &v[i])
                    }
                });
                if ui
                    .add_enabled(
                        jump.is_some(),
                        egui::Button::new(if forward { "▶" } else { "◀" }).small(),
                    )
                    .on_hover_text(if forward {
                        "下一个异常"
                    } else {
                        "上一个异常"
                    })
                    .clicked()
                {
                    if let Some(&r) = jump {
                        self.mode = Mode::All;
                        self.jump(r)
                    }
                }
            }
            ui.weak(
                alerts
                    .as_ref()
                    .map_or_else(|| "扫描中".into(), |a| format!("异常 {}", a.len())),
            );
            let (rect, resp) = ui.allocate_exact_size(
                vec2((ui.available_width() - 4.).max(10.), 18.),
                Sense::click_and_drag(),
            );
            let w = rect.width().floor() as usize;
            let pixel = |time: i64| {
                ((time as i128 - first as i128).clamp(0, span) * w as i128 / span) as usize
            };
            let x = |row| rect.left() + pixel(f.ix.time(f.b, row)) as f32;
            let paint = ui.painter();
            paint.rect_filled(rect, 3., p.surface_high);
            if let Some((lo, hi)) = self.data.chart.view {
                paint.rect_filled(
                    Rect::from_x_y_ranges(
                        rect.left() + pixel(lo) as f32..=rect.left() + pixel(hi) as f32,
                        rect.y_range(),
                    ),
                    1.,
                    p.accent_soft,
                );
            }
            if let (Some(a), Some(m)) = (alerts, marks) {
                if !self.data.ticks.as_ref().is_some_and(|t| {
                    t.width == w && Arc::ptr_eq(&a, &t.alarms) && Arc::ptr_eq(&m, &t.marks)
                }) {
                    let mut positions = Vec::new();
                    for (v, danger) in [(&a, true), (&m, false)] {
                        let mut start = 0;
                        while start < v.len() {
                            let px = pixel(f.ix.time(f.b, v[start]));
                            positions.push((px, danger));
                            start +=
                                v[start..].partition_point(|&r| pixel(f.ix.time(f.b, r)) == px);
                        }
                    }
                    self.data.ticks = Some(Ticks {
                        width: w,
                        alarms: a,
                        marks: m,
                        positions,
                    });
                }
                for &(offset, danger) in &self.data.ticks.as_ref().unwrap().positions {
                    let y = if danger {
                        rect.center().y..=rect.bottom()
                    } else {
                        rect.top()..=rect.center().y
                    };
                    paint.vline(
                        rect.left() + offset as f32,
                        y,
                        Stroke::new(1.5_f32, if danger { alarm() } else { p.bookmark }),
                    );
                }
            }
            for (i, anchor) in self.anchors.iter().enumerate() {
                if let Some(r) = anchor.and_then(|a| a.row(f.ix, f.b)) {
                    paint.text(
                        pos2(x(r), rect.center().y),
                        Align2::CENTER_CENTER,
                        if i == 0 { "A" } else { "B" },
                        FontId::proportional(13.),
                        p.text,
                    );
                }
            }
            paint.vline(
                x(self.row),
                rect.y_range(),
                Stroke::new(2_f32, p.accent_strong),
            );
            if let Some(pos) = resp.interact_pointer_pos().or_else(|| resp.hover_pos()) {
                let ratio = ((pos.x - rect.left()) / rect.width()).clamp(0., 1.) as f64;
                let r = if first == end {
                    (ratio * (n - 1) as f64).round() as u32
                } else {
                    f.ix.nearest(
                        f.b,
                        (first as i128 + (ratio * span as f64).round() as i128).min(end as i128)
                            as i64,
                    )
                };
                if resp.clicked() || resp.dragged() {
                    self.mode = Mode::All;
                    self.jump(r);
                }
                resp.on_hover_text(format!(
                    "{} UTC · 第 {} 条消息\n单击或拖动定位 · 上方书签 · 下方异常",
                    stamp(f.ix.time(f.b, r)),
                    r + 1
                ));
            }
        });
    }
    pub(super) fn export_field(&self, out: &mut Outcome, field: &Field) {
        if let Some(ix) = self.data.index.data.clone() {
            out.export = Some(HistoryExport::new(ix, field.clone()))
        }
    }
    pub(super) fn favorite_menu(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        favorites: &[Item],
        only_favorites: bool,
    ) {
        search(ui, &mut self.picker, "节点 / Topic / 属性");
        let needle = self.picker.to_lowercase();
        let mut choices = std::collections::BTreeSet::new();
        let mut add = |field: Field| {
            if needle.is_empty()
                || format!("{} {} {}", field.node, field.topic, field.name)
                    .to_lowercase()
                    .contains(&needle)
            {
                choices.insert(field);
            }
        };
        let catalog: HashMap<_, _> =
            f.s.doc(f.id)
                .and_then(|d| d.mcap())
                .into_iter()
                .flat_map(|c| c.topics.iter())
                .map(|t| (&t.name, t))
                .collect();
        for stream in &f.ix.streams {
            let field = |key: &String| Field {
                node: stream.node.clone(),
                topic: stream.topic.clone(),
                name: key.clone(),
            };
            for item in favorites {
                if let Item::Field(topic, name) = item {
                    if *topic == stream.topic {
                        add(field(name));
                    }
                }
            }
            if !only_favorites {
                if let Some(topic) = catalog.get(&stream.topic) {
                    for prop in &topic.props {
                        add(field(&prop.path));
                    }
                }
            }
        }
        if !only_favorites {
            if let Some(snap) = f.snap {
                for c in &snap.cells {
                    add(c.field.clone());
                }
            }
            for k in self
                .fields
                .iter()
                .chain(self.desk.watches.iter().map(|w| &w.field))
            {
                add(k.clone());
            }
        }
        if choices.is_empty() {
            ui.weak(if only_favorites {
                "右键属性可加入收藏"
            } else {
                "没有匹配项"
            });
            return;
        }
        let choices: Vec<_> = choices.into_iter().collect();
        ui.set_min_width(280.);
        ScrollArea::vertical()
            .max_height(290.)
            .show_rows(ui, ROW, choices.len(), |ui, range| {
                for i in range {
                    let field = &choices[i];
                    let title = format!("{} · {} · {}", field.node, field.topic, field.name);
                    let active = self.fields.contains(field);
                    let resp = ui.add_sized(
                        [ui.available_width(), ROW],
                        egui::SelectableLabel::new(active, &title),
                    );
                    if resp.clicked() {
                        self.toggle_curve(field);
                    }
                    resp.on_hover_text(format!("{title}\n单击添加或移除曲线"));
                }
            });
    }
    pub(super) fn sample_table(&mut self, ui: &mut Ui, f: &Frame, field: &Field) {
        let Some(ix) = self.data.index.data.clone() else {
            return;
        };
        let Some(id) = ix.stream(field) else { return };
        let rows = &ix.streams[id].rows;
        let mut scroll = ScrollArea::vertical()
            .id_salt(("readings", field))
            .auto_shrink([false, false]);
        let aligned = ix.sample(f.b, id, self.row, self.align);
        if self.data.focus_table.replace(self.row) != Some(self.row) {
            let i = aligned.unwrap_or_else(|| rows.partition_point(|&r| r < self.row));
            scroll = scroll.vertical_scroll_offset(
                (i as f32 * (ROW + ui.spacing().item_spacing.y) - ui.available_height() * 0.4)
                    .max(0.),
            );
        }
        let compact = ui.available_width() < 440.;
        let line_x = if compact { 105. } else { 216. };
        let value_x = if compact { 105. } else { 284. };
        let (head, _) =
            ui.allocate_exact_size(vec2(ui.available_width().max(1.), 18.), Sense::hover());
        let dim = theme::p().dim;
        text(
            ui,
            head,
            5.,
            line_x,
            &format!("{} UTC", clock_name(f.ix.clock)),
            dim,
        );
        if !compact {
            text(ui, head, line_x, value_x, "物理行", dim);
        }
        text(
            ui,
            head,
            value_x,
            head.width(),
            &format!("原始值 · {} 次采样", rows.len()),
            dim,
        );
        scroll.show_rows(ui, ROW, rows.len(), |ui, range| {
            let start = (range.start / PAGE) * PAGE;
            let page = self.data.page.get(ui, (field.clone(), start), || {
                let (doc, field, ix) = (f.s.doc(f.id).unwrap().clone(), field.clone(), ix.clone());
                Job::start(move |ctl| Reading::page(&ix, doc.bag().unwrap(), &field, start, &ctl))
            });
            let Some(page) = page else {
                self.data.page.status(ui, "读取采样");
                return;
            };
            for i in range {
                let Some(item) = page.get(i - start) else {
                    break;
                };
                let (rect, resp) = row(ui, aligned == Some(i));
                let t = ix.time(f.b, item.row);
                let line = ix.all[item.row as usize] as u64 + 1;
                let v = item
                    .value
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| item.error.clone().unwrap_or_else(|| "— 缺少属性".into()));
                let over = item
                    .value
                    .as_ref()
                    .and_then(Value::as_f64)
                    .is_some_and(|v| self.limits.get(field).is_some_and(|l| l.alarm(v)));
                let p = theme::p();
                let label = if compact { short(t) } else { stamp(t) };
                text(ui, rect, 5., line_x, &label, p.dim);
                if !compact {
                    text(ui, rect, line_x, value_x, &line.to_string(), p.dim);
                }
                text(
                    ui,
                    rect,
                    value_x,
                    rect.width(),
                    &v,
                    if over || item.error.is_some() {
                        alarm()
                    } else {
                        p.text
                    },
                );
                if resp.clicked() {
                    self.data.focus_table = Some(item.row);
                    self.mode = Mode::All;
                    self.jump(item.row);
                }
                if resp.double_clicked() {
                    ui.ctx().copy_text(v.clone());
                }
                resp.context_menu(|ui| {
                    if ui.button("复制原始值").clicked() {
                        ui.ctx().copy_text(v.clone());
                        ui.close_menu();
                    }
                    for (index, title) in ["设为 A", "设为 B"].iter().enumerate() {
                        if ui.button(*title).clicked() {
                            self.mark(f, index, item.row);
                            ui.close_menu();
                        }
                    }
                });
                resp.on_hover_text(format!("{t} ns · 第 {line} 行\n{v}"));
            }
        });
    }
}
