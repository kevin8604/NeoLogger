use super::*;

// Hamilton quaternion (x,y,z,w), right-handed Rz(yaw) Ry(pitch) Rx(roll).
fn normalize(q: [f64; 4]) -> Option<[f64; 4]> {
    let scale = q.iter().map(|v| v.abs()).fold(0., f64::max);
    if scale == 0. || q.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let q = q.map(|v| v / scale);
    let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    Some(q.map(|v| v / norm))
}
fn angles([x, y, z, w]: [f64; 4]) -> ([f64; 3], bool) {
    let s = 2. * (w * y - z * x);
    if s.abs() >= 1. - 1e-12 {
        let yaw = 2. * z.atan2(w);
        (
            [
                0.,
                std::f64::consts::FRAC_PI_2.copysign(s),
                yaw.sin().atan2(yaw.cos()),
            ],
            true,
        )
    } else {
        (
            [
                (2. * (w * x + y * z)).atan2(1. - 2. * (x * x + y * y)),
                s.asin(),
                (2. * (w * z + x * y)).atan2(1. - 2. * (y * y + z * z)),
            ],
            false,
        )
    }
}
fn quaternion(rpy: [f64; 3]) -> [f64; 4] {
    let [(sr, cr), (sp, cp), (sy, cy)] = rpy.map(|v| (v * 0.5).sin_cos());
    [
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
        cr * cp * cy + sr * sp * sy,
    ]
}
fn read(b: &McapBag, line: usize, prefix: &str) -> Result<[f64; 4], String> {
    let keys = ["x", "y", "z", "w"].map(|s| format!("{prefix}{s}"));
    let values = b.selected_attributes(line, &keys.each_ref().map(String::as_str))?;
    let mut q = [0.; 4];
    for (i, key) in keys.iter().enumerate() {
        q[i] = values
            .get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("缺少数值 {key}"))?;
    }
    Ok(q)
}
type Rotation = Result<[f64; 4], String>;
pub(super) struct Viewer {
    live: bool,
    radians: bool,
    q: [f64; 4],
    rpy: [f64; 3],
    cache: Cache<(usize, String), Option<Rotation>>,
}
impl Default for Viewer {
    fn default() -> Self {
        Self {
            live: true,
            radians: false,
            q: [0., 0., 0., 1.],
            rpy: [0.; 3],
            cache: Default::default(),
        }
    }
}
impl Viewer {
    pub fn show(&mut self, ui: &mut Ui, f: &Frame, line: Option<usize>, prefix: &mut String) {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.live, "跟随时间轴");
            ui.label("路径前缀");
            ui.add(
                egui::TextEdit::singleline(prefix)
                    .hint_text("如 pose.orientation.")
                    .desired_width(185.),
            );
            if ui.small_button("单位姿态").clicked() {
                self.live = false;
                self.q = [0., 0., 0., 1.];
            }
        });
        ui.weak("右手系 · ZYX 偏航、俯仰、滚转 · 前缀后拼接 x / y / z / w");
        if self.live {
            let Some(line) = line else { return };
            let Some(result) = self.cache.get(ui, (line, prefix.clone()), || {
                let doc = f.s.doc(f.id).unwrap().clone();
                let name = prefix.clone();
                Job::start(move |_| Some(read(doc.bag().unwrap(), line, &name)))
            }) else {
                self.cache.status(ui, "读取姿态");
                return;
            };
            match result.as_ref() {
                Some(Ok(q)) => self.q = *q,
                Some(Err(e)) => {
                    ui.colored_label(alarm(), e);
                    ui.weak("可右键四元数分量读取，或关闭跟随手动转换。");
                    return;
                }
                _ => return,
            }
        } else {
            self.cache = Default::default();
        }
        ui.separator();
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            for (label, v) in ["x", "y", "z", "w"].into_iter().zip(&mut self.q) {
                ui.label(label);
                changed |= ui
                    .add_enabled(
                        !self.live,
                        egui::DragValue::new(v)
                            .speed(0.002)
                            .min_decimals(5)
                            .max_decimals(12),
                    )
                    .changed();
            }
        });
        let norm = normalize(self.q);
        if norm.is_none() {
            ui.colored_label(alarm(), "四元数必须非零且各分量有限");
            return;
        }
        let (rpy, singular) = angles(norm.unwrap_or([0., 0., 0., 1.]));
        if self.live
            || changed
            || quaternion(self.rpy)
                .iter()
                .zip(self.q)
                .any(|(a, b)| (a - b).abs() > 1e-10)
        {
            self.rpy = rpy;
        }
        ui.horizontal(|ui| {
            ui.label("欧拉角");
            ui.selectable_value(&mut self.radians, false, "度");
            ui.selectable_value(&mut self.radians, true, "弧度");
            if singular {
                ui.colored_label(alarm(), "万向锁 · 反算时取滚转角为 0");
            }
        });
        let mut euler = if self.radians {
            self.rpy
        } else {
            self.rpy.map(f64::to_degrees)
        };
        let mut edited = false;
        ui.horizontal_wrapped(|ui| {
            for (label, v) in ["Roll", "Pitch", "Yaw"].into_iter().zip(&mut euler) {
                ui.label(label);
                edited |= ui
                    .add_enabled(
                        !self.live,
                        egui::DragValue::new(v)
                            .speed(if self.radians { 0.005 } else { 0.2 })
                            .min_decimals(4)
                            .max_decimals(10),
                    )
                    .changed();
            }
        });
        if edited {
            self.rpy = if self.radians {
                euler
            } else {
                euler.map(f64::to_radians)
            };
            self.q = quaternion(self.rpy);
        }
        if let Some(q) = normalize(self.q) {
            ui.monospace(format!(
                "归一化 [{:.6}, {:.6}, {:.6}, {:.6}]",
                q[0], q[1], q[2], q[3]
            ));
            ui.horizontal(|ui| {
                if ui.button("复制四元数").clicked() {
                    ui.ctx().copy_text(serde_json::json!(q).to_string());
                }
                if ui.button("复制欧拉角").clicked() {
                    ui.ctx().copy_text(serde_json::json!(euler).to_string());
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_including_singularities() {
        assert!(normalize([0.; 4]).is_none());
        assert!(normalize([f64::NAN; 4]).is_none());
        for pitch in [-90., -35., 0., 36., 90.] {
            let q = quaternion([20., pitch, 110.].map(f64::to_radians));
            let (rpy, singular) = angles(normalize(q.map(|v| v * 4.)).unwrap());
            assert_eq!(singular, pitch.abs() == 90.);
            let dot: f64 = q.iter().zip(quaternion(rpy)).map(|(x, y)| x * y).sum();
            assert!((dot.abs() - 1.).abs() < 1e-10);
        }
    }
}
