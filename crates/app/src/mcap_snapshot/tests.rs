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
        assert!(!labels.iter().any(|(s, _)| s == "消息定义"));
        let more = labels.iter().find(|(s, _)| s == "⋯").unwrap().1;
        for pressed in [true, false] {
            render(&mut ws, Some((more, pressed)));
        }
        render(&mut ws, None);
        let menu = render(&mut ws, None);
        assert!(menu.iter().any(|(s, _)| s == "消息定义"), "{menu:?}");
        for pressed in [true, false] {
            render(&mut ws, Some((more, pressed)));
        }
        render(&mut ws, None);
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
        desk: Desk {
            watches: vec![Watch {
                field: field.clone(),
                ..Default::default()
            }],
            ..Default::default()
        },
        align: Align::Nearest,
        list: true,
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
    assert!(saved.desk.watches[0].field == field && saved.list);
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
    click(&mut ws, "Topic");
    assert!(matches!(ws.panels[&0].page, Some(mcap_tree::Page::Topics)));
    click(&mut ws, "收藏");
    assert!(matches!(
        ws.panels[&0].page,
        Some(mcap_tree::Page::Favorites)
    ));
    click(&mut ws, "最近");
    click(&mut ws, "节点");
    assert!(ws.panels[&0].page.is_none());
    click(&mut ws, "⋯");
    click(&mut ws, "设 A");
    click(&mut ws, "00:00:01.050");
    click(&mut ws, "设 B");
    click(&mut ws, "仅差异");
    click(&mut ws, "pos.x · /a");
    click(&mut ws, "统计");
    assert!(ws.panels[&0].history_stats);
    click(&mut ws, "浮动");
    assert!(ws.panels[&0].history_float);
    click(&mut ws, "停靠");
    assert!(!ws.panels[&0].history_float);
    click(&mut ws, "表格");
    click(&mut ws, "1970-01-01 00:00:00.950000000");
    assert_eq!(ws.panels[&0].line, Some(0));
    click(&mut ws, "⋯");
    click(&mut ws, "时间导航条");
    click(&mut ws, "⋯");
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
        defs.bind(
            &b.ros_channels().next().unwrap(),
            true,
            neolog_core::mcap::ros2::Choice::Directory,
        );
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

#[test]
fn history_caches_hits_preserves_breaks_and_recovers_spikes_at_zoom() {
    let n = 20000u64;
    let values: Vec<_> = (0..n)
        .map(|i| {
            (
                1,
                1000 + i,
                match i {
                    8000 => r#"{"node":"test","x":777}"#,
                    8001 => r#"{"node":"test","x":-123}"#,
                    8002 => r#"{"node":"test"}"#,
                    _ => r#"{"node":"test","x":1}"#,
                },
            )
        })
        .collect();
    let s = crate::test_bag::custom("history-buckets", &values);
    let (b, ix) = inspect(&s);
    let field = [(metric("test", "/a", "x"), egui::Color32::WHITE)];
    let ctl = ScanControl::default();
    let slot = Arc::new(std::sync::Mutex::new(None));
    let h = History::progress(&ix, b, &field, &ctl, Some((8000, slot.clone())));
    let partial = slot.lock().unwrap().take().unwrap();
    assert_eq!(partial.series[0].points.len(), 1023);
    assert_eq!(partial.point(8001).unwrap().0, -123.);
    assert_eq!(h.gaps[0], vec![8002]);
    assert!(h.point(8002).is_none());
    assert_eq!(h.point(8003).unwrap().1, None);
    let pts = &h.series[0].points;
    assert!(pts.len() < 1000);
    assert!(pts.iter().any(|p| p.value == 777.) && pts.iter().any(|p| p.value == -123.));
    let detail = h.detail(&ix, b, (ix.time(b, 7990), ix.time(b, 8020)));
    assert!(detail[0].points.iter().any(|p| p.line == 8005));
    let again = History::build(&ix, b, &field, &ctl);
    assert!(Arc::ptr_eq(&again, &h));
    let c = ScanControl::default();
    c.cancel();
    let missing = [(metric("test", "/a", "y"), egui::Color32::WHITE)];
    assert!(History::build(&ix, b, &missing, &c).series.is_empty());
    assert_eq!(History::build(&ix, b, &missing, &ctl).series.len(), 1);
}

#[test]
fn weighted_lru_evicts_cold_entries_and_rejects_oversized_items() {
    let mut l = memo::Lru::<u8, u8, 10>::default();
    for i in 0..2 {
        l.put(i, Arc::new(i), 5);
    }
    assert!(l.get(&0).is_some());
    l.put(2, Arc::new(2), 5);
    assert!(l.get(&0).is_some() && l.get(&1).is_none() && l.get(&2).is_some());
    l.put(3, Arc::new(3), 11);
    assert!(l.get(&3).is_none());
}

