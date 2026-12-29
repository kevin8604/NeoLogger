//! Independent, single-frame previews for the two sensor windows.
mod cdr;
mod cloud;
mod picture;
#[cfg(test)]
mod tests;

use super::{Cache, Frame, Job};
use cdr::Cdr;
use egui::{vec2, Color32, Rect, Sense, Ui, Vec2};
use neolog_core::{mcap::McapPayloadKind, session::ScanControl};

const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(in crate::mcap_snapshot) struct Sensors {
    images: Stream<picture::Picture>,
    image_view: View,
    clouds: Stream<cloud::Cloud>,
    cloud_view: cloud::Viewer,
}

impl Sensors {
    pub(in crate::mcap_snapshot) fn show(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        line: usize,
        cloud: bool,
    ) {
        if cloud {
            let limit = self.cloud_view.controls(ui);
            if let Some(points) = self.clouds.get(ui, f, line, limit, cloud::decode) {
                self.cloud_view.draw(ui, points);
            }
        } else {
            let side = ui.input(|i| i.max_texture_side);
            if let Some(image) = self.images.get(ui, f, line, side, picture::decode) {
                image.draw(ui, &mut self.image_view);
            }
        }
    }
}

// Generation is unique across bags. The third component is either the sample
// budget or the renderer's texture limit. Camera changes never restart a job.
type Key = (u64, usize, usize);
struct Stream<T>(Cache<Key, Result<T, String>>);

impl<T> Default for Stream<T> {
    fn default() -> Self {
        Self(Cache {
            key: None,
            job: None,
            data: None,
            error: None,
        })
    }
}

impl<T: Send + 'static> Stream<T> {
    fn get(
        &mut self,
        ui: &mut Ui,
        f: &Frame,
        line: usize,
        limit: usize,
        decode: fn(&str, &[u8], usize, &ScanControl) -> Result<T, String>,
    ) -> Option<&T> {
        let key = (f.b.generation(), line, limit);
        self.0.get(ui, key, || {
            let doc = f.s.doc(f.id).cloned();
            Job::start(move |ctl| {
                let bag = doc.as_ref().and_then(|d| d.bag()).ok_or("录包不可用")?;
                if bag.payload_kind(line) != Some(McapPayloadKind::Message) {
                    return Err("此行不是 MCAP 消息".into());
                }
                check(&ctl)?;
                let (payload, size) = bag.payload_prefix(line, MAX_PAYLOAD)?;
                check(&ctl)?;
                if size > MAX_PAYLOAD {
                    return Err(format!("消息过大（{size} 字节），预览上限为 64 MiB"));
                }
                decode(&payload.media_type, &payload.data, limit, &ctl)
            })
        });
        self.0.status(ui, "正在解码…");
        match self.0.data.as_deref()? {
            Ok(value) => Some(value),
            Err(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                None
            }
        }
    }
}

fn check(ctl: &ScanControl) -> Result<(), String> {
    if ctl.cancelled() {
        Err("预览已取消".into())
    } else {
        Ok(())
    }
}

fn message_name(schema: &str) -> Result<&str, String> {
    // McapBag combines channel.encoding and the ROS schema in media_type.
    // The actual wire representation is specified by the encapsulation.
    let schema = match schema.split_once('/') {
        Some((encoding, rest))
            if ["cdr", "cdr2", "xcdr2"]
                .iter()
                .any(|s| encoding.eq_ignore_ascii_case(s)) =>
        {
            rest
        }
        _ => schema,
    };
    for prefix in [
        "sensor_msgs/msg/",
        "sensor_msgs/",
        "sensor_msgs::msg::dds_::",
        "sensor_msgs::msg::",
    ] {
        if let Some(name) = schema.strip_prefix(prefix) {
            return Ok(name.trim_end_matches('_'));
        }
    }
    Err("仅支持 ROS 2 sensor_msgs 消息".into())
}

fn rows(
    width: usize,
    height: usize,
    stride: usize,
    step: usize,
    bytes: &[u8],
) -> Result<(), String> {
    if width == 0 || height == 0 || step == 0 {
        return Err("宽、高和元素步长必须大于零".into());
    }
    if width.checked_mul(step).is_none_or(|n| n > stride)
        || height.checked_mul(stride) != Some(bytes.len())
    {
        return Err("宽高、行步长与 data 长度不匹配".into());
    }
    Ok(())
}

fn metadata(ui: &mut Ui, label: &str, detail: &str) {
    ui.add(egui::Label::new(label).truncate())
        .on_hover_text(label);
    ui.add(egui::Label::new(egui::RichText::new(detail).weak()).truncate())
        .on_hover_text(detail);
}

struct View {
    zoom: f32,
    pan: Vec2,
}

impl Default for View {
    fn default() -> Self {
        Self {
            zoom: 1.,
            pan: Vec2::ZERO,
        }
    }
}

impl View {
    fn canvas(&mut self, ui: &mut Ui, orbit: bool) -> (Rect, egui::Response) {
        let (rect, response) = ui.allocate_exact_size(
            ui.available_size().max(vec2(1., 1.)),
            Sense::click_and_drag(),
        );
        ui.painter()
            .rect_filled(rect, 2., Color32::from_rgb(19, 23, 30));
        if response.double_clicked() {
            *self = Self::default();
        }
        if response.dragged() && (!orbit || !response.dragged_by(egui::PointerButton::Primary)) {
            self.pan += response.drag_delta();
        }
        if let Some(p) = response.hover_pos() {
            let factor = ui.input(|i| (i.smooth_scroll_delta.y * 0.004).exp() * i.zoom_delta());
            let prev = self.zoom;
            self.zoom = (prev * factor).clamp(0.05, 128.);
            // Keep the world point under the pointer stationary.
            self.pan += (p - rect.center() - self.pan) * (1. - self.zoom / prev);
        }
        (rect, response)
    }
}
