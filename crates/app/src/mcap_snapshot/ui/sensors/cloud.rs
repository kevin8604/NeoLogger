use super::{check, message_name, metadata, rows, Cdr, ScanControl, View};
use egui::{vec2, Align2, Color32, FontId, Mesh, PointerButton, Rect, Stroke, Ui, Vec2};
use std::f32::consts::FRAC_PI_2;

const MAX_POINTS: usize = 65536;
const MAX_FIELDS: usize = 128;

#[derive(Clone, Copy)]
struct Field<'a> {
    name: &'a str,
    offset: usize,
    kind: u8,
    count: usize,
}

impl Field<'_> {
    fn validate(self, step: usize) -> Result<(), String> {
        let size = match self.kind {
            1 | 2 | 11 => 1,
            3 | 4 => 2,
            5..=7 => 4,
            8..=10 => 8,
            _ => return Err(format!("不支持的 PointField 数据类型 {}", self.kind)),
        };
        if self.count == 0 || self.count > step.saturating_sub(self.offset) / size {
            return Err(format!("字段 {} 长度为零或越过 point_step", self.name));
        }
        Ok(())
    }

    // validate() bounds the complete array, including unaligned fields.
    fn read<const N: usize>(self, point: &[u8], big: bool) -> [u8; N] {
        let mut b: [u8; N] = point[self.offset..self.offset + N].try_into().unwrap();
        if big {
            b.reverse();
        }
        b
    }

    fn value(self, point: &[u8], big: bool) -> f64 {
        match self.kind {
            1 => point[self.offset] as i8 as f64,
            2 | 11 => point[self.offset] as f64,
            3 => i16::from_le_bytes(self.read(point, big)) as f64,
            4 => u16::from_le_bytes(self.read(point, big)) as f64,
            5 => i32::from_le_bytes(self.read(point, big)) as f64,
            6 => u32::from_le_bytes(self.read(point, big)) as f64,
            7 => f32::from_le_bytes(self.read(point, big)) as f64,
            8 => f64::from_le_bytes(self.read(point, big)),
            9 => i64::from_le_bytes(self.read(point, big)) as f64,
            10 => u64::from_le_bytes(self.read(point, big)) as f64,
            _ => unreachable!("validated PointField"),
        }
    }
}

