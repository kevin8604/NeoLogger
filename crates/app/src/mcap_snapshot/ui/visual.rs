//! Optional MCAP tools use the inspector's clock and alignment, but each
//! keeps its own source. Physical file lines never double as timeline rows.
use super::sensors::Sensors;
use super::*;
mod path;
mod pose;
const TRAIL: usize = 0;
const IMAGE: usize = 1;
const CLOUD: usize = 2;
const POSE: usize = 3;
const TITLES: [&str; 4] = ["二维轨迹", "图像预览", "PointCloud2 点云", "姿态转换"];

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::mcap_snapshot) struct Options {
    sources: [Option<Field>; 4],
    axes: [String; 2],
    quaternion: String,
    #[serde(skip)]
    pub(super) open: [bool; 4],
}
#[derive(Default)]
pub(in crate::mcap_snapshot) struct Runtime {
    path: path::Viewer,
    pose: pose::Viewer,
    image: Sensors,
    cloud: Sensors,
}
impl Runtime {
    fn release(&mut self, k: usize) {
        match k {
            TRAIL => self.path = Default::default(),
            POSE => self.pose = Default::default(),
            IMAGE => self.image = Default::default(),
            _ => self.cloud = Default::default(),
        }
    }
}

fn default_path(t: &str, pose: bool) -> String {
    let name = t.rsplit('/').next().unwrap_or("");
    let prefix = match (name, pose) {
        ("Odometry", false) => "pose.pose.position.",
        ("Odometry", true) => "pose.pose.orientation.",
        ("PoseStamped" | "PoseWithCovariance", false) => "pose.position.",
        ("PoseStamped" | "PoseWithCovariance", true) => "pose.orientation.",
        ("Pose", false) => "position.",
        ("Pose", true) | ("Imu", true) => "orientation.",
        ("TransformStamped", false) => "transform.translation.",
        ("TransformStamped", true) => "transform.rotation.",
        ("Transform", false) => "translation.",
        ("Transform", true) => "rotation.",
        ("PointStamped", false) => "point.",
        _ => "",
    };
    prefix.to_owned()
}

