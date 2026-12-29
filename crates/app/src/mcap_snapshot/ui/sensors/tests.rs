//! Wire fixtures. The encapsulation order and the order inside data[] are
//! deliberately independent.
use super::{cloud, picture, Cdr, ScanControl};

pub(super) struct Wire {
    pub data: Vec<u8>,
    tag: u8,
}

impl Wire {
    pub fn message(tag: u8, body: impl FnOnce(&mut Self)) -> Vec<u8> {
        let mut wire = Self {
            tag,
            data: vec![0, tag, 0, 0],
        };
        wire.structure(|r| {
            r.structure(|r| {
                r.structure(|r| {
                    r.word(42);
                    r.word(123);
                });
                r.string("cam0");
            });
            body(r);
        });
        wire.data
    }

    fn encoded(&self, x: u32) -> [u8; 4] {
        if self.tag & 1 != 0 {
            x.to_le_bytes()
        } else {
            x.to_be_bytes()
        }
    }

    pub fn word(&mut self, x: u32) {
        self.data.resize(self.data.len().next_multiple_of(4), 0xcc);
        self.data.extend(self.encoded(x));
    }

    pub fn bytes(&mut self, bytes: &[u8]) {
        self.word(bytes.len() as u32);
        self.data.extend(bytes);
    }

    pub fn string(&mut self, text: &str) {
        self.word(text.len() as u32 + 1);
        self.data.extend(text.as_bytes());
        self.data.push(0);
    }

    fn block(&mut self, delimited: bool, body: impl FnOnce(&mut Self)) {
        if delimited {
            self.word(0);
            let start = self.data.len();
            body(self);
            let size = self.encoded((self.data.len() - start) as u32);
            self.data[start - 4..start].copy_from_slice(&size);
        } else {
            body(self);
        }
    }

    fn structure(&mut self, body: impl FnOnce(&mut Self)) {
        self.block(matches!(self.tag, 8 | 9 | 0x14 | 0x15), body);
    }

    pub fn image(tag: u8, enc: &str, big: bool, step: u32, data: &[u8]) -> Vec<u8> {
        Self::message(tag, |r| {
            r.word(2);
            r.word(2);
            r.string(enc);
            r.data.push(big as u8);
            r.word(step);
            r.bytes(data);
        })
    }

    pub fn cloud(
        tag: u8,
        fields: &[(&str, u32, u8, u32)],
        big: bool,
        step: u32,
        stride: u32,
        data: &[u8],
    ) -> Vec<u8> {
        Self::message(tag, |r| {
            r.word(2);
            r.word(2);
            r.block(tag > 1, |r| {
                r.word(fields.len() as u32);
                for &(name, offset, kind, count) in fields {
                    r.structure(|r| {
                        r.string(name);
                        r.word(offset);
                        r.data.push(kind);
                        r.word(count);
                    });
                }
            });
            r.data.push(big as u8);
            r.word(step);
            r.word(stride);
            r.bytes(data);
            r.data.push(0);
        })
    }
}

pub(super) const IMAGE: &str = "sensor_msgs/msg/Image";
pub(super) const CLOUD: &str = "sensor_msgs/msg/PointCloud2";

#[test]
fn mcap_media_types_include_channel_encoding() {
    for encoding in ["cdr", "cdr2", "xcdr2", "CDR"] {
        for name in ["Image", "CompressedImage", "PointCloud2"] {
            let media_type = format!("{encoding}/sensor_msgs/msg/{name}");
            assert_eq!(super::message_name(&media_type).unwrap(), name);
        }
    }
    assert!(super::message_name("protobuf/sensor_msgs/msg/Image").is_err());
    assert!(super::message_name("cdr/custom/msg/Image").is_err());
}

#[test]
fn cdr_checks_encapsulation_string_and_delimiters() {
    for tag in [0, 1, 6, 7, 8, 9, 0x10, 0x11, 0x14, 0x15] {
        let bytes = Wire::message(tag, |_| {});
        let meta = Cdr::message(&bytes, |r| r.header()).unwrap();
        assert!(meta.contains("cam0") && meta.contains("42.000000123"));
    }
    for tag in [2, 3, 4, 5, 10, 11, 255] {
        assert!(Cdr::message(&Wire::message(tag, |_| {}), |r| r.header()).is_err());
    }
    let mut bytes = Wire::message(9, |_| {});
    bytes[8..12].copy_from_slice(&8u32.to_le_bytes());
    assert!(Cdr::message(&bytes, |r| r.header()).is_err());
    let mut bytes = Wire::message(1, |_| {});
    *bytes.last_mut().unwrap() = 1;
    assert!(Cdr::message(&bytes, |r| r.header()).is_err());
    bytes[12..16].fill(255);
    assert!(Cdr::message(&bytes, |r| r.header()).is_err());
}

#[test]
fn truncated_frames_wrong_type_and_cancellation_are_errors() {
    let image = Wire::image(9, "mono8", false, 2, &[1; 4]);
    let points = Wire::cloud(
        6,
        &[("x", 0, 2, 1), ("y", 1, 2, 1), ("z", 2, 2, 1)],
        false,
        3,
        6,
        &[0; 12],
    );
    let ctl = ScanControl::default();
    for end in 0..image.len() {
        assert!(picture::decode(IMAGE, &image[..end], 128, &ctl).is_err());
    }
    for end in 0..points.len() {
        assert!(cloud::decode(CLOUD, &points[..end], 128, &ctl).is_err());
    }
    assert!(picture::decode("other/msg/Image", &image, 128, &ctl).is_err());
    assert!(cloud::decode(IMAGE, &points, 128, &ctl).is_err());
    assert!(picture::decode(IMAGE, &image, 128, &ctl).is_ok());
    assert!(cloud::decode(CLOUD, &points, 128, &ctl).is_ok());
    ctl.cancel();
    assert!(picture::decode(IMAGE, &image, 128, &ctl).is_err());
    assert!(cloud::decode(CLOUD, &points, 128, &ctl).is_err());
}

#[test]
fn visual_windows_resolve_sources_in_one_recording() {
    use crate::mcap_snapshot::Workspace;
    let cloud = Wire::cloud(
        7,
        &[("x", 0, 7, 1), ("y", 4, 7, 1), ("z", 8, 7, 1)],
        false,
        12,
        24,
        &[0; 48],
    );
    let image = Wire::image(1, "rgb8", false, 6, &[127; 12]);
    let s = crate::test_bag::sensor_samples(&image, &cloud);
    let ctx = egui::Context::default();
    let mut ws = Workspace::default();
    for (k, expected) in ["有效 1", "rgb8 LE", "显示 4 / 采样 4", "归一化 ["]
        .iter()
        .enumerate()
    {
        let p = ws.panels.entry(0).or_default();
        p.visuals.open = [false; 4];
        p.visuals.open[k] = true;
        let start = std::time::Instant::now();
        loop {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280., 720.),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ws.show(ui, &s, 0, Some(0), &mut vec![]);
                });
            });
            let labels = output
                .shapes
                .iter()
                .filter_map(|s| {
                    if let egui::Shape::Text(t) = &s.shape {
                        Some(t.galley.text())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            if labels.iter().any(|v| v.contains(expected)) {
                break;
            }
            assert!(start.elapsed().as_secs() < 5, "{expected} · {labels:?}");
        }
    }
}
