use super::*;
use neolog_core::session::ScanControl;
use serde_json::json;
fn inspect(s: &Session) -> (&McapBag, Index) {
    let b = s.doc(0).unwrap().bag().unwrap();
    (b, Index::build(b, &ScanControl::default()))
}
#[test]
fn independent_clocks_never_leak_future_values() {
    let s = crate::test_bag::session("independent");
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    assert_eq!(ix.sample(b, 1, 0, Align::Past), None);
    assert_eq!(ix.sample(b, 1, 0, Align::Nearest), Some(0));
    assert_eq!(ix.sample(b, 0, 1, Align::Nearest), Some(0));
    assert_eq!(ix.sample(b, 0, 1, Align::Exact), None);
    let snapshot = |mode| Snapshot::read(&ix, b, "test", 1, mode, &Limits::new(), &ctl);
    let val = |snap: Snapshot| {
        snap.cells
            .into_iter()
            .find(|c| c.field.topic == "/a" && c.field.name == "pos.x")
            .unwrap()
            .value
    };
    assert_eq!(val(snapshot(Align::Exact)), None);
    assert_eq!(val(snapshot(Align::Past)), Some(json!(1)));
    assert!(ix.gap(b, 1, 49));
    assert!(!ix.gap(b, 1, 50));
    assert!(!ix.gap(b, 1, 0));
}
#[test]
fn recording_order_duplicates_selection_and_typed_filter() {
    let mut s = crate::test_bag::custom(
        "snap-order",
        &[
            (1, 500, r#"{"node":"/r/m","a":[1,"t"]}"#),
            (1, 200, r#"{"node":"/r/m","a":[1,2]}"#),
            (1, 500, r#"{"node":"/r/m","a":[8,"2"]}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    assert_eq!(ix.all, vec![1, 0, 2]);
    assert_eq!(ix.row(b, 0), Some(1));
    assert_eq!(ix.sample(b, 0, 1, Align::Exact), Some(1));
    let field = Field {
        node: "/r/m".into(),
        topic: "/a".into(),
        name: "a[0]".into(),
    };
    let limits = Limits::from([(
        field.clone(),
        Bounds {
            low: None,
            high: Some(4.),
        },
    )]);
    let snap = Snapshot::read(&ix, b, "/r/m", 2, Align::Past, &limits, &ctl);
    assert!(snap.changed.contains("/r") && snap.alarms.contains("/r"));
    let cell = snap.cells.iter().find(|c| c.field == field).unwrap();
    assert_eq!(cell.delta(), Some(7.));
    assert_eq!(cell.spark, vec![1., 1., 8.]);
    let mut str_field = field.clone();
    str_field.name = "a[1]".into();
    let hist = History::build(
        &ix,
        b,
        &[
            (field, egui::Color32::WHITE),
            (str_field.clone(), egui::Color32::BLUE),
        ],
        &ctl,
    );
    assert_eq!(hist.changes, vec![2]);
    assert_eq!(hist.series[1].points.len(), 3);
    assert_eq!(hist.labels[1].len(), 3);
    let query = snap
        .cells
        .iter()
        .find(|c| c.field == str_field)
        .unwrap()
        .query()
        .unwrap();
    let v = s.fork_view(s.roots()[0], &query).unwrap();
    assert_eq!(s.visible_len(v), 1, "{query}");
    assert_eq!(s.line_ref(v, 0), Some(LineRef::new(0, 2)));
}
#[test]
fn draw_small_and_large_layouts_and_jump_by_change() {
    let s = crate::test_bag::session("snapshot-ui");
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    let snap = Snapshot::read(&ix, b, "test", 0, Align::Past, &Limits::new(), &ctl);
    let field = snap
        .cells
        .iter()
        .find(|c| c.field.name == "pos.x")
        .unwrap()
        .field
        .clone();
    let hist = History::build(&ix, b, &[(field.clone(), egui::Color32::WHITE)], &ctl);
    let f = Frame {
        ix: &ix,
        b,
        s: &s,
        id: 0,
        snap: Some(&snap),
        hist: Some(&hist),
        filtered: None,
    };
    let mut panel = Panel {
        node: "test".into(),
        fields: vec![field],
        ..Default::default()
    };
    let ctx = egui::Context::default();
    panel.jump_change(&f, true);
    assert_eq!(panel.row, 2);
    for (w, h, max) in [
        (1220., 630., false),
        (375., 190., false),
        (125., 64., false),
        (800., 420., true),
    ] {
        panel.max = max;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                panel.paint(
                    ui,
                    &f,
                    &mut Vec::new(),
                    &mut Layout::default(),
                    &mut Outcome::default(),
                );
            });
        });
    }
}

#[test]
fn click_attribute_and_chart_then_return_to_same_document() {
    click_history(crate::test_bag::session("snapshot-click"), "pos.x", "/a");
}
#[test]
fn click_nested_ros2_attribute_and_seek_history() {
    click_history(
        crate::test_bag::ros2("ros-click", true),
        "drive.speed",
        "/motor/state",
    );
}
fn click_history(s: Session, key: &str, topic: &str) {
    use egui::{pos2, vec2, Event, Pos2, Rect};
    let ctx = egui::Context::default();
    let mut ws = Workspace::default();
    let mut time = 0.;
    let mut line = None;
    let mut render = |ws: &mut Workspace, click: Option<(Pos2, bool)>| {
        time += 0.05;
        let events = click
            .map(|(pos, pressed)| {
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]
            })
            .unwrap_or_default();
        let input = egui::RawInput {
            time: Some(time),
            events,
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1300., 780.))),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                line = ws.show(ui, &s, 0, line, &mut Vec::new()).line;
            });
        });
        output
            .shapes
            .into_iter()
            .filter_map(|shape| {
                let egui::Shape::Text(t) = shape.shape else {
                    return None;
                };
                let r = Rect::from_min_size(t.pos, t.galley.size()).intersect(shape.clip_rect);
                r.is_positive()
                    .then(|| (t.galley.text().to_owned(), r.center()))
            })
            .collect::<Vec<_>>()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while ws
        .panels
        .get(&0)
        .is_none_or(|p| p.data.snapshot.data.is_none())
    {
        assert!(std::time::Instant::now() < deadline);
        render(&mut ws, None);
    }
    let labels = render(&mut ws, None);
    if key == "drive.speed" {
        assert!(labels.iter().any(|(s, _)| s == "消息定义"));
        let node = labels.iter().find(|(s, _)| s == "motor").unwrap().1;
        for pressed in [true, false] {
            render(&mut ws, Some((node, pressed)));
        }
        assert_eq!(ws.panels[&0].node, "/robot/motor");
    }
    let attribute = labels
        .iter()
        .find(|(s, _)| s == key || s.starts_with(&format!("{key} · {topic}")))
        .unwrap_or_else(|| panic!("{labels:?}"))
        .1;
    assert!(attribute.x > 500.);
    for pressed in [true, false] {
        render(&mut ws, Some((attribute, pressed)));
    }
    assert_eq!(ws.panels[&0].fields.len(), 1);
    while ws.panels[&0].data.history.data.is_none() {
        assert!(std::time::Instant::now() < deadline);
        render(&mut ws, None);
    }
    let labels = render(&mut ws, None);
    assert!(
        labels.iter().any(|(s, _)| s.contains("最大化")),
        "{labels:?}"
    );
    for pressed in [true, false] {
        render(&mut ws, Some((pos2(1240., 690.), pressed)));
    }
    assert_eq!(
        ws.panels[&0].line,
        Some(2),
        "{labels:?} cursor {:?}",
        ws.panels[&0].data.chart.cursor_line
    );
    ws.enable(0, false);
    assert!(!ws.enabled(0));
    ws.enable(0, true);
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            assert_eq!(ws.show(ui, &s, 0, None, &mut Vec::new()).line, Some(2));
        });
    });
    assert_eq!(ws.panels[&0].fields[0].name, key);
}

