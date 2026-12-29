//! Run alone with --features mcap-bench --ignored --test-threads=1.
use super::*;
use neolog_core::session::ScanControl;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Instant,
};
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
struct Meter;
#[global_allocator]
static ALLOC: Meter = Meter;
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            PEAK.fetch_max(LIVE.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Relaxed);
            PEAK.fetch_max(LIVE.fetch_add(n, Relaxed) + n, Relaxed);
        }
        q
    }
}
fn measure<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let now = Instant::now();
    let r = f();
    let ms = now.elapsed().as_secs_f64() * 1000.;
    let peak = PEAK.load(Relaxed).saturating_sub(base);
    println!(
        "BENCH {label} {ms:.3} ms peak_delta {peak} B live_delta {} B",
        LIVE.load(Relaxed) as i64 - base as i64
    );
    r
}
fn fixture(n: usize, w: usize, pad: usize) -> McapBag {
    fn string(v: &mut Vec<u8>, s: &str) {
        v.extend((s.len() as u32).to_le_bytes());
        v.extend(s.as_bytes());
    }
    fn rec(v: &mut Vec<u8>, op: u8, data: &[u8]) {
        v.push(op);
        v.extend((data.len() as u64).to_le_bytes());
        v.extend(data);
    }
    let mut v = b"\x89MCAP0\r\n".to_vec();
    let mut schema = vec![1, 0];
    string(&mut schema, "demo/msg/Status");
    string(&mut schema, "ros2msg");
    string(&mut schema,&format!("float64 speed\nWheel[{w}] wheels\nuint8[{pad}] buffer\n=====\nMSG: demo/msg/Wheel\nfloat64 rpm\nfloat64 torque"));
    rec(&mut v, 3, &schema);
    let mut ch = vec![1, 0, 1, 0];
    string(&mut ch, "/car");
    string(&mut ch, "cdr");
    ch.extend([0; 4]);
    rec(&mut v, 4, &ch);
    let mut m = vec![0; 26 + 8 + w * 16 + pad];
    m[0] = 1;
    m[23] = 1;
    v.reserve(n * (m.len() + 9));
    for i in 0..n {
        m[6..14].copy_from_slice(&((i as u64 + 1) * 1000000).to_le_bytes());
        m[26..34].copy_from_slice(&(i as f64).to_le_bytes());
        m[34..42].copy_from_slice(&((i % 1024) as f64).to_le_bytes());
        rec(&mut v, 5, &m);
    }
    println!("BENCH input {} bytes {n} messages, {w} wheels", v.len());
    McapBag::open(v)
}
#[test]
#[ignore]
fn compare_mcap() {
    let ctl = ScanControl::default();
    let n = std::env::var("NEO_BENCH_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);
    let b = fixture(n, 4, 16);
    let ix = Index::build(&b, &ctl);
    let fields = [(
        Field {
            node: "/car".into(),
            topic: "/car".into(),
            name: "wheels[0].rpm".into(),
        },
        egui::Color32::WHITE,
    )];
    for label in ["history", "repeat"] {
        let h = measure(label, || History::build(&ix, &b, &fields, &ctl));
        assert_eq!(h.skipped, 0);
        assert_eq!(h.changes.len(), n - 1);
        assert_eq!(
            h.series[0].points.last().unwrap().value,
            ((n - 1) % 1024) as f64
        );
        std::hint::black_box(h);
    }
    drop(ix);
    drop(b);
    let b = fixture(256, 128, 16);
    let ix = Index::build(&b, &ctl);
    for label in ["adjacent100", "revisit100"] {
        measure(label, || {
            for row in 32..132 {
                let snap = Snapshot::read(&ix, &b, "/car", row, Align::Past, &Limits::new(), &ctl);
                assert_eq!(
                    snap.cells
                        .iter()
                        .find(|c| c.field.name == "speed")
                        .unwrap()
                        .value
                        .as_ref()
                        .unwrap()
                        .as_f64(),
                    Some(row as f64)
                );
                std::hint::black_box(snap);
            }
        });
    }
    let b = fixture(32, 2048, 100000);
    measure("project1000", || {
        for i in 0..1000 {
            let a = b
                .selected_attributes(i % 32, &["wheels[0].rpm", "buffer[99999]"])
                .unwrap();
            assert_eq!(a.len(), 2);
            std::hint::black_box(a);
        }
    });
}
