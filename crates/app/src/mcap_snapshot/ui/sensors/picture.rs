use super::{check, message_name, metadata, rows, Cdr, ScanControl, View};
use egui::{pos2, vec2, Color32, ColorImage, Rect, TextureHandle, TextureOptions, Ui};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use std::{
    io::Cursor,
    sync::{Arc, OnceLock},
};

const MAX_SIDE: u32 = 16384;
const MAX_PIXELS: usize = 16 * 1024 * 1024;
const MAX_TEXTURE_PIXELS: usize = 4 * 1024 * 1024;

pub(super) struct Picture {
    label: String,
    header: String,
    size: [usize; 2],
    pixels: Arc<ColorImage>,
    // Texture lifetime follows this exact decoded frame, even on a cache
    // replacement that finishes before the first poll.
    texture: OnceLock<TextureHandle>,
}

pub(super) fn decode(
    schema: &str,
    data: &[u8],
    side: usize,
    ctl: &ScanControl,
) -> Result<Picture, String> {
    let name = message_name(schema)?;
    Cdr::message(data, |r| {
        let header = r.header()?;
        check(ctl)?;
        let decoded;
        let (size, encoding, big, stride, bytes, info) = match name {
            "Image" => {
                let h = r.word()?;
                let w = r.word()?;
                let enc = r.string()?;
                let be = r.flag()?;
                let step = r.word()?;
                let bytes = r.bytes()?;
                let order = if be { "BE" } else { "LE" };
                (
                    [w, h],
                    enc,
                    be,
                    step,
                    bytes,
                    format!("{enc} {order} · step={step}"),
                )
            }
            "CompressedImage" => {
                let format = r.string()?;
                let bytes = r.bytes()?;
                let codec = match image::guess_format(bytes) {
                    Ok(fmt @ (ImageFormat::Jpeg | ImageFormat::Png)) => fmt,
                    _ => return Err("CompressedImage 仅支持 JPEG / PNG 数据".into()),
                };
                decoded = decompress(bytes, codec, ctl)?;
                let w = decoded.width() as usize;
                let h = decoded.height() as usize;
                let (enc, step) = match decoded {
                    DynamicImage::ImageLuma8(_) => ("mono8", 1),
                    DynamicImage::ImageLuma16(_) => ("mono16", 2),
                    DynamicImage::ImageRgb8(_) => ("rgb8", 3),
                    _ => ("rgba8", 4),
                };
                (
                    [w, h],
                    enc,
                    cfg!(target_endian = "big"),
                    w * step,
                    decoded.as_bytes(),
                    format!("{codec:?} · {} B · {format}", bytes.len()),
                )
            }
            _ => return Err("需要 sensor_msgs/Image 或 CompressedImage".into()),
        };
        let [w, h] = size;
        dimensions(w, h)?;
        let enc = encoding.to_ascii_lowercase();
        let step = match enc.as_str() {
            "mono8" | "8uc1" => 1,
            "mono16" | "16uc1" => 2,
            "rgb8" | "bgr8" | "8uc3" => 3,
            "rgba8" | "bgra8" | "8uc4" | "32fc1" => 4,
            "rgb16" | "bgr16" => 6,
            "rgba16" | "bgra16" => 8,
            _ => return Err(format!("不支持图像编码 {encoding}")),
        };
        rows(w, h, stride, step, bytes)?;
        if side == 0 {
            return Err("纹理尺寸限制为零".into());
        }
        let mut skip = w.max(h).div_ceil(side);
        while w.div_ceil(skip) * h.div_ceil(skip) > MAX_TEXTURE_PIXELS {
            skip += 1;
        }
        let output = [w.div_ceil(skip), h.div_ceil(skip)];
        let mut label = format!("{w} × {h} · {info}");
        if skip > 1 {
            label.push_str(&format!(" · 预览 1/{skip}"));
        }

        let bgr = enc.starts_with("bgr") || matches!(enc.as_str(), "8uc3" | "8uc4");
        let depth = matches!(enc.as_str(), "32fc1" | "16uc1");
        let scalar = |p: &[u8]| -> f64 {
            if step == 2 {
                let b = [p[0], p[1]];
                f64::from(if big {
                    u16::from_be_bytes(b)
                } else {
                    u16::from_le_bytes(b)
                })
            } else {
                let b = [p[0], p[1], p[2], p[3]];
                f64::from(if big {
                    f32::from_be_bytes(b)
                } else {
                    f32::from_le_bytes(b)
                })
            }
        };
        // Iterate only selected pixels. Never interpret trailing row padding.
        let samples = || {
            bytes
                .chunks_exact(stride)
                .step_by(skip)
                .map(|row| row[..w * step].chunks_exact(step).step_by(skip))
        };
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        if depth {
            for row in samples() {
                check(ctl)?;
                for v in row.map(scalar).filter(|v| v.is_finite() && *v > 0.) {
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
            if !lo.is_finite() {
                return Err("无有效的正深度值".into());
            }
            label.push_str(&format!(" · 深度 {lo} – {hi}"));
        }
        let mut pixels = Vec::with_capacity(output[0] * output[1]);
        for (y, row) in samples().enumerate() {
            check(ctl)?;
            ctl.report(y, output[1]);
            pixels.extend(row.map(|p| {
                if depth {
                    let v = scalar(p);
                    let gray = if !v.is_finite() || v <= 0. {
                        0
                    } else if lo == hi {
                        255
                    } else {
                        1 + (254. * ((v - lo) / (hi - lo))) as u8
                    };
                    return Color32::from_gray(gray);
                }
                // Display the high byte of each 16-bit channel.
                let wide = enc.ends_with("16");
                let channel = |i: usize| p[if wide { 2 * i + usize::from(!big) } else { i }];
                if step <= 2 {
                    return Color32::from_gray(channel(0));
                }
                let (r, b) = if bgr { (2, 0) } else { (0, 2) };
                let a = if step == 4 || step == 8 {
                    channel(3)
                } else {
                    255
                };
                Color32::from_rgba_unmultiplied(channel(r), channel(1), channel(b), a)
            }));
        }
        Ok(Picture {
            label,
            header,
            size,
            pixels: Arc::new(ColorImage {
                size: output,
                pixels,
            }),
            texture: OnceLock::new(),
        })
    })
}

fn dimensions(w: usize, h: usize) -> Result<(), String> {
    if w == 0 || h == 0 || w.max(h) > MAX_SIDE as usize || w * h > MAX_PIXELS {
        return Err(format!("无效或过大的图像尺寸 {w} × {h}（上限 16 Mi 像素）"));
    }
    Ok(())
}

fn decompress(bytes: &[u8], codec: ImageFormat, ctl: &ScanControl) -> Result<DynamicImage, String> {
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("压缩图像超过 16 MiB".into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(64 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), codec);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|e| format!("图像头错误：{e}"))?;
    let (w, h) = decoder.dimensions();
    dimensions(w as usize, h as usize)?;
    if decoder.total_bytes() > 64 * 1024 * 1024 {
        return Err("图像解压后超过 64 MiB".into());
    }
    check(ctl)?;
    let image = DynamicImage::from_decoder(decoder).map_err(|e| format!("图像解码失败：{e}"))?;
    check(ctl)?;
    Ok(match image {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_) | DynamicImage::ImageRgb8(_) => {
            image
        }
        other => DynamicImage::ImageRgba8(other.into_rgba8()),
    })
}

