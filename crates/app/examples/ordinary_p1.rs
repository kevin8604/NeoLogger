use neolog_core::{PluginRegistry, Session};
use neolog_plugins::builtin_plugins;
use std::{
    fs::OpenOptions,
    io::{self, Write},
    time::Instant,
};
fn stage(l: &str, t: Instant) {
    println!("{l} {:.4} ms", t.elapsed().as_secs_f64() * 1e3);
    io::stdout().flush().unwrap();
    if std::env::args().any(|a| a == "--handshake") {
        io::stdin().read_line(&mut String::new()).unwrap();
    }
}

#[allow(dead_code)]
#[path = "../src/export.rs"]
mod export;
#[path = "ordinary_p1/ops.rs"]
mod ops;
fn session() -> Session {
    Session::new(PluginRegistry::new(builtin_plugins()))
}
fn main() -> io::Result<()> {
    let path = std::env::temp_dir().join(format!("neo-p1-{}.log", std::process::id()));
    let n = std::env::var("P1_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000usize);
    let count = std::env::var("P1_EXPORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000usize);
    let jitter = std::env::var_os("P1_JITTER").is_some();
    let export_only = std::env::var_os("P1_ONLY_EXPORT").is_some();
    for wide in [false, true] {
        if export_only {
            break;
        }
        let mut file = io::BufWriter::new(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?,
        );
        if wide {
            file.write_all(&[255, 254])?;
        }
        for i in 0..n {
            let stamp = if jitter {
                (i as u64) * 100_000 + ((i as u64) * 7919 % 91_013)
            } else {
                i as u64
            };
            let sec = 1793440800 + stamp / 1_000_000_000;
            let ns = stamp % 1_000_000_000;
            let line = format!(
                "[{}] [{sec}.{ns:09}] [camera_driver]: packet {i} from 192.168.1.20 latency 20ms\n",
                if i % 20 == 0 { "ERROR" } else { "INFO" }
            );
            if wide {
                for u in line.encode_utf16() {
                    file.write_all(&u.to_le_bytes())?;
                }
            } else {
                file.write_all(line.as_bytes())?;
            }
        }
        file.flush()?;
        stage(
            &format!(
                "start wide={wide} rows={n} bytes={}",
                file.get_ref().metadata()?.len()
            ),
            Instant::now(),
        );
        for phase in ["open", "reopen", "grow"] {
            let mut s = session();
            if phase == "grow" {
                writeln!(
                    file,
                    "[INFO] [1793440801.000000001] [camera_driver]: packet extra"
                )?;
                file.flush()?;
            }
            let now = Instant::now();
            let d = s.open_path(&path)?;
            let v = s.create_doc_view(d).unwrap();
            assert_eq!(s.visible_len(v), n + usize::from(phase == "grow"));
            assert!(s.line_time(s.line_ref(v, n - 1).unwrap()).is_some());
            stage(phase, now);
            if wide || n > 1_000_000 {
                break;
            }
            if phase != "grow" {
                continue;
            }
            let now = Instant::now();
            let child = s.fork_view(v, "level=error module:camera").unwrap();
            assert_eq!(s.visible_len(child), n.div_ceil(20));
            stage("filter", now);
            let now = Instant::now();
            let hits = ops::find(&s, v);
            assert_eq!(hits.len(), n + 1);
            stage("find", now);
            let now = Instant::now();
            assert_eq!(ops::mark(&mut s, v, &hits), n + 1);
            stage("marks", now);
            std::hint::black_box(&hits);
            let now = Instant::now();
            s.unpin_doc(d)?;
            stage("follow", now);
        }
        drop(file);
        std::fs::remove_file(&path)?;
        if n > 1_000_000 {
            return Ok(());
        }
    }
    let mut s = session();
    let d = s.open_text(
        "test.log",
        &"[INFO] [1793440800.000000001] [camera_driver]: packet hello world\n".repeat(count),
    );
    let v = s.create_doc_view(d).unwrap();
    stage("export_start", Instant::now());
    let now = Instant::now();
    let out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut w = io::BufWriter::new(out);
    let guard = ops::json(&s, v, &mut w)?;
    w.flush()?;
    stage(
        &format!("jsonl bytes={}", w.get_ref().metadata()?.len()),
        now,
    );
    std::hint::black_box(&guard);
    drop(w);
    // Compare the entire output outside the measured interval.
    use std::hash::Hasher;
    use std::io::Read;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut buf = vec![0; 128 * 1024];
    let mut file = std::fs::File::open(&path)?;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.write(&buf[..n]);
    }
    drop(file);
    stage(
        &format!("output_digest={:016x}", h.finish()),
        Instant::now(),
    );
    std::fs::remove_file(path)
}
