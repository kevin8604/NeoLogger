use super::*;
use neolog_core::session::ScanControl;
const MAX_POINTS: usize = 100_000;

#[derive(Clone, Copy)]
struct Point {
    row: u32,
    xy: [f64; 2],
    segment: u32,
}

#[derive(Default)]
struct Track {
    points: Vec<Point>,
    extent: ([f64; 2], [f64; 2]),
    count: usize,
    gaps: usize,
    error: Option<String>,
}
impl Track {
    fn read(ix: &Index, b: &McapBag, id: usize, axes: &[String; 2], ctl: &ScanControl) -> Self {
        let mut result = Self::default();
        let rows = &ix.streams[id].rows;
        // Keep first/last and four extrema per bucket. Segment IDs prevent
        // interpolation across missing, corrupt or nonnumeric samples.
        let bucket = rows.len().div_ceil(MAX_POINTS / 6);
        let mut segment = 0;
        let mut data = Vec::new();
        for (i, group) in rows.chunks(bucket.max(1)).enumerate() {
            if i % 128 == 0 {
                ctl.report(i * bucket, rows.len());
            }
            data.clear();
            for &row in group {
                if ctl.cancelled() {
                    return Self::default();
                }
                let values = match b
                    .selected_attributes(ix.all[row as usize] as usize, &[&axes[0], &axes[1]])
                {
                    Ok(v) => Some(v),
                    Err(e) => {
                        result.error.get_or_insert(e);
                        None
                    }
                };
                let value = |key: &str| {
                    values
                        .as_ref()?
                        .get(key)?
                        .as_f64()
                        .filter(|v| v.is_finite())
                };
                if let (Some(x), Some(y)) = (value(&axes[0]), value(&axes[1])) {
                    data.push(Point {
                        row,
                        xy: [x, y],
                        segment,
                    });
                    result.count += 1;
                } else {
                    segment += 1;
                    result.gaps += 1;
                }
            }
            if data.len() <= 6 {
                result.points.extend_from_slice(&data);
                continue;
            }
            let mut keep = vec![0, data.len() - 1];
            for axis in 0..2 {
                let cmp = |a: &usize, b: &usize| data[*a].xy[axis].total_cmp(&data[*b].xy[axis]);
                keep.push((0..data.len()).min_by(cmp).unwrap());
                keep.push((0..data.len()).max_by(cmp).unwrap());
            }
            keep.sort_unstable();
            keep.dedup();
            result.points.extend(keep.into_iter().map(|j| data[j]));
        }
        result.extent = result.bounds();
        result
    }
    fn bounds(&self) -> ([f64; 2], [f64; 2]) {
        let mut lo = [f64::INFINITY; 2];
        let mut hi = [f64::NEG_INFINITY; 2];
        for p in &self.points {
            for i in 0..2 {
                lo[i] = lo[i].min(p.xy[i]);
                hi[i] = hi[i].max(p.xy[i]);
            }
        }
        (lo, hi)
    }
}
type Source = (usize, [String; 2]);
#[derive(Default)]
pub(super) struct Viewer {
    cache: Cache<Source, Track>,
    cursor: Cache<(Source, u32), Option<Point>>,
    zoom: f32,
    pan: egui::Vec2,
}
impl Viewer {
    pub fn show(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        ix: &Arc<Index>,
        id: usize,
        axes: &mut [String; 2],
        sample: Option<u32>,
    ) -> Option<u32> {
        let mut fit = false;
        ui.horizontal_wrapped(|ui| {
            let width = ((ui.available_width() - 120.) * 0.5).clamp(80., 225.);
            for (i, name) in ["X", "Y"].iter().enumerate() {
                ui.label(*name);
                ui.add(
                    egui::TextEdit::singleline(&mut axes[i])
                        .desired_width(width)
                        .hint_text("数值路径"),
                );
            }
            if ui.button("⇄").on_hover_text("交换 X 和 Y").clicked() {
                axes.swap(0, 1);
            }
            fit = ui.button("适应").clicked();
        });
        if axes.iter().any(|v| v.trim().is_empty()) {
            ui.weak("输入同一 Topic 的两个数值路径，或右键属性设置坐标轴。");
            return None;
        }
        let key = (id, axes.clone());
        if self.cache.key.as_ref() != Some(&key) {
            fit = true;
        }
        if fit {
            self.zoom = 1.;
            self.pan = egui::Vec2::ZERO;
        }
        let Some(data) = self.cache.get(ui, key, || {
            let (doc, ix, names) = (f.s.doc(f.id).unwrap().clone(), ix.clone(), axes.clone());
            Job::start(move |ctl| Track::read(&ix, doc.bag().unwrap(), id, &names, &ctl))
        }) else {
            self.cache.status(ui, "读取二维轨迹");
            return None;
        };
        if data.points.is_empty() {
            ui.weak("没有同时包含这两个数值的消息，请检查 Topic 和路径。");
            if let Some(error) = &data.error {
                ui.colored_label(alarm(), error);
            }
            return None;
        }
        let p = theme::p();
        ui.weak(format!(
            "有效 {} · 绘制 {} · 跳过 {} · 滚轮缩放，拖动平移，单击定位，双击复位",
            data.count,
            data.points.len(),
            data.gaps
        ));
        let (rect, response) = ui.allocate_exact_size(
            ui.available_size().max(vec2(150., 130.)),
            Sense::click_and_drag(),
        );
        if response.double_clicked() {
            self.zoom = 1.;
            self.pan = egui::Vec2::ZERO;
        }
        if response.dragged() {
            self.pan += response.drag_delta();
        }
        let pointer = response.hover_pos();
        if let Some(pos) = pointer {
            let z = ui.input(|i| (i.smooth_scroll_delta.y / 260.).exp() * i.zoom_delta());
            let new = (self.zoom * z).clamp(0.2, 2000.);
            let offset = pos - rect.center();
            self.pan = offset + (self.pan - offset) * (new / self.zoom);
            self.zoom = new;
        }
        let (lo, hi) = data.extent;
        let size = rect.size() - vec2(75., 60.);
        let delta = [hi[0] - lo[0], hi[1] - lo[1]];
        let scale = (size.x as f64 / delta[0]).min(size.y as f64 / delta[1]);
        let scale = if scale.is_finite() { scale } else { 1. } * self.zoom as f64;
        let middle = [lo[0] * 0.5 + hi[0] * 0.5, lo[1] * 0.5 + hi[1] * 0.5];
        let center = rect.center() + self.pan;
        let project = |point: &Point| {
            center
                + vec2(
                    ((point.xy[0] - middle[0]) * scale) as f32,
                    ((middle[1] - point.xy[1]) * scale) as f32,
                )
        };
        let paint = ui.painter_at(rect);
        paint.rect_filled(rect, 3., ui.visuals().extreme_bg_color);
        let label = |at, text: String| {
            paint.text(at, Align2::LEFT_TOP, text, FontId::monospace(10.), p.dim);
        };
        for t in 0..=6 {
            let a = t as f32 / 6.;
            let v = rect.left() + a * rect.width();
            let h = rect.top() + a * rect.height();
            let stroke = Stroke::new(1_f32, p.dim.gamma_multiply(0.16));
            paint.vline(v, rect.y_range(), stroke);
            paint.hline(rect.x_range(), h, stroke);
            if t < 6 {
                label(
                    pos2(v + 2., rect.bottom() - 16.),
                    format!("{:.3}", middle[0] + (v - center.x) as f64 / scale),
                );
                label(
                    pos2(rect.left() + 3., h + 2.),
                    format!("{:.3}", middle[1] - (h - center.y) as f64 / scale),
                );
            }
        }
        let mut nearest = None;
        let mut best = 14_f32.powi(2);
        let mut previous = None;
        let mut pixels = Vec::new();
        let flush = |pts: &mut Vec<egui::Pos2>| {
            if pts.len() > 1 {
                paint.add(egui::Shape::line(
                    std::mem::take(pts),
                    Stroke::new(1.6_f32, p.accent_strong),
                ));
            } else if let Some(pt) = pts.pop() {
                paint.circle_filled(pt, 2., p.accent_strong);
            }
        };
        for pt in &data.points {
            let pos = project(pt);
            if !pos.is_finite() {
                continue;
            }
            if previous != Some(pt.segment) {
                flush(&mut pixels);
            }
            if pixels.last().is_none_or(|v| v.distance_sq(pos) > 0.35) {
                pixels.push(pos);
            }
            previous = Some(pt.segment);
            if let Some(at) = pointer {
                let d = pos.distance_sq(at);
                if d < best {
                    nearest = Some(pt);
                    best = d;
                }
            }
        }
        flush(&mut pixels);
        paint.circle_filled(project(&data.points[0]), 4., p.ok);
        paint.circle_filled(project(data.points.last().unwrap()), 4., p.bookmark);
        let aligned = sample.and_then(|r| {
            if let Ok(i) = data.points.binary_search_by_key(&r, |v| v.row) {
                return Some(data.points[i]);
            }
            if data.points.len() == data.count {
                return None;
            }
            let line = ix.all[r as usize] as usize;
            let hit = self.cursor.get(ui, ((id, axes.clone()), r), || {
                let (doc, keys) = (f.s.doc(f.id).unwrap().clone(), axes.clone());
                Job::start(move |_| {
                    let values = doc
                        .bag()?
                        .selected_attributes(line, &[&keys[0], &keys[1]])
                        .ok()?;
                    let xy = [
                        values.get(&keys[0])?.as_f64()?,
                        values.get(&keys[1])?.as_f64()?,
                    ];
                    Some(Point {
                        row: r,
                        xy,
                        segment: 0,
                    })
                })
            })?;
            *hit
        });
        if let Some(pt) = aligned.as_ref() {
            paint.circle_stroke(
                project(pt),
                6.,
                Stroke::new(2_f32, ui.visuals().text_color()),
            );
        }
        if let Some(pt) = nearest.or(aligned.as_ref()) {
            paint.text(
                rect.right_top() - vec2(5., -5.),
                Align2::RIGHT_TOP,
                format!(
                    "{}   X {:.5}   Y {:.5}",
                    short(ix.time(f.b, pt.row)),
                    pt.xy[0],
                    pt.xy[1]
                ),
                FontId::monospace(12.),
                ui.visuals().text_color(),
            );
        }
        if let Some(pt) = nearest {
            paint.circle_filled(project(pt), 4., p.accent_strong);
            if response.clicked() && !response.double_clicked() {
                return Some(pt.row);
            }
        }
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sampled_track_keeps_extremes_and_gaps() {
        let rows = (0..120_000u64)
            .map(|i| {
                let point = match i {
                    3 => r#"{"x":20,"y":2}"#,
                    4 => r#"{"x":1,"y":-5}"#,
                    50_000 => r#"{"x":0}"#,
                    _ => r#"{"x":1,"y":2}"#,
                };
                (1, i + 100, point)
            })
            .collect::<Vec<_>>();
        let s = crate::test_bag::custom("xy-many", &rows);
        let b = s.doc(0).unwrap().bag().unwrap();
        let ctl = ScanControl::default();
        let ix = Index::build(b, &ctl);
        let track = Track::read(&ix, b, 0, &["x".into(), "y".into()], &ctl);
        assert_eq!(track.extent, ([1., -5.], [20., 2.]));
        assert_eq!(track.gaps, 1);
        assert_eq!(track.count, 119_999);
        assert!(track.points.len() <= MAX_POINTS);
        assert_eq!(track.points.last().unwrap().row, 119_999);
        let i = track.points.partition_point(|p| p.row < 50_000);
        assert_ne!(track.points[i - 1].segment, track.points[i].segment);
    }
    #[test]
    fn unsorted_trajectory_keeps_original_rows_and_breaks() {
        let s = crate::test_bag::custom(
            "xy",
            &[
                (1, 200, r#"{"x":9,"y":4}"#),
                (1, 100, r#"{"x":1,"y":2}"#),
                (1, 150, r#"{"x":5}"#),
            ],
        );
        let b = s.doc(0).unwrap().bag().unwrap();
        let ctl = ScanControl::default();
        let ix = Index::build(b, &ctl);
        let track = Track::read(&ix, b, 0, &["x".into(), "y".into()], &ctl);
        assert_eq!((track.count, track.gaps), (2, 1));
        assert_eq!(track.bounds(), ([1., 2.], [9., 4.]));
        assert_eq!(track.points[1].row, 2);
        assert_ne!(track.points[1].segment, track.points[0].segment);
    }
}
