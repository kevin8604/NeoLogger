//! Headless timing of the status bar call, including actual worker dispatch.
#![allow(dead_code)]
#[path = "../src/jobs.rs"]
mod jobs;
#[path = "../src/stats.rs"]
mod stats;
#[path = "../src/theme.rs"]
mod theme;

use neolog_core::{PluginRegistry, Session};
use neolog_plugins::builtin_plugins;
use std::time::{Duration, Instant};

fn main() {
    let n = 1_000_000;
    let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
    let d = s.open_text("levels.log", &"ERROR failed\n".repeat(n));
    let v = s.create_doc_view(d).unwrap();
    let mut cache = stats::StatsCache::default();
    let ctx = eframe::egui::Context::default();
    for change in [false, true] {
        if change {
            s.toggle_bookmark(s.line_ref(v, 42).unwrap());
        }
        let start = Instant::now();
        let mut poll = || stats::cached_levels(&mut cache, &s, v, &ctx);
        let mut levels = poll();
        let first = start.elapsed();
        while levels.iter().sum::<usize>() != n {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
            levels = poll();
        }
        let elapsed = start.elapsed();
        println!(
            "bookmark_changed={change} returned_ms={:.6} complete_ms={:.6}",
            first.as_secs_f64() * 1e3,
            elapsed.as_secs_f64() * 1e3
        );
    }
}
