//! Tiny two-topic MCAP for headless UI tests.
use neolog_core::{PluginRegistry, Session};

pub fn session(name: &str) -> Session {
    custom(
        name,
        &[
            (1, 950, r#"{"node":"test","pos":{"x":1}}"#),
            (2, 1000, r#"{"node":"test","pos":{"x":2}}"#),
            (1, 1050, r#"{"node":"test","pos":{"x":3}}"#),
        ],
    )
}

fn string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}
fn record(buf: &mut Vec<u8>, op: u8, data: &[u8]) {
    buf.push(op);
    buf.extend_from_slice(&(data.len() as u64).to_le_bytes());
    buf.extend_from_slice(data);
}

pub fn custom(name: &str, values: &[(u16, u64, &str)]) -> Session {
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    for (id, topic) in [(1u16, "/a"), (2, "/b")] {
        let mut channel = id.to_le_bytes().to_vec();
        channel.extend_from_slice(&0u16.to_le_bytes());
        string(&mut channel, topic);
        string(&mut channel, "json");
        channel.extend_from_slice(&0u32.to_le_bytes());
        record(&mut bytes, 4, &channel);
    }
    for &(id, ms, value) in values {
        let mut msg = id.to_le_bytes().to_vec();
        msg.extend_from_slice(&0u32.to_le_bytes());
        msg.extend_from_slice(&(ms * 1_000_000).to_le_bytes());
        msg.extend_from_slice(&((ms - 10) * 1_000_000).to_le_bytes());
        msg.extend_from_slice(value.as_bytes());
        record(&mut bytes, 5, &msg);
    }
    open(name, bytes)
}

fn open(name: &str, bytes: Vec<u8>) -> Session {
    let mut s = Session::new(PluginRegistry::new(neolog_plugins::builtin_plugins()));
    let path = std::env::temp_dir().join(format!("neolog-ui-{}-{name}.mcap", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let doc = s.open_path(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    s.create_doc_view(doc).unwrap();
    s
}

pub const MOTOR: &str = "Drive drive\nbool enabled\n========\nMSG: demo/Drive\nfloat64 speed";
pub fn ros2(name: &str, embedded: bool) -> Session {
    ros_samples(name, embedded, [12.5, 13., 18.25])
}
pub fn ros_samples(name: &str, embedded: bool, samples: [f64; 3]) -> Session {
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    if embedded {
        let mut schema = 1u16.to_le_bytes().to_vec();
        string(&mut schema, "demo/msg/Status");
        string(&mut schema, "ros2msg");
        string(&mut schema, MOTOR);
        record(&mut bytes, 3, &schema);
    }
    let mut channel = 1u16.to_le_bytes().to_vec();
    channel.extend_from_slice(&(embedded as u16).to_le_bytes());
    string(&mut channel, "/motor/state");
    string(&mut channel, "cdr");
    let mut meta = vec![];
    string(&mut meta, "node");
    string(&mut meta, "/robot/motor");
    channel.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    channel.extend(meta);
    record(&mut bytes, 4, &channel);
    for (seq, speed) in samples.into_iter().enumerate() {
        let mut msg = 1u16.to_le_bytes().to_vec();
        msg.extend_from_slice(&(seq as u32).to_le_bytes());
        let ns = (950 + seq as u64 * 50) * 1_000_000;
        msg.extend_from_slice(&ns.to_le_bytes());
        msg.extend_from_slice(&ns.to_le_bytes());
        msg.extend_from_slice(&[0, 1, 0, 0]);
        msg.extend_from_slice(&speed.to_le_bytes());
        msg.push(u8::from(seq > 0));
        record(&mut bytes, 5, &msg);
    }
    open(name, bytes)
}

pub fn sensor_samples(image: &[u8], cloud: &[u8]) -> Session {
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    let orientation = br#"{"position":{"x":1,"y":4},"orientation":{"x":0,"y":0,"z":0,"w":1}}"#;
    for (id, name, encoding, data) in [
        (1u16, "sensor_msgs/msg/Image", "cdr", image),
        (2, "sensor_msgs/msg/PointCloud2", "cdr2", cloud),
        (3, "geometry_msgs/msg/Pose", "json", orientation.as_slice()),
    ] {
        let mut schema = id.to_le_bytes().to_vec();
        string(&mut schema, name);
        string(&mut schema, "");
        string(&mut schema, "");
        record(&mut bytes, 3, &schema);
        let mut channel = id.to_le_bytes().to_vec();
        channel.extend(id.to_le_bytes());
        string(&mut channel, &format!("/topic{id}"));
        string(&mut channel, encoding);
        channel.extend(0u32.to_le_bytes());
        record(&mut bytes, 4, &channel);
        let mut msg = id.to_le_bytes().to_vec();
        msg.extend(1u32.to_le_bytes());
        msg.extend(1_000_000_000u64.to_le_bytes());
        msg.extend(1_000_000_000u64.to_le_bytes());
        msg.extend(data);
        record(&mut bytes, 5, &msg);
    }
    open("sensor-samples", bytes)
}