#[test]
fn bookmark_and_threshold_filters_rebuild_without_moving_selection() {
    let mut s = crate::test_bag::session("snapshot-filter");
    let ctx = egui::Context::default();
    let mut ws = Workspace::default();
    let field = Field {
        node: "test".into(),
        topic: "/a".into(),
        name: "pos.x".into(),
    };
    ws.panels.insert(
        0,
        Panel {
            fields: vec![field.clone()],
            mode: Mode::Alarms,
            limits: Limits::from([(
                field,
                Bounds {
                    low: None,
                    high: Some(2.),
                },
            )]),
            ..Default::default()
        },
    );
    let show = |ws: &mut Workspace, s: &Session, mode| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        ws.panels.get_mut(&0).unwrap().mode = mode;
        loop {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ws.show(ui, s, 0, None, &mut Vec::new());
                });
            });
            let p = &ws.panels[&0];
            let rows = if mode == Mode::Bookmarks {
                p.data.bookmarks.data.as_ref()
            } else {
                p.data.alarms.data.as_ref()
            };
            if let Some(rows) = rows {
                return rows.clone();
            }
            assert!(std::time::Instant::now() < deadline);
        }
    };
    assert_eq!(show(&mut ws, &s, Mode::Alarms).as_slice(), [2]);
    s.toggle_bookmark(LineRef::new(0, 1));
    assert_eq!(show(&mut ws, &s, Mode::Bookmarks).as_slice(), [1]);
    s.toggle_bookmark(LineRef::new(0, 1));
    assert!(show(&mut ws, &s, Mode::Bookmarks).is_empty());
    assert_eq!(ws.panels[&0].row, 0);
    ws.retain(&s);
    assert!(ws.panels.contains_key(&0));
    s.remove_view(s.roots()[0]);
    ws.retain(&s);
    assert!(ws.panels.is_empty());
}