impl Picture {
    pub fn draw(&self, ui: &mut Ui, view: &mut View) {
        metadata(ui, &self.label, &self.header);
        ui.horizontal_wrapped(|ui| {
            if ui.button("适应窗口").clicked() {
                *view = View::default();
            }
            ui.weak(format!(
                "{:.0}% · 滚轮缩放 · 拖动平移 · 双击复位",
                view.zoom * 100.
            ));
        });
        let (rect, response) = view.canvas(ui, false);
        if !ui.is_rect_visible(rect) {
            return;
        }
        let texture = self.texture.get_or_init(|| {
            ui.ctx()
                .load_texture("ROS Image", self.pixels.clone(), TextureOptions::NEAREST)
        });
        let size = vec2(self.size[0] as f32, self.size[1] as f32);
        let scale = (rect.width() / size.x).min(rect.height() / size.y) * view.zoom;
        let dst = Rect::from_center_size(rect.center() + view.pan, size * scale);
        let painter = ui.painter_at(rect);
        painter.image(
            texture.id(),
            dst,
            Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            Color32::WHITE,
        );
        if let Some(p) = response.hover_pos().filter(|p| dst.contains(*p)) {
            let xy = (p - dst.min) / scale;
            response.on_hover_text_at_pointer(format!(
                "x={}  y={}",
                (xy.x as usize).min(self.size[0] - 1),
                (xy.y as usize).min(self.size[1] - 1)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Wire, IMAGE};
    use super::*;

    fn raw(data: &[u8]) -> Result<Picture, String> {
        decode(IMAGE, data, 4096, &ScanControl::default())
    }

    #[test]
    fn padded_bgr_and_opposite_byte_order_mono16() {
        let data = Wire::image(
            0,
            "bgr8",
            false,
            7,
            &[3, 2, 1, 6, 5, 4, 255, 9, 8, 7, 12, 11, 10, 255],
        );
        let p = raw(&data).unwrap();
        assert_eq!(p.pixels.pixels[0], Color32::from_rgb(1, 2, 3));
        assert_eq!(p.pixels.pixels[2], Color32::from_rgb(7, 8, 9));
        let p = decode(IMAGE, &data, 1, &ScanControl::default()).unwrap();
        assert_eq!(p.size, [2, 2]);
        assert_eq!(p.pixels.size, [1, 1]);
        for (tag, big) in [(7, true), (8, false)] {
            let data = Wire::image(tag, "mono16", big, 5, &[1, 2, 3, 4, 0, 5, 6, 7, 8, 0]);
            let p = raw(&data).unwrap();
            assert_eq!(
                p.pixels.pixels[3],
                Color32::from_gray(if big { 7 } else { 8 })
            );
        }
    }

    #[test]
    fn depth_ignores_invalid_values() {
        let bytes = [f32::NAN, 2., 0., 3.]
            .into_iter()
            .flat_map(f32::to_be_bytes)
            .collect::<Vec<_>>();
        let p = raw(&Wire::image(1, "32FC1", true, 8, &bytes)).unwrap();
        assert_eq!(
            p.pixels.pixels,
            [
                Color32::BLACK,
                Color32::from_gray(1),
                Color32::BLACK,
                Color32::WHITE
            ]
        );
        let p = raw(&Wire::image(
            6,
            "16UC1",
            false,
            4,
            &[255, 0, 0, 1, 0, 0, 0, 1],
        ))
        .unwrap();
        assert_eq!(p.pixels.pixels[1], Color32::WHITE);
    }

    #[test]
    fn bad_layout_and_excessive_dimensions_fail() {
        assert!(raw(&Wire::image(1, "bgr8", false, 5, &[0; 10])).is_err());
        assert!(raw(&Wire::image(1, "mono8", false, 2, &[0; 3])).is_err());
        assert!(raw(&Wire::image(1, "unknown", false, 2, &[0; 4])).is_err());
        assert!(dimensions(8192, 8192).is_err());
        assert!(dimensions(usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn jpeg_and_png_use_signature_and_reject_corrupt_payloads() {
        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([240, 80, 40]));
        for codec in [ImageFormat::Png, ImageFormat::Jpeg] {
            let mut buf = Cursor::new(Vec::new());
            image.write_to(&mut buf, codec).unwrap();
            let read = |bytes: &[u8]| {
                let data = Wire::message(9, |r| {
                    r.string("bgr8; compressed");
                    r.bytes(bytes);
                });
                decode(
                    "xcdr2/sensor_msgs/msg/CompressedImage",
                    &data,
                    1024,
                    &ScanControl::default(),
                )
            };
            let p = read(buf.get_ref()).unwrap();
            assert_eq!(p.size, [2, 2]);
            let c = p.pixels.pixels[0];
            assert!(c.r() > 230 && c.b() < 50);
            assert!(read(&buf.get_ref()[..10]).is_err());
        }
    }

    #[test]
    fn texture_upload_is_once_per_frame() {
        let ctx = egui::Context::default();
        let mut view = View::default();
        let mut render = |p: &Picture| {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| p.draw(ui, &mut view));
            });
            p.texture.get().unwrap().id()
        };
        let a = raw(&Wire::image(1, "mono8", false, 2, &[1; 4])).unwrap();
        let b = raw(&Wire::image(1, "mono8", false, 2, &[2; 4])).unwrap();
        let first = render(&a);
        assert_eq!(first, render(&a));
        assert_ne!(first, render(&b));
    }
}
