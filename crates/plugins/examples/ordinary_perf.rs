use neolog_core::{PluginRegistry, ReloadMode, Session};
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
fn main() -> io::Result<()> {
    let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
    let path =
        std::env::temp_dir().join(format!("neolog-ordinary-probe-{}.log", std::process::id()));
    let mut file = std::io::BufWriter::new(
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)?,
    );
    for i in 0..1_000_000 {
        writeln!(
            file,
            "[{}] [1793440800.{i:09}] [camera_driver]: packet {i} from 192.168.1.20 latency 20ms",
            if i % 20 == 0 { "ERROR" } else { "INFO" }
        )?;
    }
    file.flush()?;
    stage(
        &format!("start file_bytes={}", file.get_ref().metadata()?.len()),
        Instant::now(),
    );
    let now = Instant::now();
    let d = s.open_path(&path)?;
    let v = s.create_doc_view(d).unwrap();
    stage("open_path", now);
    let now = Instant::now();
    s.unpin_doc(d)?;
    stage("enable_follow", now);
    for i in 0..=2 {
        if i > 0 {
            s.fork_view(v, ["", "level=error", "module:camera"][i])
                .unwrap();
        }
        for _ in 0..3 {
            writeln!(
                file,
                "[ERROR] [1793440801.001000000] [camera_driver]: packet extra"
            )?;
            file.flush()?;
            let now = Instant::now();
            s.reload_doc(d, ReloadMode::Append)?;
            stage(&format!("append_1_children_{i}"), now);
        }
    }
    let now = Instant::now();
    s.toggle_bookmark(s.line_ref(v, 42).unwrap());
    stage("bookmark", now);
    let now = Instant::now();
    s.remove_view(v);
    stage(
        &format!(
            "close_tab retained_lines={}",
            s.doc(d).map(|doc| doc.len()).unwrap_or(0)
        ),
        now,
    );
    let now = Instant::now();
    drop(s);
    drop(file);
    std::fs::remove_file(path)?;
    stage("drop_session", now);
    for n in [1000, 2000, 4000, 8000, 16000] {
        let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
        let d = s.open_text(
            "example.log",
            &format!(
                "2026-10-01 10:00:00 ERROR first\n{}2026-10-01 10:00:03 WARN end\n",
                "    stack frame\n".repeat(n)
            ),
        );
        let v = s.create_doc_view(d).unwrap();
        let now = Instant::now();
        let c = s.fork_view(v, "stack").unwrap();
        stage(&format!("stack_{n} hits={}", s.visible_len(c)), now);
    }

    let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
    let d = s.open_text("plain.log", &"INFO ok\n".repeat(1_000_000));
    let mut v = s.create_doc_view(d).unwrap();
    for depth in 0..=5 {
        let now = Instant::now();
        for i in 0..s.visible_len(v) {
            std::hint::black_box(s.line_ref(v, i).unwrap());
        }
        stage(&format!("scan_view_depth_{depth}"), now);
        let now = Instant::now();
        v = s.fork_view(v, "ok").unwrap();
        stage(&format!("derive_from_depth_{depth}"), now);
        assert_eq!(s.visible_len(v), 1_000_000);
    }
    Ok(())
}