fn metric(node: &str, topic: &str, name: &str) -> Field {
    Field {
        node: node.into(),
        topic: topic.into(),
        name: name.into(),
    }
}
#[test]
fn compare_aligned_endpoints_distinguishes_absent_null_and_external_pins() {
    let s = crate::test_bag::custom(
        "ab-pinned",
        &[
            (1, 100, r#"{"node":"left","n":7,"old":null,"on":true}"#),
            (2, 120, r#"{"node":"right","n":2,"private":42}"#),
            (1, 140, r#"{"node":"left","n":10,"new":null,"on":false}"#),
            (2, 160, r#"{"node":"right","n":9}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let pinned = HashSet::from([metric("right", "/b", "n")]);
    let compare = |mode, a, r| {
        Snapshot::inspect(
            &ix,
            b,
            Inspection {
                node: "left",
                row: r,
                mode,
                baseline: Some(a),
                pins: &pinned,
                limits: &Limits::default(),
            },
            &ScanControl::default(),
        )
    };
    let snap = compare(Align::Past, 1, 3);
    let get = |key: &str| {
        snap.cells
            .iter()
            .find(|c| c.field.node == "left" && c.field.name == key)
            .unwrap()
    };
    assert_eq!(get("n").delta(), Some(3.));
    assert_eq!(
        (get("n").before_sample, get("n").sample),
        (Some(0), Some(2))
    );
    assert_eq!(get("old").prev, Some(Value::Null));
    assert!(get("old").value.is_none() && get("old").changed());
    assert!(get("new").prev.is_none() && get("new").changed());
    assert!(get("on").changed());
    let other: Vec<_> = snap
        .cells
        .iter()
        .filter(|v| v.field.node == "right")
        .collect();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].delta(), Some(7.));
    let exact = compare(Align::Exact, 0, 3);
    assert!(exact.cells.iter().any(|c| c.field.name == "n"
        && c.field.node == "left"
        && c.changed()
        && c.value.is_none()));
    let reversed = compare(Align::Past, 3, 1);
    assert_eq!(
        reversed
            .cells
            .iter()
            .find(|c| c.field == get("n").field)
            .unwrap()
            .delta(),
        Some(-3.)
    );
}
#[test]
fn thresholds_cover_inactive_streams_and_overview_uses_recording_time() {
    let s = crate::test_bag::session("all-limits");
    let (b, ix) = inspect(&s);
    let limits = Limits::from([
        (
            metric("test", "/a", "pos.x"),
            Bounds {
                low: None,
                high: Some(1.),
            },
        ),
        (
            metric("test", "/b", "pos.x"),
            Bounds {
                low: Some(3.),
                high: None,
            },
        ),
    ]);
    assert_eq!(
        alarms(&ix, b, 0, &limits, &ScanControl::default()),
        vec![1, 2]
    );
    assert_eq!(
        alarms(&ix, b, 45, &limits, &ScanControl::default()),
        vec![1, 2]
    );
    assert_eq!(ix.nearest(b, 999_900_000), 1);
    assert_eq!(ix.nearest(b, 975_000_000), 0);
    assert_eq!(ix.nearest(b, i64::MAX), 2);
    assert_eq!(ix.nearest(b, i64::MIN), 0);
}
#[test]
fn table_and_csv_keep_raw_integers_duplicates_and_missing_readings() {
    let s = crate::test_bag::custom(
        "history-csv",
        &[
            (1, 500, r#"{"node":"=left","v":"a,b"}"#),
            (1, 100, r#"{"node":"=left","v":9007199254740993}"#),
            (1, 100, r#"{"node":"=left","v":null}"#),
            (1, 200, r#"{"node":"=left"}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let field = metric("=left", "/a", "v");
    let ctl = ScanControl::default();
    let page = Reading::page(&ix, b, &field, 0, &ctl);
    assert_eq!(page.len(), 4);
    assert_eq!(page[0].value, Some(json!(9007199254740993u64)));
    assert_eq!(page[1].value, Some(Value::Null));
    assert!(page[2].value.is_none());
    let path = std::env::temp_dir().join(format!("test-mcap-history-{}.csv", std::process::id()));
    let job = HistoryExport::new(Arc::new(ix), field);
    let stage = job.prepare(&s, 0, path.clone(), &ctl).unwrap();
    stage.publish().unwrap();
    let csv = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let lines: Vec<_> = csv.lines().collect();
    assert_eq!(lines.len(), 5);
    assert!(lines[1].starts_with("100000000,2,\"'=left\",/a,v,9007199254740993,ok"));
    assert!(lines[2].ends_with(",null,ok"));
    assert!(lines[3].ends_with(",,missing"));
    assert!(lines[4].ends_with(",\"\"\"a,b\"\"\",ok"));
}
#[test]
fn session_roundtrip_keeps_inspector_without_saving_payloads() {
    let s = crate::test_bag::session("saved-panel");
    let (b, ix) = inspect(&s);
    let field = metric("test", "/a", "pos.x");
    let mut panel = Panel {
        node: "test".into(),
        line: Some(2),
        row: 2,
        fields: vec![field.clone(), metric("test", "/b", "pos.x")],
        pinned: HashSet::from([field.clone()]),
        align: Align::Nearest,
        list: true,
        hold: true,
        anchors: [Some(Anchor::new(&ix, b, 0)), Some(Anchor::new(&ix, b, 2))],
        ..Default::default()
    };
    panel.data.chart.view = Some((970_000_000, 1_040_000_000));
    panel.set_limit(
        &field,
        Bounds {
            low: Some(-10.),
            high: Some(4.),
        },
    );
    let mut ws = Workspace::default();
    ws.panels.insert(0, panel);
    let mut session = s.snapshot();
    session.mcap_panels = ws.save(&s);
    let json = serde_json::to_string(&session).unwrap();
    let decoded: neolog_core::SessionSnapshot = serde_json::from_str(&json).unwrap();
    let mut restored = Workspace {
        restored: decoded.mcap_panels,
        ..Default::default()
    };
    restored.restore_open(&s);
    let saved = &restored.panels[&0];
    assert_eq!(saved.fields.len(), 2);
    assert_eq!(saved.pair(&ix, b), Some((0, 2)));
    assert!(saved.pinned.contains(&field) && saved.hold && saved.list);
    assert_eq!(saved.limits[&field].low, Some(-10.));
    assert_eq!(saved.zoom, Some((970_000_000, 1_040_000_000)));
    assert!(saved.data.index.data.is_none());
    assert_eq!(saved.line, Some(2));
}

#[test]
fn real_buttons_switch_between_comparison_table_and_overview() {
    use egui::{vec2, Event, Pos2, Rect};
    let s = crate::test_bag::session("ab-menu");
    let ctx = egui::Context::default();
    let mut ws = Workspace::default();
    let mut time = 0.;
    let mut line = None;
    let mut frame = |ws: &mut Workspace, click: Option<(Pos2, bool)>| {
        time += 0.12;
        let input = egui::RawInput {
            time: Some(time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1340., 808.))),
            events: click.map_or_else(Vec::new, |(pos, pressed)| {
                vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: Default::default(),
                    },
                ]
            }),
            ..Default::default()
        };
        let out = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                line = ws.show(ui, &s, 0, line, &mut Vec::new()).line;
            });
        });
        out.shapes
            .into_iter()
            .filter_map(|shape| {
                let egui::Shape::Text(t) = shape.shape else {
                    return None;
                };
                let rect = Rect::from_min_size(t.pos, t.galley.size()).intersect(shape.clip_rect);
                rect.is_positive()
                    .then(|| (t.galley.text().to_string(), rect.center()))
            })
            .collect::<Vec<_>>()
    };
    let mut click = |ws: &mut Workspace, text: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let labels = frame(ws, None);
            if let Some((_, pos)) = labels.iter().find(|(label, _)| label == text) {
                for pressed in [true, false] {
                    frame(ws, Some((*pos, pressed)));
                }
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing {text}: {labels:?}"
            );
        }
    };
    click(&mut ws, "设 A");
    click(&mut ws, "00:00:01.050");
    click(&mut ws, "设 B");
    click(&mut ws, "仅差异");
    click(&mut ws, "pos.x · /a");
    click(&mut ws, "表格");
    click(&mut ws, "1970-01-01 00:00:00.950000000");
    assert_eq!(ws.panels[&0].line, Some(0));
    click(&mut ws, "导航");
    assert!(ws.layout.overview);
    click(&mut ws, "⇄");
    let (b, ix) = inspect(&s);
    assert_eq!(ws.panels[&0].pair(&ix, b), Some((2, 0)));
}

