use super::*;
use crate::jobs::Job;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, PartialEq)]
struct Key {
    doc: DocId,
    rev: u64,
    schema_rev: u64,
    node: String,
    topic: String,
    field: String,
    time: i64,
    pub(super) seconds: u32,
}
#[derive(Clone, Default)]
pub(super) struct Sample {
    pub name: String,
    pub field: String,
    pub time: i64,
    pub target: i64,
    pub attrs: Vec<(String, String, String, String)>,
    pub points: Vec<(i64, f64)>,
    pub preview: Vec<(i64, f64)>,
}
#[derive(Default)]
pub(super) struct Linked {
    pub open: bool,
    doc: Option<DocId>,
    node: String,
    topic: String,
    field: String,
    pub(super) seconds: u32,
    origin: Option<ViewId>,
    line: Option<LineRef>,
    last: Option<LineRef>,
    key: Option<Key>,
    job: Option<Job<Result<Sample, String>>>,
    pub data: Option<std::sync::Arc<Sample>>,
    error: String,
}
fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|x| x.is_finite())
}
fn show(v: Option<&Value>) -> String {
    v.map_or_else(
        || "—".into(),
        |v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        },
    )
}
fn sample(s: &Session, k: &Key, c: &neolog_core::session::ScanControl) -> Result<Sample, String> {
    let d = s.doc(k.doc).ok_or("文件已关闭")?;
    let bag = d.bag().ok_or("缺少 MCAP")?;
    let mut slots = Vec::new();
    for (i, line) in bag.topic_lines(&k.topic).enumerate() {
        if i.is_multiple_of(2048) && c.cancelled() {
            return Err("已取消".into());
        }
        if k.node.is_empty() || bag.node(line) == k.node {
            slots.push((bag.clock(line), line))
        }
    }
    if !slots.is_sorted() {
        slots.sort_unstable()
    }
    let ix = slots
        .iter()
        .enumerate()
        .min_by_key(|(_, x)| x.0.abs_diff(k.time))
        .map(|(i, _)| i)
        .ok_or("该节点没有对应消息")?;
    let (time, line) = slots[ix];
    let current = bag.attributes(line)?;
    let previous = ix
        .checked_sub(1)
        .map(|i| bag.attributes(slots[i].1))
        .transpose()?
        .unwrap_or_default();
    let mut attrs = BTreeMap::new();
    for key in current.keys().chain(previous.keys()) {
        let a = previous.get(key);
        let b = current.get(key);
        let delta = match (a, b) {
            (None, _) => "新增".into(),
            (_, None) => "消失".into(),
            (Some(x), Some(y)) if x == y => "—".into(),
            (Some(x), Some(y)) => num(x)
                .zip(num(y))
                .map_or_else(|| "变化".to_string(), |(x, y)| format!("{:+.4}", y - x)),
        };
        attrs.insert(key.clone(), (show(a), show(b), delta));
    }
    let field = if k.field.is_empty() {
        current
            .iter()
            .find(|(_, v)| num(v).is_some())
            .map(|(f, _)| f.clone())
            .unwrap_or_default()
    } else {
        k.field.clone()
    };
    let mut data = Sample {
        name: format!("{} · {} · {}", d.short_name(), bag.node(line), k.topic),
        field: field.clone(),
        time,
        target: k.time,
        attrs: attrs
            .into_iter()
            .map(|(k, (a, b, delta))| (k, a, b, delta))
            .collect(),
        points: vec![],
        preview: vec![],
    };
    if !field.is_empty() {
        let radius = k.seconds as u64 * 1_000_000_000;
        for (t, line) in slots
            .into_iter()
            .filter(|(t, _)| time.abs_diff(*t) <= radius)
        {
            if c.cancelled() {
                return Err("已取消".into());
            }
            if let Some(value) = bag
                .attributes(line)
                .ok()
                .and_then(|attrs| num(attrs.get(&field)?))
            {
                data.points.push((t, value))
            }
        }
    }
    // Keep extrema in time order, independent of the full-resolution export.
    if data.points.len() > 2048 {
        data.preview.push(data.points[0]);
        for bucket in data.points.chunks(data.points.len().div_ceil(1024)) {
            let lo = *bucket.iter().min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
            let hi = *bucket.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
            data.preview
                .extend(if lo.0 < hi.0 { [lo, hi] } else { [hi, lo] });
        }
        data.preview.push(*data.points.last().unwrap());
    }
    Ok(data)
}
pub(super) fn coordinates(points: &[(i64, f64)]) -> Vec<(f32, f32)> {
    let Some(&(start, _)) = points.first() else {
        return vec![];
    };
    let duration = points.last().unwrap().0.abs_diff(start).max(1) as f64;
    let lo = points.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let hi = points.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
    let scale = hi.abs().max(lo.abs()).max(1.);
    points
        .iter()
        .map(|&(t, v)| {
            (
                (t.abs_diff(start) as f64 / duration) as f32,
                if hi == lo {
                    0.5
                } else {
                    ((hi / scale - v / scale) / (hi / scale - lo / scale)) as f32
                },
            )
        })
        .collect()
}
fn plot(ui: &mut Ui, data: &Sample) -> Option<i64> {
    ui.label(format!(
        "{} · {} 点 · 点击曲线定位日志",
        data.field,
        data.points.len()
    ));
    if data.points.is_empty() {
        ui.weak("请选择数值属性");
        return None;
    }
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.), ui.available_height().max(32.)),
        egui::Sense::click(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3., theme::p().bg);
    let points = if data.preview.is_empty() {
        &data.points
    } else {
        &data.preview
    };
    let coords = coordinates(points);
    let to_pos = |(x, y): (f32, f32)| {
        egui::pos2(
            rect.left() + x * rect.width(),
            rect.top() + 4. + y * (rect.height() - 8.),
        )
    };
    let line = coords.iter().copied().map(to_pos).collect::<Vec<_>>();
    let color = theme::p().accent_strong;
    if line.len() > 1 {
        painter.add(egui::Shape::line(line, egui::Stroke::new(1.5_f32, color)));
    }
    let at = points
        .partition_point(|p| p.0 < data.time)
        .min(coords.len() - 1);
    painter.circle_filled(to_pos(coords[at]), 3.5, color);
    if let Some(pos) = resp.hover_pos() {
        let x = (pos.x - rect.left()) / rect.width();
        let start = data.points[0].0;
        let span = data.points.last().unwrap().0.abs_diff(start) as f64;
        let target = start.saturating_add((f64::from(x) * span).round() as i64);
        let i = data
            .points
            .partition_point(|p| p.0 < target)
            .min(data.points.len() - 1);
        let j =
            if i > 0 && data.points[i - 1].0.abs_diff(target) < data.points[i].0.abs_diff(target) {
                i - 1
            } else {
                i
            };
        let (t, val) = data.points[j];
        painter.vline(pos.x, rect.y_range(), egui::Stroke::new(1.0_f32, color));
        if resp.clicked() {
            return Some(t);
        }
        resp.on_hover_text(format!("{} · {val}", format_ts(t)));
    }
    None
}
impl NeoLogApp {
    pub(super) fn show_link(&mut self, at: Option<LineRef>) {
        let first = self.session.docs().iter().find(|d| d.bag().is_some());
        if first.is_none() {
            self.status = "请先打开 MCAP 录包".into();
            return;
        }
        let l = &mut self.link;
        l.open = true;
        l.line = at.or(self.selected);
        l.last = self.selected;
        if self.focus_reading {
            self.focus_reading = false
        }
        if l.seconds == 0 {
            l.seconds = 5
        }
        if let Some(line) = l.line {
            if let Some(bag) = self.session.doc(line.doc).and_then(|d| d.bag()) {
                l.doc = Some(line.doc);
                l.topic = bag.topic(line.line as usize).into();
                l.node = bag.node(line.line as usize).into();
                l.field.clear();
            }
        }
        l.doc = l.doc.or(first.map(|d| d.id));
        let ordinary = |v: ViewId| {
            self.session.view_docs(v).iter().all(|&d| {
                self.session
                    .doc(d)
                    .is_some_and(|d| d.bag().is_none() && !d.ephemeral)
            })
        };
        l.origin = self
            .active
            .last()
            .copied()
            .filter(|&v| ordinary(v))
            .or_else(|| self.session.roots().iter().copied().find(|&v| ordinary(v)));
    }
    pub(super) fn link_panel(&mut self, ctx: &egui::Context) {
        let l = &mut self.link;
        if !l.open {
            l.job = None;
            l.key = None;
            l.data = None;
            return;
        }
        if l.last != self.selected {
            l.last = self.selected;
            if let Some(lr) = self.selected {
                l.line = Some(lr);
                if self
                    .session
                    .doc(lr.doc)
                    .is_some_and(|d| d.bag().is_none() && !d.ephemeral)
                    && self.active.last().is_some_and(|&v| {
                        self.session
                            .view_docs(v)
                            .iter()
                            .all(|&id| self.session.doc(id).is_some_and(|d| d.bag().is_none()))
                    })
                {
                    l.origin = self.active.last().copied()
                }
            }
        }
        let s = &self.session;
        let mut jump = None;
        egui::TopBottomPanel::bottom("linked-attributes")
            .resizable(true)
            .default_height(178.)
            .min_height(90.)
            .max_height((ctx.available_rect().height() * 0.46).max(90.))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("×").clicked() {
                        l.open = false;
                        l.job = None;
                        l.key = None;
                        return;
                    }
                    let prev = l.doc;
                    egui::ComboBox::from_id_salt("linked-doc")
                        .selected_text(
                            l.doc
                                .and_then(|id| s.doc(id))
                                .map_or("MCAP".to_owned(), |d| d.short_name()),
                        )
                        .show_ui(ui, |ui| {
                            for d in s.docs().iter().filter(|d| d.bag().is_some()) {
                                ui.selectable_value(&mut l.doc, Some(d.id), d.short_name());
                            }
                        });
                    if prev != l.doc {
                        l.node.clear();
                        l.topic.clear();
                        l.field.clear()
                    }
                    let Some(cat) = l.doc.and_then(|d| s.doc(d)?.mcap()) else {
                        return;
                    };
                    egui::ComboBox::from_id_salt("linked-node")
                        .selected_text(if l.node.is_empty() {
                            "全部节点"
                        } else {
                            &l.node
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut l.node, String::new(), "全部节点");
                            for node in &cat.nodes {
                                ui.selectable_value(&mut l.node, node.name.clone(), &node.name);
                            }
                        });
                    let allow = |topic: &str| {
                        l.node.is_empty()
                            || cat
                                .nodes
                                .iter()
                                .any(|n| n.name == l.node && n.topics.iter().any(|t| t == topic))
                    };
                    let prev = l.topic.clone();
                    if !cat
                        .topics
                        .iter()
                        .any(|t| t.name == l.topic && allow(&t.name))
                    {
                        l.topic = cat
                            .topics
                            .iter()
                            .filter(|t| allow(&t.name))
                            .min_by_key(|t| t.log_like)
                            .map(|t| t.name.clone())
                            .unwrap_or_default()
                    }
                    egui::ComboBox::from_id_salt("linked-topic")
                        .selected_text(&l.topic)
                        .show_ui(ui, |ui| {
                            for t in cat.topics.iter().filter(|t| allow(&t.name)) {
                                ui.selectable_value(&mut l.topic, t.name.clone(), &t.name);
                            }
                        });
                    if prev != l.topic {
                        l.field.clear()
                    }
                    ui.add(
                        egui::DragValue::new(&mut l.seconds)
                            .range(1..=3600)
                            .prefix("±")
                            .suffix(" 秒"),
                    );
                    egui::ComboBox::from_id_salt("linked-target")
                        .selected_text(
                            l.origin
                                .and_then(|v| s.view(v))
                                .map_or("跳转目标", |v| v.title.as_str()),
                        )
                        .show_ui(ui, |ui| {
                            for v in s.views().filter(|v| {
                                v.query != "templates:"
                                    && s.view_docs(v.id).iter().all(|&d| {
                                        s.doc(d).is_some_and(|d| d.bag().is_none() && !d.ephemeral)
                                    })
                            }) {
                                ui.selectable_value(&mut l.origin, Some(v.id), &v.title);
                            }
                        });
                });
                let Some((doc, time)) = l.doc.zip(l.line.and_then(|x| s.line_time(x))) else {
                    ui.weak("选择带时间戳的普通日志或 MCAP 消息");
                    return;
                };
                let key = Key {
                    doc,
                    rev: s.content_rev(doc),
                    schema_rev: s
                        .doc(doc)
                        .and_then(|d| d.bag())
                        .map_or(0, |b| b.definition_revision()),
                    time,
                    topic: l.topic.clone(),
                    node: l.node.clone(),
                    field: l.field.clone(),
                    seconds: l.seconds,
                };
                if l.key.as_ref() != Some(&key) {
                    l.key = Some(key.clone());
                    l.data = None;
                    l.error.clear();
                    let s = s.clone();
                    l.job = Some(Job::start(move |c| sample(&s, &key, &c)));
                }
                if let Some(r) = l.job.as_ref().and_then(|j| j.poll(ctx)) {
                    l.job = None;
                    match r.and_then(|x| x) {
                        Ok(data) => l.data = Some(std::sync::Arc::new(data)),
                        Err(e) => l.error = e,
                    }
                }
                if l.job.is_some() {
                    ui.spinner();
                    return;
                }
                let Some(data) = &l.data else {
                    ui.label(&l.error);
                    return;
                };
                ui.small(format!(
                    "{} · 最近采样 {} · 偏差 {:+.3} ms",
                    data.name,
                    format_ts(data.time),
                    data.time.saturating_sub(data.target) as f64 / 1e6
                ));
                ui.columns(2, |cols| {
                    egui::ScrollArea::both()
                        .id_salt("link-fields")
                        .show(&mut cols[0], |ui| {
                            egui::Grid::new("linked-grid").striped(true).show(ui, |ui| {
                                for name in ["属性", "前值", "当前值", "变化"] {
                                    ui.strong(name);
                                }
                                ui.end_row();
                                for (f, a, b, d) in &data.attrs {
                                    if ui.selectable_label(data.field == *f, f).clicked() {
                                        l.field = f.clone()
                                    }
                                    for v in [a, b, d] {
                                        ui.label(truncate_chars(v, 36)).on_hover_text(v);
                                    }
                                    ui.end_row();
                                }
                            });
                        });
                    jump = plot(&mut cols[1], data);
                });
            });
        if let Some(t) = jump {
            self.jump_from_curve(t)
        }
    }
    fn jump_from_curve(&mut self, t: i64) {
        if let Some((v, i)) = self
            .link
            .origin
            .and_then(|v| Some((v, analysis::nearest(&self.session, v, t)?)))
        {
            if self.active.last() == Some(&v) {
                self.checkpoint()
            } else {
                self.set_active_path(self.session.view_path(v))
            }
            self.selected = self.session.line_ref(v, i);
            self.selection = None;
            self.pending_scroll = Some(log_view::Scroll::Row(i));
            self.tail.paused = self.follow;
            self.status = format!("曲线定位 · {}", format_ts(t));
        } else {
            self.status = "请选择有时间戳的普通日志作为跳转目标".into()
        }
    }
}
impl Linked {
    pub(super) fn job_pending(&self) -> bool {
        self.job.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_links_to_closest_sample_and_curve_returns_to_calibrated_log() {
        let mut s = crate::test_bag::session("p1-link");
        let d = s.open_text(
            "syslog",
            "1970-01-01 00:00:00.850 start\n1970-01-01 00:00:00.960 error\n",
        );
        s.calibrate(d, 100_000_000, 0).unwrap();
        let v = s.create_doc_view(d).unwrap();
        let mut app = NeoLogApp::with_session(s, vec![v], Default::default(), Default::default());
        app.selected = Some(LineRef::new(d, 1));
        app.show_link(None);
        app.link.node = "test".into();
        app.link.topic = "/a".into();
        app.link.field = "pos.x".into();
        let ctx = egui::Context::default();
        let limit = Instant::now() + Duration::from_secs(10);
        while app.link.data.is_none() {
            assert!(Instant::now() < limit, "{}", app.link.error);
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1060., 580.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    app.link_panel(ctx);
                    assert!(ctx.available_rect().height() > 285.);
                },
            );
            std::thread::yield_now()
        }
        let data = app.link.data.as_ref().unwrap();
        assert_eq!(data.time, 1_050_000_000);
        assert!(data
            .attrs
            .iter()
            .any(|(k, a, b, _)| k == "pos.x" && a == "1" && b == "3"));
        assert_eq!(data.points.len(), 2);
        app.jump_from_curve(data.points[0].0);
        assert_eq!(app.selected, Some(LineRef::new(d, 0)));
    }
}