#[derive(Clone, Copy)]
enum Rgb<'a> {
    Packed(Field<'a>),
    Channels([Field<'a>; 3]),
}

impl Rgb<'_> {
    fn color(self, point: &[u8], big: bool) -> Color32 {
        let [r, g, b] = match self {
            // PCL also stores 0xAARRGGBB as the *bits* of a FLOAT32.
            Self::Packed(field) => {
                let [b, g, r, _] = field.read(point, big);
                [r, g, b]
            }
            Self::Channels(fields) => fields.map(|f| f.value(point, big) as u8),
        };
        Color32::from_rgb(r, g, b)
    }
}

#[derive(Clone, Copy)]
struct Range {
    min: f64,
    max: f64,
}

impl Range {
    const EMPTY: Self = Self {
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
    };

    fn add(&mut self, v: f64) {
        if v.is_finite() {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
    }

    fn color(&self, v: f64) -> Color32 {
        if !v.is_finite() {
            return Color32::GRAY;
        }
        let t = if self.min < self.max {
            (v - self.min) / (self.max - self.min)
        } else {
            0.5
        };
        // Indigo through cyan to amber.
        let stops = [[78., 91., 238.], [25., 213., 202.], [255., 192., 64.]];
        let (i, a) = if t <= 0.5 {
            (0, t * 2.)
        } else {
            (1, t * 2. - 1.)
        };
        let channel = |n: usize| (stops[i][n] * (1. - a) + stops[i + 1][n] * a) as u8;
        Color32::from_rgb(channel(0), channel(1), channel(2))
    }
}

struct Point {
    xyz: [f64; 3],
    intensity: f64,
    distance: f64,
    rgb: Color32,
}

pub(super) struct Cloud {
    label: String,
    header: String,
    points: Vec<Point>,
    axes: [Range; 3],
    intensity: Range,
    distance: Range,
    has_rgb: bool,
}

pub(super) fn decode(
    schema: &str,
    data: &[u8],
    limit: usize,
    ctl: &ScanControl,
) -> Result<Cloud, String> {
    if message_name(schema)? != "PointCloud2" {
        return Err("需要 sensor_msgs/PointCloud2".into());
    }
    Cdr::message(data, |r| {
        let header = r.header()?;
        let height = r.word()?;
        let width = r.word()?;
        let fields = r.structures(|r| {
            let n = r.word()?;
            if n > MAX_FIELDS {
                return Err("PointField 数量超过 128".into());
            }
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n {
                fields.push(r.structure(|r| {
                    Ok(Field {
                        name: r.string()?,
                        offset: r.word()?,
                        kind: r.byte()?,
                        count: r.word()?,
                    })
                })?);
            }
            Ok(fields)
        })?;
        let big = r.flag()?;
        let step = r.word()?;
        let stride = r.word()?;
        let bytes = r.bytes()?;
        let dense = r.flag()?;
        rows(width, height, stride, step, bytes)?;
        for field in &fields {
            field.validate(step)?;
        }
        let find = |name: &str| {
            fields
                .iter()
                .copied()
                .find(|f| f.name.eq_ignore_ascii_case(name))
        };
        let axis = |name| {
            find(name)
                .filter(|f| f.count == 1 && f.kind != 11)
                .ok_or_else(|| format!("缺少有效的标量字段 {name}"))
        };
        let xyz = [axis("x")?, axis("y")?, axis("z")?];
        let intensity = find("intensity").or_else(|| find("i"));
        let rgb = match find("rgb").or_else(|| find("rgba")) {
            Some(f) if matches!(f.kind, 5..=7) => Some(Rgb::Packed(f)),
            Some(f) if f.kind == 2 && f.count >= 3 => {
                Some(Rgb::Channels([0, 1, 2].map(|i| Field {
                    offset: f.offset + i,
                    ..f
                })))
            }
            _ => match (find("r"), find("g"), find("b")) {
                (Some(r), Some(g), Some(b)) => Some(Rgb::Channels([r, g, b])),
                _ => None,
            },
        };

        let total = width * height; // bounded by the validated row layout
        let n = total.min(limit.clamp(1, MAX_POINTS));
        let mut points = Vec::with_capacity(n);
        let mut axes = [Range::EMPTY; 3];
        let mut strengths = Range::EMPTY;
        let mut distances = Range::EMPTY;
        for i in 0..n {
            if i % 512 == 0 {
                check(ctl)?;
                ctl.report(i, n);
            }
            // Spread samples over the whole organized cloud, excluding row padding.
            let index = (i as u64 * total as u64 / n as u64) as usize;
            let pos = index / width * stride + index % width * step;
            let p = &bytes[pos..pos + step];
            let xyz = xyz.map(|f| f.value(p, big));
            if !xyz.iter().all(|v| (*v as f32).is_finite()) {
                continue;
            }
            for (range, v) in axes.iter_mut().zip(xyz) {
                range.add(v);
            }
            let distance = xyz.iter().map(|x| x * x).sum::<f64>().sqrt();
            let intensity = intensity.map_or(f64::NAN, |f| f.value(p, big));
            strengths.add(intensity);
            distances.add(distance);
            points.push(Point {
                xyz,
                intensity,
                distance,
                rgb: rgb.map_or(Color32::GRAY, |c| c.color(p, big)),
            });
        }
        if points.is_empty() {
            return Err(format!("采样 {n} 点，没有有效的 XYZ 坐标"));
        }
        let order = if big { "BE" } else { "LE" };
        let label = format!(
            "{width} × {height} · 显示 {} / 采样 {n} · {order} · step={step} · row={stride}",
            points.len()
        );
        let names = fields
            .iter()
            .take(16)
            .map(|f| {
                format!(
                    "{}@{}",
                    f.name.chars().take(32).collect::<String>(),
                    f.offset
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let header = format!("{header} · dense={dense} · {names}");
        Ok(Cloud {
            label,
            header,
            points,
            axes,
            intensity: strengths,
            distance: distances,
            has_rgb: rgb.is_some(),
        })
    })
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Mode {
    #[default]
    Height,
    Distance,
    Intensity,
    Rgb,
}

struct Camera {
    yaw: f32,
    pitch: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            yaw: -0.65,
            pitch: 0.55,
        }
    }
}

impl Camera {
    fn projection(&self) -> impl Fn([f32; 3]) -> (Vec2, f32) {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        move |[x, y, z]| {
            let d = sy * x + cy * y;
            (vec2(cy * x - sy * y, -sp * d - cp * z), sp * z - cp * d)
        }
    }
}

pub(super) struct Viewer {
    view: View,
    camera: Camera,
    mode: Mode,
    limit: usize,
    size: f32,
}

impl Default for Viewer {
    fn default() -> Self {
        Self {
            view: View::default(),
            camera: Camera::default(),
            mode: Mode::default(),
            limit: 16384,
            size: 2.,
        }
    }
}

impl Viewer {
    pub fn controls(&mut self, ui: &mut Ui) -> usize {
        ui.horizontal_wrapped(|ui| {
            ui.label("采样上限");
            for k in [4, 16, 64] {
                ui.selectable_value(&mut self.limit, k * 1024, format!("{k}K"));
            }
            ui.label("点径");
            ui.add(
                egui::DragValue::new(&mut self.size)
                    .range(1.0..=8.0)
                    .speed(0.1),
            );
            if ui.button("俯视").clicked() {
                self.camera = Camera {
                    yaw: 0.,
                    pitch: FRAC_PI_2,
                };
                self.view = View::default();
            }
            if ui.button("复位").clicked() {
                self.camera = Camera::default();
                self.view = View::default();
            }
        });
        self.limit
    }

    pub fn draw(&mut self, ui: &mut Ui, cloud: &Cloud) {
        let has_intensity = cloud.intensity.min.is_finite();
        if (self.mode == Mode::Rgb && !cloud.has_rgb)
            || (self.mode == Mode::Intensity && !has_intensity)
        {
            self.mode = Mode::Height;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("着色");
            ui.selectable_value(&mut self.mode, Mode::Height, "高度");
            ui.selectable_value(&mut self.mode, Mode::Distance, "距离");
            ui.add_enabled_ui(has_intensity, |ui| {
                ui.selectable_value(&mut self.mode, Mode::Intensity, "强度")
            });
            ui.add_enabled_ui(cloud.has_rgb, |ui| {
                ui.selectable_value(&mut self.mode, Mode::Rgb, "RGB")
            });
            let range = match self.mode {
                Mode::Height => Some(cloud.axes[2]),
                Mode::Distance => Some(cloud.distance),
                Mode::Intensity => Some(cloud.intensity),
                Mode::Rgb => None,
            };
            if let Some(range) = range {
                ui.colored_label(range.color(range.min), format!("{:.2}", range.min));
                ui.label("→");
                ui.colored_label(range.color(range.max), format!("{:.2}", range.max));
            }
        });
        metadata(ui, &cloud.label, &cloud.header);
        ui.weak("左键旋转 · 右键平移 · 滚轮缩放 · 双击复位");
        let (rect, response) = self.view.canvas(ui, true);
        if response.double_clicked() {
            self.camera = Camera::default();
        }
        if response.dragged_by(PointerButton::Primary) {
            let delta = response.drag_delta() * 0.01;
            self.camera.yaw += delta.x;
            self.camera.pitch = (self.camera.pitch + delta.y).clamp(-FRAC_PI_2, FRAC_PI_2);
        }
        if !ui.is_rect_visible(rect) {
            return;
        }
        let project = self.camera.projection();
        let center = cloud.axes.map(|r| (r.min + r.max) * 0.5);
        let span = cloud.axes.iter().map(|r| r.max - r.min).fold(0., f64::max);
        let origin = rect.center() + self.view.pan;
        let scale = rect.width().min(rect.height()) * 0.78 * self.view.zoom;
        let mut visible = Vec::with_capacity(cloud.points.len());
        for p in &cloud.points {
            let local = std::array::from_fn(|i| {
                ((p.xyz[i] - center[i]) / span.max(f64::MIN_POSITIVE)) as f32
            });
            let (xy, z) = project(local);
            let pos = origin + xy * scale;
            if rect.contains(pos) {
                let color = match self.mode {
                    Mode::Height => cloud.axes[2].color(p.xyz[2]),
                    Mode::Intensity => cloud.intensity.color(p.intensity),
                    Mode::Distance => cloud.distance.color(p.distance),
                    Mode::Rgb => p.rgb,
                };
                visible.push((z, pos, color));
            }
        }
        // Back-to-front in one mesh, without an egui shape per point.
        visible.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut mesh = Mesh::default();
        mesh.reserve_vertices(4 * visible.len());
        mesh.reserve_triangles(2 * visible.len());
        for (_, pos, color) in visible {
            mesh.add_colored_rect(Rect::from_center_size(pos, Vec2::splat(self.size)), color);
        }
        let painter = ui.painter_at(rect);
        painter.add(mesh);
        let base = rect.left_bottom() + vec2(40., -40.);
        for (dir, label, color) in [
            ([1., 0., 0.], "X", Color32::LIGHT_RED),
            ([0., 1., 0.], "Y", Color32::LIGHT_GREEN),
            ([0., 0., 1.], "Z", Color32::LIGHT_BLUE),
        ] {
            let axis = project(dir).0;
            painter.line_segment([base, base + axis * 24.], Stroke::new(1.5_f32, color));
            painter.text(
                base + axis * 32.,
                Align2::CENTER_CENTER,
                label,
                FontId::monospace(12.),
                color,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Wire, CLOUD};
    use super::*;

    #[test]
    fn unaligned_fields_row_padding_packed_float_rgb_and_sampling() {
        let fields = [
            ("z", 0, 3, 1),
            ("x", 3, 7, 1),
            ("rgba", 7, 7, 1),
            ("intensity", 11, 2, 1),
            ("y", 12, 8, 1),
        ];
        for (tag, big) in [(0, false), (7, true), (8, false), (9, true)] {
            let mut data = Vec::new();
            for i in 0..4 {
                data.extend(if big {
                    (-2i16).to_be_bytes()
                } else {
                    (-2i16).to_le_bytes()
                });
                data.push(0);
                let x = if i == 1 { f32::NAN } else { i as f32 };
                data.extend(if big {
                    x.to_be_bytes()
                } else {
                    x.to_le_bytes()
                });
                data.extend(if big {
                    [255, 200, 30, 10]
                } else {
                    [10, 30, 200, 255]
                });
                data.push(42);
                data.extend(if big {
                    3.5f64.to_be_bytes()
                } else {
                    3.5f64.to_le_bytes()
                });
                if i % 2 == 1 {
                    data.extend([77; 5]);
                }
            }
            let wire = Wire::cloud(tag, &fields, big, 20, 45, &data);
            let read = |n| {
                decode(
                    "cdr2/sensor_msgs/msg/PointCloud2",
                    &wire,
                    n,
                    &ScanControl::default(),
                )
                .unwrap()
            };
            let cloud = read(100);
            assert_eq!(cloud.points.len(), 3);
            assert_eq!(cloud.points[1].xyz, [2., 3.5, -2.]);
            assert_eq!(cloud.points[1].intensity, 42.);
            assert_eq!(cloud.points[1].rgb, Color32::from_rgb(200, 30, 10));
            assert_eq!(read(2).points.len(), 2);
        }
    }

    #[test]
    fn rejects_invalid_fields_and_strides() {
        let valid = [("x", 0, 2, 1), ("y", 1, 2, 1), ("z", 2, 2, 1)];
        let rejects = |fields: &[_], stride| {
            let wire = Wire::cloud(1, fields, false, 3, stride, &[0; 12]);
            assert!(decode(CLOUD, &wire, 16, &ScanControl::default()).is_err());
        };
        rejects(&valid[..2], 6);
        rejects(&valid, 5);
        for field in [
            ("x", u32::MAX, 2, 1),
            ("x", 0, 8, 1),
            ("x", 0, 0, 1),
            ("x", 0, 2, 0),
            ("x", 0, 2, u32::MAX),
        ] {
            rejects(&[field, valid[1], valid[2]], 6);
        }
    }
}