#[test]
fn ros2_manual_definition_updates_node_snapshot_and_typed_history() {
    use neolog_core::mcap::ros2::Definitions;
    let s = crate::test_bag::ros2("manual", false);
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    let mut defs = Definitions::default();
    defs.topics
        .insert("/motor/state".into(), "demo/Status".into());
    defs.types
        .insert("demo/msg/Status".into(), "uint32 wrong".into());
    assert!(b.preview_ros(1, &defs).is_err());
    assert!(b.attributes(1).unwrap().contains_key("@payload_bytes"));
    defs.types
        .insert("demo/msg/Status".into(), crate::test_bag::MOTOR.into());
    assert_eq!(b.preview_ros(1, &defs).unwrap()["drive.speed"], 13.);
    b.set_ros_definitions(std::sync::Arc::new(defs));
    let snap = Snapshot::read(&ix, b, "/robot/motor", 2, Align::Past, &Limits::new(), &ctl);
    let find = |name: &str| snap.cells.iter().find(|c| c.field.name == name).unwrap();
    let speed = find("drive.speed");
    assert_eq!(speed.value, Some(json!(18.25)));
    assert_eq!(speed.delta(), Some(5.25));
    let hist = History::build(
        &ix,
        b,
        &[
            (speed.field.clone(), egui::Color32::WHITE),
            (find("enabled").field.clone(), egui::Color32::RED),
        ],
        &ctl,
    );
    assert_eq!(
        hist.series[0]
            .points
            .iter()
            .map(|p| p.value)
            .collect::<Vec<_>>(),
        vec![12.5, 13., 18.25]
    );
    assert_eq!(hist.labels[1], vec!["false", "true"]);
    assert_eq!(hist.skipped, 0);
}