fn schema<'a>(f: &'a Frame, id: usize) -> &'a str {
    let first = f.ix.streams[id].rows[0];
    f.b.schema_name(f.ix.all[first as usize] as usize)
}
fn suitable(kind: usize, name: &str) -> bool {
    let name = name.rsplit('/').next().unwrap_or_default();
    match kind {
        IMAGE => matches!(name, "Image" | "CompressedImage"),
        CLOUD => name == "PointCloud2",
        POSE => matches!(
            name,
            "Quaternion"
                | "Imu"
                | "Transform"
                | "TransformStamped"
                | "Odometry"
                | "Pose"
                | "PoseStamped"
                | "PoseWithCovariance"
        ),
        _ => matches!(
            name,
            "Point"
                | "PointStamped"
                | "Vector3"
                | "Transform"
                | "TransformStamped"
                | "Pose"
                | "Odometry"
                | "PoseStamped"
                | "PoseWithCovariance"
        ),
    }
}
impl Panel {
    pub(super) fn visual_menu(&mut self, ui: &mut Ui) {
        ui.menu_button("可视化", |ui| {
            for (k, name) in TITLES.iter().enumerate() {
                if ui.checkbox(&mut self.visuals.open[k], *name).changed() {
                    if !self.visuals.open[k] {
                        self.data.visuals.release(k);
                    }
                    ui.close_menu();
                }
            }
        })
        .response
        .on_hover_text("二维轨迹、图像、点云、四元数与欧拉角");
    }
    fn choose_source(&mut self, f: &Frame, k: usize, id: usize) {
        let s = &f.ix.streams[id];
        let key = Field {
            node: s.node.clone(),
            topic: s.topic.clone(),
            name: String::new(),
        };
        self.data.visuals.release(k);
        if k == TRAIL || k == POSE {
            let mut base = default_path(schema(f, id), k == POSE);
            if let Some(snap) = f.snap {
                let fields = || {
                    snap.cells
                        .iter()
                        .filter(|c| {
                            c.field.node == s.node
                                && c.field.topic == s.topic
                                && c.value.as_ref().is_some_and(Value::is_number)
                        })
                        .map(|c| c.field.name.as_str())
                };
                let suffix = if k == POSE { "w" } else { "y" };
                if let Some(prefix) = fields()
                    .filter_map(|v| v.strip_suffix('x'))
                    .find(|p| fields().any(|v| v.strip_prefix(*p) == Some(suffix)))
                {
                    base = prefix.into();
                }
            }
            if k == POSE {
                self.visuals.quaternion = base;
            } else {
                self.visuals.axes = [format!("{base}x"), format!("{base}y")];
            }
        }
        self.visuals.sources[k] = Some(key);
    }
    pub(super) fn visual_actions(&mut self, ui: &mut Ui, f: &Frame, c: &Cell) {
        let Some(id) = f.ix.stream(&c.field) else {
            return;
        };
        ui.menu_button("可视化", |ui| {
            if c.value.as_ref().is_some_and(Value::is_number) {
                for (i, title) in ["设为轨迹 X", "设为轨迹 Y"].iter().enumerate() {
                    if ui.button(*title).clicked() {
                        if self.visuals.sources[TRAIL]
                            .as_ref()
                            .and_then(|s| f.ix.stream(s))
                            != Some(id)
                        {
                            self.choose_source(f, TRAIL, id);
                        }
                        self.visuals.axes[i] = c.field.name.clone();
                        self.visuals.open[TRAIL] = true;
                        ui.close_menu();
                    }
                }
                if let Some(prefix) = c.field.name.strip_suffix(['x', 'y', 'z', 'w']) {
                    if ui.button("读取该四元数").clicked() {
                        self.choose_source(f, POSE, id);
                        self.visuals.quaternion = prefix.to_owned();
                        self.visuals.open[POSE] = true;
                        ui.close_menu();
                    }
                }
            }
            for k in [IMAGE, CLOUD] {
                if ui.button(TITLES[k]).clicked() {
                    self.choose_source(f, k, id);
                    self.visuals.open[k] = true;
                    ui.close_menu();
                }
            }
        });
    }
    pub(in crate::mcap_snapshot) fn visual_windows(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        ix: Arc<Index>,
    ) {
        for (k, title) in TITLES.iter().enumerate() {
            if !self.visuals.open[k] {
                continue;
            }
            let mut open = true;
            egui::Window::new(*title)
                .id(ui.id().with(("visual", k)))
                .open(&mut open)
                .default_size(if k == POSE {
                    vec2(480., 270.)
                } else {
                    vec2(620., 430.)
                })
                .min_width(300.)
                .show(ui.ctx(), |ui| {
                    let source = self.visuals.sources[k].as_ref().and_then(|v| ix.stream(v));
                    let mut id = source.unwrap_or_else(|| {
                        let owner = ix.owner[self.row as usize] as usize;
                        (0..ix.streams.len())
                            .max_by_key(|&id| {
                                (
                                    suitable(k, schema(f, id)),
                                    ix.streams[id].node == self.node,
                                    id == owner,
                                )
                            })
                            .unwrap_or(owner)
                    });
                    ui.horizontal_wrapped(|ui| {
                        let s = &ix.streams[id];
                        egui::ComboBox::from_id_salt("stream")
                            .width((ui.available_width() - 115.).clamp(145., 460.))
                            .selected_text(format!("{} · {}", s.node, s.topic))
                            .show_ui(ui, |ui| {
                                for (i, s) in ix.streams.iter().enumerate() {
                                    let tag = if suitable(k, schema(f, i)) {
                                        "● "
                                    } else {
                                        ""
                                    };
                                    ui.selectable_value(
                                        &mut id,
                                        i,
                                        format!("{tag}{} · {}", s.node, s.topic),
                                    )
                                    .on_hover_text(schema(f, i));
                                }
                            });
                        if ui.small_button("当前消息").clicked() {
                            id = ix.owner[self.row as usize] as usize;
                        }
                    });
                    if source != Some(id) {
                        self.choose_source(f, k, id);
                    }
                    let rows = &ix.streams[id].rows;
                    let sample = ix.sample(f.b, id, self.row, self.align).map(|at| rows[at]);
                    let mut target = None;
                    ui.horizontal_wrapped(|ui| {
                        let prev = rows
                            .partition_point(|&r| r < self.row)
                            .checked_sub(1)
                            .map(|i| rows[i]);
                        let next = rows.get(rows.partition_point(|&r| r <= self.row)).copied();
                        for (name, to) in [("上帧", prev), ("下帧", next)] {
                            if ui
                                .add_enabled(to.is_some(), egui::Button::new(name).small())
                                .clicked()
                            {
                                target = to;
                            }
                        }
                        if let Some(r) = sample {
                            ui.weak(format!(
                                "{} · {} · {}",
                                clock_name(ix.clock),
                                stamp(ix.time(f.b, r)),
                                schema(f, id)
                            ));
                        } else {
                            ui.weak("当前时间无匹配采样");
                        }
                    });
                    let line = sample.map(|r| ix.all[r as usize] as usize);
                    let rt = &mut self.data.visuals;
                    match k {
                        TRAIL => {
                            let seek = rt.path.show(ui, f, &ix, id, &mut self.visuals.axes, sample);
                            target = seek.or(target);
                        }
                        POSE => rt.pose.show(ui, f, line, &mut self.visuals.quaternion),
                        _ => {
                            if let Some(line) = line {
                                let sensor = if k == CLOUD {
                                    &mut rt.cloud
                                } else {
                                    &mut rt.image
                                };
                                sensor.show(ui, f, line, k == CLOUD);
                            } else {
                                rt.release(k);
                            }
                        }
                    }
                    if let Some(r) = target {
                        self.mode = Mode::All;
                        self.jump(r);
                    }
                });
            self.visuals.open[k] = open;
            if !open {
                self.data.visuals.release(k);
            }
        }
    }
}
