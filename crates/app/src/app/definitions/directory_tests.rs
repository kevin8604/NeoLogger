use super::*;
use neolog_core::session::ScanControl;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "neolog-ros2-dirs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn put(&self, name: &str, data: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }
    fn scan(&self, dirs: &[&str]) -> scan::Report {
        let roots = dirs.iter().map(|dir| self.0.join(dir)).collect::<Vec<_>>();
        scan::scan(
            &roots,
            &self.0.join("cache.json"),
            None,
            scan::Changes::default(),
            &Definitions::default(),
            &ScanControl::default(),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ros2_directory_cold_warm_duplicates_and_dependency_errors() {
    let f = Fixture::new();
    f.put("src/layer/other/package.xml",r#"<?xml version="1.0"?><package format="3"><!-- <name>ignored</name> --><name>robot_msgs</name></package>"#);
    f.put(
        "src/layer/other/msg/Status.msg",
        "drive_msgs/Drive[<=3] motors",
    );
    f.put(
        "src/drive_msgs/msg/Drive.msg",
        "common_msgs/msg/Power power",
    );
    f.put("vendor/common_msgs/msg/Power.msg", "float64 voltage");
    f.put("other/common_msgs/msg/Power.msg", "float64 volts");
    f.put("src/layer/broken/msg/Bad.msg", "int8 x\nint8 x");
    f.put("src/layer/broken/msg/A.msg", "B b");
    f.put("src/layer/broken/msg/B.msg", "A a");
    let missing = f.scan(&["src"]);
    assert!(missing.valid.is_empty());
    let issues = missing.issues.join("\n");
    assert!(
        issues.contains("缺少依赖 common_msgs/msg/Power"),
        "{issues}"
    );
    assert!(issues.contains("循环引用") && issues.contains("重复字段"));
    let r = f.scan(&["src", "vendor", "other"]);
    assert_eq!(r.valid.len(), 3);
    assert!(r.valid.contains_key("robot_msgs/msg/Status"));
    assert_eq!(r.reads, 1);
    assert_eq!(r.reused, 5);
    assert_eq!(r.valid["common_msgs/msg/Power"], "float64 voltage");
    assert!(r.issues.iter().any(|e| e.contains("重复类型")));
    let same = f.scan(&["src", "vendor", "other"]);
    assert_eq!(same.reads, 0);
    assert_eq!(same.reused, 6);
    assert_eq!(
        f.scan(&["other", "src", "vendor"]).valid["common_msgs/msg/Power"],
        "float64 volts"
    );
    fs::write(f.0.join("cache.json"), "bad json").unwrap();
    assert_eq!(f.scan(&["src", "vendor"]).reads, 6);
    let direct = f.scan(&["src/layer/other/msg", "src/drive_msgs", "vendor"]);
    assert!(direct.valid.contains_key("robot_msgs/msg/Status"));
}

fn until(lib: &mut Library, s: &Session, ready: impl Fn(&Library) -> bool) {
    let ctx = egui::Context::default();
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let _ = ctx.run(Default::default(), |ctx| {
            lib.sync(s);
            lib.dialog(ctx, s);
        });
        if ready(lib) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timeout: {:?}, {:?}",
            lib.saved.directory,
            lib.dirs.report.as_ref().map(|r| &r.issues)
        );
        std::thread::yield_now();
    }
}

#[test]
fn ros2_directory_watcher_updates_live_dependency_and_restarts() {
    let f = Fixture::new();
    let src = f.0.join("src");
    let path = f.0.join("ros2-messages.json");
    let s = crate::test_bag::ros2("ros-dir-hot", true);
    let b = s.doc(0).unwrap().bag().unwrap();
    let generation = b.generation();
    assert_eq!(b.attributes(0).unwrap()["drive.speed"], 12.5);
    f.put(
        "src/demo/msg/Status.msg",
        "motors/msg/Drive drive\nbool ready",
    );
    let drive = f.put("src/pkgs/motors/msg/Drive.msg", "float64 velocity");
    let mut lib = Library::load_from(path.clone());
    let mut prefer = Definitions {
        file: s.doc(0).unwrap().path.to_string_lossy().into_owned(),
        ..Default::default()
    };
    prefer.bind(
        &b.ros_channels().next().unwrap(),
        true,
        ros2::Choice::Directory,
    );
    lib.publish(&s, prefer).unwrap();
    lib.dirs.configure(vec![src.clone()]).unwrap();
    lib.open_directories();
    until(&mut lib, &s, |l| l.saved.directory.len() == 2);
    assert_eq!(b.attributes(2).unwrap()["drive.velocity"], 18.25);
    let rev = b.definition_revision();
    lib.open(&s, 0, Some(1));
    let e = lib.editor.as_mut().unwrap();
    e.source.push_str("\n# draft");
    e.dirty = true;
    fs::write(&drive, "float64 measured").unwrap();
    until(&mut lib, &s, |_| b.definition_revision() > rev);
    assert_eq!(b.generation(), generation);
    assert_eq!(
        b.selected_attributes(2, &["drive.measured"]).unwrap()["drive.measured"],
        18.25
    );
    assert!(lib.editor.as_ref().unwrap().source.ends_with("# draft"));
    assert!(path.exists());
    drop(lib);
    let mut lib = Library::load_from(path);
    until(&mut lib, &s, |l| l.saved.directory.len() == 2);
    assert_eq!(lib.dirs.report.as_ref().unwrap().reads, 0);
    let later = crate::test_bag::ros2("ros-dir-new", true);
    lib.sync(&later);
    // A different recording defaults to its own embedded definition.
    assert_eq!(
        later.doc(0).unwrap().bag().unwrap().attributes(0).unwrap()["drive.speed"],
        12.5
    );
    let mut prefer = (*lib.saved).clone();
    prefer.file = later.doc(0).unwrap().path.to_string_lossy().into_owned();
    prefer.bind(
        &b.ros_channels().next().unwrap(),
        true,
        ros2::Choice::Directory,
    );
    lib.publish(&later, prefer).unwrap();
    assert_eq!(
        later.doc(0).unwrap().bag().unwrap().attributes(0).unwrap()["drive.measured"],
        12.5
    );
    let renamed = drive.with_file_name("Spare.msg");
    fs::rename(&drive, &renamed).unwrap();
    until(&mut lib, &s, |l| {
        l.saved.directory.contains_key("motors/msg/Spare")
    });
    assert!(!lib.saved.directory.contains_key("demo/msg/Status"));
    assert_eq!(b.attributes(0).unwrap()["drive.speed"], 12.5);
    fs::write(&drive, "float64 rpm").unwrap();
    until(&mut lib, &s, |l| l.saved.directory.len() == 3);
    assert_eq!(b.attributes(0).unwrap()["drive.rpm"], 12.5);
    fs::remove_file(&renamed).unwrap();
    until(&mut lib, &s, |l| l.saved.directory.len() == 2);
    lib.dirs.simulate_missed_notification();
    fs::write(&drive, "float64 angular_velocity").unwrap();
    until(&mut lib, &s, |l| {
        l.saved.directory["motors/msg/Drive"] == "float64 angular_velocity"
    });
    assert_eq!(b.attributes(0).unwrap()["drive.angular_velocity"], 12.5);
    lib.dirs.configure(vec![]).unwrap();
    until(&mut lib, &s, |l| l.saved.directory.is_empty());
    assert_eq!(b.attributes(0).unwrap()["drive.speed"], 12.5);
}

#[test]
fn ros2_directory_binding_keeps_live_sources_out_of_manual_file() {
    let f = Fixture::new();
    let s = crate::test_bag::ros2("ros-dir-bind", false);
    let b = s.doc(0).unwrap().bag().unwrap();
    let path = f.0.join("ros2-messages.json");
    f.put("demo/msg/Status.msg", "Drive drive\nbool ready");
    f.put("demo/msg/Drive.msg", "float64 rpm");
    let mut lib = Library::load_from(path.clone());
    lib.dirs.configure(vec![f.0.join("demo")]).unwrap();
    until(&mut lib, &s, |l| l.saved.directory.len() == 2);
    lib.open(&s, 0, Some(0));
    let e = lib.editor.as_mut().unwrap();
    e.name = "demo/msg/Status".into();
    e.source = lib.saved.directory[&e.name].clone();
    let ch = b.ros_channels().next().unwrap();
    let draft = e.draft(&lib.saved, &ch).unwrap();
    assert_eq!(b.preview_ros(0, &draft).unwrap()["drive.rpm"], 12.5);
    lib.publish(&s, draft).unwrap();
    let saved: Definitions = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(saved.types.is_empty() && saved.directory.is_empty());
    assert_eq!(saved.topics["/motor/state"], "demo/msg/Status");
    let mut manual = (*lib.saved).clone();
    manual
        .types
        .insert("demo/msg/Drive".into(), "float64 overridden".into());
    lib.publish(&s, manual).unwrap();
    assert_eq!(b.attributes(1).unwrap()["drive.overridden"], 13.);
    until(&mut lib, &s, |l| !l.dirs.job_active());
}

#[test]
fn invalid_live_edit_preserves_last_good_dependency_until_repaired() {
    let f = Fixture::new();
    let main = f.put("demo/msg/Status.msg", "Drive drive");
    let dep = f.put("demo/msg/Drive.msg", "float64 speed");
    let old = f.scan(&["demo"]);
    fs::write(dep, "int32 a\nint32 a").unwrap();
    let roots = [f.0.join("demo")];
    let next = scan::scan(
        &roots,
        &f.0.join("cache.json"),
        Some(&old),
        scan::Changes {
            full: true,
            ..Default::default()
        },
        &Definitions::default(),
        &ScanControl::default(),
    );
    assert_eq!(next.valid, old.valid);
    assert!(next.issues.iter().any(|s| s.contains("上一次有效")));
    assert_eq!(next.sources["demo/msg/Status"], main);
}

#[test]
fn idl_directory_discovers_bundles_across_packages_and_versions_cache() {
    let f = Fixture::new();
    let bundle = f.put(
        "src/misc/types.IDL",
        r#"
        module motors { module msg {
            struct Drive { double speed; };
            struct Info { unsigned long serial; };
        }; };
    "#,
    );
    f.put("src/demo/msg/Status.msg", "motors/Drive drive\nbool ready");
    f.put(
        "src/demo/msg/Device.idl",
        "struct Device { Status status; motors::msg::Info info; };",
    );
    f.put(
        "src/demo/msg/Broken.idl",
        "struct Broken { Unknown unknown; };",
    );
    let r = f.scan(&["src"]);
    assert_eq!(r.valid.len(), 4, "{:?}", r.issues);
    assert_eq!(r.sources["motors/msg/Drive"], bundle);
    assert_eq!(r.sources["motors/msg/Info"], bundle);
    assert!(r.valid.contains_key("demo/msg/Device"));
    assert!(r.issues.iter().any(|s| s.contains("demo/msg/Unknown")));
    let warm = f.scan(&["src"]);
    assert_eq!(warm.reads, 0);
    assert_eq!(warm.reused, 4);
    assert_eq!(r.valid, warm.valid);
    let path = f.0.join("cache.json");
    let mut cache: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cache[0] = 0.into();
    fs::write(path, serde_json::to_vec(&cache).unwrap()).unwrap();
    assert_eq!(f.scan(&["src"]).reads, 4);
    f.put(
        "src/demo/package.xml",
        "<package><name>renamed</name></package>",
    );
    let renamed = f.scan(&["src"]);
    assert!(renamed.valid.contains_key("renamed/msg/Device"));
    assert!(!renamed.valid.contains_key("demo/msg/Device"));
    f.put(
        "src/demo/msg/Status.idl",
        "struct Status { long generated; };",
    );
    let duplicate = f.scan(&["src"]);
    assert_eq!(
        duplicate.valid["renamed/msg/Status"],
        "motors/Drive drive\nbool ready"
    );
    assert!(duplicate
        .issues
        .iter()
        .any(|s| s.contains("重复类型 renamed/msg/Status")));
}

#[test]
fn idl_watcher_keeps_valid_layout_on_parse_error_then_recovers() {
    let f = Fixture::new();
    let s = crate::test_bag::ros2("idl-watcher", false);
    let b = s.doc(0).unwrap().bag().unwrap();
    f.put(
        "src/demo/msg/Status.idl",
        "struct Status { Drive drive; boolean ready; };",
    );
    let dep = f.put("src/demo/msg/Drive.idl", "struct Drive { double speed; };");
    let mut lib = Library::load_from(f.0.join("ros2-messages.json"));
    let mut defs = Definitions::default();
    defs.topics
        .insert("/motor/state".into(), "demo/msg/Status".into());
    lib.publish(&s, defs).unwrap();
    lib.dirs.configure(vec![f.0.join("src")]).unwrap();
    until(&mut lib, &s, |l| l.saved.directory.len() == 2);
    let revision = b.definition_revision();
    fs::write(&dep, "struct Drive {").unwrap();
    until(&mut lib, &s, |l| {
        l.dirs
            .report
            .as_ref()
            .is_some_and(|r| r.issues.iter().any(|e| e.contains("上一次有效")))
    });
    assert_eq!(b.definition_revision(), revision);
    assert_eq!(b.attributes(0).unwrap()["drive.speed"], 12.5);
    fs::write(&dep, "struct Drive { double measured; };").unwrap();
    until(&mut lib, &s, |_| b.definition_revision() > revision);
    assert_eq!(b.attributes(0).unwrap()["drive.measured"], 12.5);
    fs::remove_file(dep).unwrap();
    until(&mut lib, &s, |l| l.saved.directory.is_empty());
}

#[test]
fn idl_editor_imports_and_pastes_mixed_dependencies() {
    let f = Fixture::new();
    let s = crate::test_bag::ros2("idl-manual", false);
    let b = s.doc(0).unwrap().bag().unwrap();
    let ch = b.ros_channels().next().unwrap();
    let mut lib = Library::load_from(f.0.join("ros2-messages.json"));
    lib.open(&s, 0, Some(0));
    let e = lib.editor.as_mut().unwrap();
    let root = f.put("Status.idl","module demo { module msg { struct Status { motors::msg::Drive drive; boolean ready; }; }; };");
    e.import(&root).unwrap();
    assert_eq!(e.name, "demo/msg/Status");
    let raw = e.source.clone();
    let dep = f.put("motors/msg/Drive.msg", "float64 rpm");
    e.append_dependency(&dep).unwrap();
    let draft = e.draft(&lib.saved, &ch).unwrap();
    assert_eq!(b.preview_ros(0, &draft).unwrap()["drive.rpm"], 12.5);
    e.source = "motors/Drive drive\nbool ready".into();
    let idl = f.put(
        "bundle.idl",
        "module motors { module msg { struct Drive { double speed; }; }; };",
    );
    e.append_dependency(&idl).unwrap();
    let draft = e.draft(&lib.saved, &ch).unwrap();
    assert_eq!(b.preview_ros(0, &draft).unwrap()["drive.speed"], 12.5);
    e.source = raw;
    let mut defs = e.draft(&lib.saved, &ch).unwrap();
    defs.types
        .insert("motors/msg/Drive".into(), read_msg(&idl).unwrap());
    assert_eq!(b.preview_ros(0, &defs).unwrap()["drive.speed"], 12.5);
    assert!(e.import(&idl).is_err());
}