#[test]
fn ros2_directory_dependency_change_refreshes_selected_history_in_place() {
    use neolog_core::mcap::ros2::Definitions;
    let s = crate::test_bag::ros2("ros-dir-history", true);
    let b = s.doc(0).unwrap().bag().unwrap();
    let ctx = egui::Context::default();
    let mut ws = Workspace::default();
    ws.panels.insert(
        0,
        Panel {
            fields: vec![Field {
                node: "/robot/motor".into(),
                topic: "/motor/state".into(),
                name: "drive.speed".into(),
            }],
            ..Default::default()
        },
    );
    let mut original = None;
    for (kind, expected) in [("uint64", 18.25f64.to_bits() as f64), ("float64", 18.25)] {
        let mut defs = Definitions::default();
        let dir = Arc::make_mut(&mut defs.directory);
        dir.insert("demo/msg/Status".into(), "Drive drive\nbool enabled".into());
        dir.insert("demo/msg/Drive".into(), format!("{kind} speed"));
        b.set_ros_definitions(Arc::new(defs));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ws.show(ui, &s, 0, Some(2), &mut vec![]);
                });
            });
            let p = &ws.panels[&0];
            if let (Some(snapshot), Some(hist)) = (&p.data.snapshot.data, &p.data.history.data) {
                assert_eq!(p.row, 2);
                let cell = snapshot
                    .cells
                    .iter()
                    .find(|c| c.field.name == "drive.speed")
                    .unwrap();
                assert_eq!(cell.value.as_ref().unwrap().as_f64(), Some(expected));
                assert_eq!(hist.series[0].points[2].value, expected);
                let index = p.data.index.data.as_ref().unwrap();
                assert!(Arc::ptr_eq(
                    original.get_or_insert_with(|| index.clone()),
                    index
                ));
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
    }
}
