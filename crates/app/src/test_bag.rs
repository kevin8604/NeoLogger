//! Tiny two-topic MCAP for headless UI tests.
use neolog_core::{PluginRegistry, Session};

pub fn session(name: &str) -> Session {
    fn string(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    fn record(buf: &mut Vec<u8>, op: u8, data: &[u8]) {
        buf.push(op);
        buf.extend_from_slice(&(data.len() as u64).to_le_bytes());
        buf.extend_from_slice(data);
    }
    let mut bytes = b"\x89MCAP0\r\n".to_vec();
    for (id, topic) in [(1u16, "/a"), (2, "/b")] {
        let mut channel = id.to_le_bytes().to_vec();
        channel.extend_from_slice(&0u16.to_le_bytes());
        string(&mut channel, topic);
        string(&mut channel, "json");
        channel.extend_from_slice(&0u32.to_le_bytes());
        record(&mut bytes, 4, &channel);
    }
    for (id, ms, value) in [(1u16, 950u64, 1), (2, 1000, 2), (1, 1050, 3)] {
        let mut msg = id.to_le_bytes().to_vec();
        msg.extend_from_slice(&0u32.to_le_bytes());
        msg.extend_from_slice(&(ms * 1_000_000).to_le_bytes());
        msg.extend_from_slice(&((ms - 10) * 1_000_000).to_le_bytes());
        msg.extend_from_slice(format!(r#"{{"node":"test","pos":{{"x":{value}}}}}"#).as_bytes());
        record(&mut bytes, 5, &msg);
    }
    let mut s = Session::new(PluginRegistry::new(neolog_plugins::builtin_plugins()));
    let path = std::env::temp_dir().join(format!("neolog-ui-{}-{name}.mcap", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let doc = s.open_path(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    s.create_doc_view(doc).unwrap();
    s
}