#[test]
fn search_and_monitor_cross_nodes_with_typed_cdr_and_missing_samples() {
    let ctl = ScanControl::default();
    let s = crate::test_bag::ros2("p1-finder", true);
    let (b, ix) = inspect(&s);
    for q in ["type:float64", "name:drive.sPEED", "value:18.25"] {
        let result = Results::find(&ix, b, 2, Align::Past, q, &ctl);
        assert_eq!(result.hits.len(), 1, "{q}");
        assert_eq!(result.hits[0].field.name, "drive.speed");
    }
    let s = crate::test_bag::custom(
        "p1-watch",
        &[
            (1, 110, r#"{"node":"a","v":1}"#),
            (2, 115, r#"{"node":"b","v":2}"#),
            (1, 120, r#"{"node":"a","v":4}"#),
            (2, 125, r#"{"node":"b","v":6}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let unaligned = Results::find(&ix, b, 0, Align::Past, "name:v", &ctl);
    assert_eq!(unaligned.hits.len(), 2);
    assert!(unaligned.hits.iter().any(|h| !h.aligned));
    assert!(Results::find(&ix, b, 0, Align::Past, "value:2", &ctl)
        .hits
        .is_empty());
    let hits = Results::find(&ix, b, 2, Align::Past, "name:v", &ctl);
    assert_eq!(hits.hits.len(), 2);
    let fields = vec![metric("a", "/a", "v"), metric("b", "/b", "v")];
    let rows = monitor(&ix, b, 2, Align::Past, fields.clone(), &ctl);
    assert_eq!(rows[0].delta(), Some(3.));
    assert_eq!(rows[0].spark, vec![1., 4.]);
    assert_eq!(rows[1].value, Some(json!(2)));
    assert_eq!(rows[1].sample, Some(1));
    let rows = monitor(&ix, b, 2, Align::Exact, fields.clone(), &ctl);
    assert_eq!(rows[1].value, None);
    let mut p = Panel {
        clock: McapClock::PublishTime,
        ..Default::default()
    };
    p.desk.watches.push(Watch {
        field: fields[0].clone(),
        alias: "转速".into(),
        group: "发动机".into(),
        unit: "rpm".into(),
        precision: Some(2),
    });
    p.desk.plans.insert("motor".into(), p.desk.watches.clone());
    p.desk.search = "temporary".into();
    let p: Panel = serde_json::from_value(serde_json::to_value(p).unwrap()).unwrap();
    assert_eq!(p.clock, McapClock::PublishTime);
    assert_eq!(p.desk.plans["motor"][0].alias, "转速");
    assert_eq!(p.desk.watches[0].precision, Some(2));
    assert!(p.desk.search.is_empty());
}
#[test]
fn alternate_clocks_and_queries_use_identical_predecessors() {
    let mut s = crate::test_bag::custom(
        "p1-order",
        &[
            (
                1,
                100,
                r#"{"node":"a","stamp":3,"v":7,"ok":true,"mode":"run"}"#,
            ),
            (
                1,
                200,
                r#"{"node":"a","stamp":1,"v":2,"ok":true,"mode":"idle"}"#,
            ),
            (2, 250, r#"{"node":"a","v":99}"#),
            (
                1,
                300,
                r#"{"node":"a","stamp":2,"v":4,"ok":false,"mode":"idle"}"#,
            ),
            (1, 310, r#"{"node":"b","v":15}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    let a = Anchor::new(&ix, b, 0);
    let hdr = Index::with_clock(b, McapClock::HeaderStamp, &ctl);
    assert_eq!(hdr.all, vec![2, 4, 1, 3, 0]);
    assert_eq!(hdr.fallback, 2);
    assert_eq!(a.row(&hdr, b), Some(4));
    assert_eq!(hdr.nearest(b, 2_000_000_000), 3);
    let publish = Index::with_clock(b, McapClock::PublishTime, &ctl);
    assert_eq!(publish.time(b, 0), 90_000_000);
    let root = s.roots()[0];
    for (q, expected) in [
        ("attr:ok=true AND (attr:v>5 OR attr:v<1)", vec![0]),
        ("exists:mode attr:v=2..4", vec![1, 3]),
        ("transition@header:mode=idle->run", vec![0]),
        ("changed:mode", vec![1]),
        ("delta:v>1", vec![3]),
        ("delta@publish:v<=-5", vec![1]),
        ("rate@header:v>=3", vec![0]),
        ("rate:v>19 AND attr:ok=false", vec![3]),
        ("attr:mode=idle", vec![1, 3]),
        ("attr:v=7 AND run", vec![0]),
    ] {
        let v = s.fork_view(root, q).unwrap();
        let rows = (0..s.visible_len(v))
            .map(|i| s.line_ref(v, i).unwrap().line)
            .collect::<Vec<_>>();
        assert_eq!(rows, expected, "{q}");
    }
    let child = s.fork_view(root, "attr:v=4").unwrap();
    let leaf = s.fork_view(child, "changed:v").unwrap();
    assert_eq!(s.visible_len(leaf), 1);
    for q in [
        "attr:>2",
        "rate:v>abc",
        "attr:v=9..2",
        "exists:",
        "transition:v=2",
        "changed@bad:v",
    ] {
        assert!(neolog_core::filter::parse_query(q).is_err(), "{q}");
    }
}
#[test]
fn anomaly_navigation_uses_raw_history_and_breaks_at_missing_values() {
    let s = crate::test_bag::custom(
        "p1-events",
        &[
            (1, 100, r#"{"node":"a","v":1}"#),
            (1, 110, r#"{"node":"a","v":9}"#),
            (1, 120, r#"{"node":"a","v":10}"#),
            (1, 130, r#"{"node":"a","v":2}"#),
            (1, 140, r#"{"node":"a","v":14}"#),
            (1, 150, r#"{"node":"a"}"#),
            (1, 160, r#"{"node":"a","v":-1}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let ctl = ScanControl::default();
    let h = History::build(
        &ix,
        b,
        &[(metric("a", "/a", "v"), egui::Color32::WHITE)],
        &ctl,
    );
    let e = h.events(
        &ix,
        Bounds {
            high: Some(5.),
            low: None,
        },
        Some(7.),
        &ctl,
    );
    assert_eq!(e.alarms, vec![1, 4]);
    assert_eq!(e.recoveries, vec![3]);
    assert_eq!(e.jumps, vec![1, 3, 4]);
    assert_eq!(e.low, Some((6, -1.)));
    assert_eq!(e.high, Some((4, 14.)));
    assert_eq!(e.largest, Some((4, 12.)));
}

#[test]
fn custom_cdr_header_sync_and_predicate_use_loaded_definition() {
    use neolog_core::mcap::ros2::Definitions;
    let mut s = crate::test_bag::ros_samples("p1-header", false, [3, 1, 2].map(f64::from_bits));
    let b = s.doc(0).unwrap().bag().unwrap();
    let mut d = Definitions::default();
    d.topics
        .insert("/motor/state".into(), "demo/Stamped".into());
    d.types.insert(
        "demo/msg/Stamped".into(),
        "Header header\nbool enabled\n========\nMSG: demo/Header\nbuiltin_interfaces/Time stamp"
            .into(),
    );
    b.set_ros_definitions(Arc::new(d));
    let ix = Index::with_clock(b, McapClock::HeaderStamp, &ScanControl::default());
    assert_eq!(ix.fallback, 0);
    assert_eq!(ix.all, vec![1, 2, 0]);
    assert_eq!(ix.time(b, 1), 2_000_000_000);
    let v = s
        .fork_view(
            s.roots()[0],
            "changed@header:enabled AND attr:header.stamp.sec>2",
        )
        .unwrap();
    assert_eq!(s.visible_len(v), 1);
    assert_eq!(s.line_ref(v, 0), Some(LineRef::new(0, 0)));
}

#[test]
fn floating_attribute_tools_render_and_seek_across_topics() {
    use egui::{vec2, Event, Pos2, Rect};
    let s = crate::test_bag::session("p1-windows");
    let mut ws = Workspace::default();
    let ctx = egui::Context::default();
    let mut line = Some(0);
    let mut time = 0.;
    let mut frame = |ws: &mut Workspace, click: Option<(Pos2, bool)>| {
        time += 0.1;
        let input = egui::RawInput {
            time: Some(time),
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1180., 720.))),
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
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                line = ws.show(ui, &s, 0, line, &mut vec![]).line.or(line);
            });
        })
        .shapes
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
    let p = ws.panels.entry(0).or_default();
    p.desk.searching = true;
    p.desk.search = "topic:/b".into();
    let mut click = |ws: &mut Workspace, needle: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let labels = frame(ws, None);
            if let Some((_, pos)) = labels
                .iter()
                .find(|(v, _)| v == needle || (needle.starts_with('/') && v.contains(needle)))
            {
                for pressed in [true, false] {
                    frame(ws, Some((*pos, pressed)));
                }
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{needle} {labels:?}");
        }
    };
    click(&mut ws, "/b  /  pos.x");
    assert_eq!(ws.panels[&0].line, Some(1));
    assert_eq!(ws.panels[&0].fields, vec![metric("test", "/b", "pos.x")]);
    let d = &mut ws.panels.get_mut(&0).unwrap().desk;
    d.watching = true;
    d.watches = vec![Watch {
        field: metric("test", "/a", "pos.x"),
        ..Default::default()
    }];
    click(&mut ws, "叠加曲线");
    assert_eq!(ws.panels[&0].fields[0].topic, "/a");
    let d = &mut ws.panels.get_mut(&0).unwrap().desk;
    d.watching = false;
    d.navigation = true;
    click(&mut ws, "最大 3");
    assert_eq!(ws.panels[&0].line, Some(2));
}

#[test]
fn old_pins_merge_into_watches_once_preserving_aliases_and_visibility() {
    let a = metric("test", "/a", "pos.x");
    let b = metric("test", "/b", "pos.x");
    let mut p: Panel = serde_json::from_value(serde_json::json!({
        "pinned":[a,b],"desk":{"watches":[{"field":a,"alias":"速度"}]}
    }))
    .unwrap();
    p.migrate_watches();
    p.migrate_watches();
    p.sync_watch_rows();
    assert_eq!(p.desk.watches.len(), 2);
    assert_eq!(p.desk.watches[0].alias, "速度");
    assert_eq!(p.data.watch_rank[&b], 1);
    p.desk.hide_rows = true;
    p.sync_watch_rows();
    assert!(p.data.watch_rank.is_empty());
    assert_eq!(p.desk.watches.len(), 2);
    assert!(!p.toggle_watch(&b));
    assert_eq!(p.desk.watches.len(), 1);
    assert!(serde_json::to_value(&p).unwrap().get("pinned").is_none());
}
#[test]
fn history_requests_share_fields_and_full_track_statistics() {
    let s = crate::test_bag::session("unified-history");
    let (b, ix) = inspect(&s);
    let mut p = Panel::default();
    let req = |topic: &str, target| HistoryRequest {
        fields: vec![(topic.into(), "pos.x".into())],
        target,
        source: None,
    };
    p.resolve_history(&ix, b, req("/a", HistoryTarget::Samples));
    assert!(p.list && p.fields.len() == 1);
    p.resolve_history(&ix, b, req("/b", HistoryTarget::Overlay));
    p.resolve_history(&ix, b, req("/b", HistoryTarget::Overlay));
    assert_eq!(p.fields.len(), 2);
    let fields = p
        .fields
        .iter()
        .map(|f| (f.clone(), egui::Color32::WHITE))
        .collect::<Vec<_>>();
    let history = History::build(&ix, b, &fields, &Default::default());
    assert_eq!(history.summaries.len(), 2);
    assert!(history.summaries.iter().all(|s| s.contains("均值")));
    p.resolve_history(&ix, b, req("/b", HistoryTarget::Changes));
    assert!(p.mode == Mode::Changes && !p.list && p.fields.len() == 1);
}

#[test]
fn details_open_on_the_selected_publisher_when_topics_are_shared() {
    let s = crate::test_bag::custom(
        "shared-topic",
        &[
            (1, 100, r#"{"node":"one","v":1}"#),
            (1, 200, r#"{"node":"two","v":2}"#),
        ],
    );
    let (b, ix) = inspect(&s);
    let mut p = Panel {
        node: "one".into(),
        ..Default::default()
    };
    p.resolve_history(
        &ix,
        b,
        HistoryRequest {
            fields: vec![("/a".into(), "v".into())],
            target: HistoryTarget::Curve,
            source: Some(1),
        },
    );
    assert_eq!(p.fields, vec![metric("two", "/a", "v")]);
    assert_eq!(p.row, 1);
    assert_eq!(p.node, "two");
    p.select_node("one");
    assert_eq!(p.fields, vec![metric("two", "/a", "v")]);
}

#[test]
fn overlay_reveals_curves_from_a_collapsed_table_or_statistics() {
    let a = metric("test", "/a", "pos.x");
    let b = metric("test", "/b", "pos.x");
    for list in [false, true] {
        let mut p = Panel {
            fields: vec![a.clone()],
            mini: true,
            list,
            history_stats: !list,
            ..Default::default()
        };
        p.toggle_curve(&b);
        assert_eq!(p.fields, vec![a.clone(), b.clone()]);
        assert!(!p.mini && !p.list && !p.history_stats);
    }
}
