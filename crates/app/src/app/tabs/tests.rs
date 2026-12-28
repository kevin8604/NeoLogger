use super::*;
use egui::{Event, PointerButton, Pos2, Rect};

fn workspace() -> (NeoLogApp, [ViewId; 6]) {
    let mut s = Session::new(PluginRegistry::new(builtin_plugins()));
    let d = s.open_text(
        "app.log",
        "ERROR camera timeout\nERROR network\nWARN retry\nWARN timeout\n",
    );
    let root = s.create_doc_view(d).unwrap();
    let error = s.fork_view(root, "ERROR").unwrap();
    let warn = s.fork_view(root, "WARN").unwrap();
    let timeout = s.fork_view(error, "timeout").unwrap();
    let network = s.fork_view(error, "network").unwrap();
    let retry = s.fork_view(warn, "retry").unwrap();
    let mut app = NeoLogApp::with_session(s, vec![root], Default::default(), Default::default());
    app.filter_bar_open = false;
    app.record_leaf();
    (app, [root, error, warn, timeout, network, retry])
}

#[test]
fn branch_memory_is_independent_and_exact_navigation_always_wins() {
    let (mut app, [root, error, warn, timeout, _, retry]) = workspace();
    app.perform_tab(Action::Select(error));
    app.perform_tab(Action::Select(timeout));
    app.last_scroll_offset = 15.;
    app.perform_tab(Action::Select(warn));
    assert_eq!(app.active, [root, warn]);
    app.perform_tab(Action::Select(retry));
    app.perform_tab(Action::Select(error));
    assert_eq!(app.active, [root, error, timeout]);
    assert_eq!(app.last_scroll_offset, 15.);
    assert_eq!(app.filter_input, "timeout");
    app.perform_tab(Action::Select(warn));
    assert_eq!(app.active, [root, warn, retry]);
    app.perform_tab(Action::Exact(warn));
    assert_eq!(app.active, [root, warn]);
    app.perform_tab(Action::Exact(root));
    assert_eq!(app.active, [root]);
    assert!(!app.can_replace());
    app.perform_tab(Action::Select(error));
    assert_eq!(app.active, [root, error, timeout]);
    let other = app.session.duplicate_view(root).unwrap();
    app.perform_tab(Action::Select(other));
    app.perform_tab(Action::Select(root));
    assert_eq!(app.active, [root, error, timeout]);
    assert_eq!(
        app.snapshot().leaves.into_iter().collect::<HashMap<_, _>>(),
        app.leaves
    );
}

#[test]
fn levels_collapse_without_empty_strips_and_tree_preserves_branches() {
    let (mut app, [root, error, warn, timeout, network, retry]) = workspace();
    let s = &mut app.session;
    let plain = s.duplicate_view(root).unwrap();
    assert!(levels(s, &[plain]).is_empty());
    assert_eq!(levels(s, &[root]), [root]);
    assert_eq!(levels(s, &[root, error, timeout]), [error]);
    assert_eq!(
        visible_tree(s, root, &HashSet::from([error])),
        [(root, 0), (error, 1), (warn, 1), (retry, 2)]
    );
    assert_eq!(
        visible_tree(s, root, &HashSet::new()),
        [
            (root, 0),
            (error, 1),
            (timeout, 2),
            (network, 2),
            (warn, 1),
            (retry, 2)
        ]
    );
    let mut parent = timeout;
    for _ in 0..12 {
        let child = s.fork_view(parent, "camera").unwrap();
        let path = s.view_path(child);
        assert_eq!(levels(s, &path), &path[path.len() - 2..path.len() - 1]);
        assert_eq!(
            levels(s, &s.view_path(parent)),
            &path[path.len() - 2..path.len() - 1]
        );
        parent = child;
    }
}

#[test]
fn closing_branches_keeps_pins_and_releases_split_and_stale_destinations() {
    let (mut app, [root, error, warn, timeout, network, retry]) = workspace();
    app.perform_tab(Action::Exact(timeout));
    app.perform_tab(Action::Side(network));
    app.perform_tab(Action::Pin(timeout));
    app.perform_tab(Action::Close(root));
    assert!(app.session.view(root).is_some());
    app.perform_tab(Action::Others(warn));
    assert!(app.session.view(error).is_some());
    assert_eq!(app.side_view, Some(network));
    app.perform_tab(Action::Pin(timeout));
    app.perform_tab(Action::Others(warn));
    assert!(app.session.view(error).is_none());
    assert!(app.session.view(network).is_none());
    assert_eq!(app.side_view, None);
    assert_eq!(app.active, [root, warn]);
    app.perform_tab(Action::Exact(retry));
    app.perform_tab(Action::Close(retry));
    assert_eq!(app.active, [root, warn]);
    assert_eq!(app.leaves[&root], warn);
    assert!(app
        .leaves
        .values()
        .all(|&id| app.session.view(id).is_some()));
    app.perform_tab(Action::Duplicate(warn));
    let copy = *app.active.last().unwrap();
    assert_ne!(copy, warn);
    assert_eq!(app.session.siblings(copy), [warn, copy]);
    app.perform_tab(Action::Close(copy));
    assert_eq!(app.active, [root]);
}

#[derive(Default)]
struct UiTest {
    ctx: egui::Context,
    time: f64,
    labels: Vec<(String, Rect)>,
    height: f32,
    width: Option<f32>,
}
impl UiTest {
    fn frame(&mut self, app: &mut NeoLogApp, events: Vec<Event>) {
        self.time += 0.05;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                vec2(self.width.unwrap_or(1250.), 710.),
            )),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let out = self.ctx.run(input, |ctx| {
            app.handle_shortcuts(ctx);
            app.top_bar(ctx);
            self.height = ctx.available_rect().top();
        });
        self.labels = out
            .shapes
            .iter()
            .filter_map(|s| {
                if let egui::Shape::Text(t) = &s.shape {
                    Some((
                        t.galley.text().to_owned(),
                        Rect::from_min_size(t.pos, t.galley.size()),
                    ))
                } else {
                    None
                }
            })
            .collect();
    }
    fn pos(&self, label: &str) -> Pos2 {
        self.labels
            .iter()
            .find(|(text, _)| text.contains(label))
            .unwrap_or_else(|| panic!("missing {label} in {:?}", self.labels))
            .1
            .center()
    }
    fn button(&mut self, app: &mut NeoLogApp, pos: Pos2, button: PointerButton, pressed: bool) {
        self.frame(
            app,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
    fn click(&mut self, app: &mut NeoLogApp, label: &str, button: PointerButton) {
        // A newly opened strip may first expand the panel’s previous clip rectangle.
        self.frame(app, vec![]);
        self.frame(app, vec![]);
        let pos = self.pos(label);
        self.button(app, pos, button, true);
        self.button(app, pos, button, false);
    }
    fn key(&mut self, app: &mut NeoLogApp, key: Key, modifiers: Modifiers) {
        self.frame(
            app,
            vec![Event::Key {
                key,
                modifiers,
                pressed: true,
                repeat: false,
                physical_key: None,
            }],
        );
    }
}

#[test]
fn f2_shortcuts_toggle_and_cycle_bookmarks_without_renaming() {
    let (mut app, [root, ..]) = workspace();
    let mut ui = UiTest::default();
    let lines = [0, 1, 3].map(|row| app.session.line_ref(root, row).unwrap());
    for line in lines {
        app.selected = Some(line);
        ui.key(&mut app, Key::F2, Modifiers::CTRL);
        assert!(app.session.is_bookmarked(line));
        assert_eq!(app.selected, Some(line));
    }
    ui.key(&mut app, Key::F2, Modifiers::NONE);
    assert_eq!(app.selected, Some(lines[0]));
    ui.key(&mut app, Key::F2, Modifiers::SHIFT);
    assert_eq!(app.selected, Some(lines[2]));
    ui.key(&mut app, Key::F2, Modifiers::CTRL);
    assert!(!app.session.is_bookmarked(lines[2]));
    assert!(!app.rename_open);
    ui.key(&mut app, Key::F2, Modifiers::ALT);
    assert!(app.rename_open);
}

#[test]
fn headless_nested_tabs_keyboard_tree_and_middle_click() {
    let (mut app, [root, error, _, timeout, network, _]) = workspace();
    let mut ui = UiTest::default();
    ui.frame(&mut app, vec![]);
    let shallow = ui.height;
    ui.click(&mut app, "ERROR", PointerButton::Primary);
    assert_eq!(app.active, [root, error]);
    ui.click(&mut app, "timeout", PointerButton::Primary);
    assert_eq!(app.active, [root, error, timeout]);
    assert!(
        (ui.height - shallow).abs() < 2.,
        "{} -> {}",
        shallow,
        ui.height
    );
    ui.key(&mut app, Key::Tab, Modifiers::CTRL);
    assert_eq!(app.active.last(), Some(&network));
    ui.key(&mut app, Key::Tab, Modifiers::CTRL | Modifiers::SHIFT);
    assert_eq!(app.active.last(), Some(&timeout));
    ui.key(&mut app, Key::ArrowUp, Modifiers::ALT);
    assert_eq!(app.active, [root, error]);
    ui.click(&mut app, "视图树", PointerButton::Primary);
    assert!(ui.ctx.memory(|m| m.is_popup_open(tree_id())));
    ui.frame(&mut app, vec![]);
    ui.frame(&mut app, vec![]);
    assert!(ui.labels.iter().any(|(s, _)| s == "retry"));
    ui.key(&mut app, Key::Escape, Modifiers::NONE);
    assert!(!ui.ctx.memory(|m| m.is_popup_open(tree_id())));
    ui.click(&mut app, "network", PointerButton::Middle);
    assert!(app.session.view(network).is_none());
    assert_eq!(app.active, [root, error]);
}

#[test]
fn headless_drag_only_changes_sibling_order() {
    let (mut app, [root, error, warn, ..]) = workspace();
    let mut ui = UiTest::default();
    ui.frame(&mut app, vec![]);
    ui.frame(&mut app, vec![]);
    let a = ui.pos("WARN");
    let b = ui.pos("ERROR");
    ui.button(&mut app, a, PointerButton::Primary, true);
    ui.frame(&mut app, vec![Event::PointerMoved(a.lerp(b, 0.35))]);
    ui.frame(&mut app, vec![Event::PointerMoved(b)]);
    ui.button(&mut app, b, PointerButton::Primary, false);
    assert_eq!(app.session.siblings(error), [warn, error]);
    assert_eq!(app.active, [root]);
}

#[test]
fn headless_deep_navigation_and_tree_in_a_narrow_window() {
    let (mut app, [root, _, _, timeout, _, retry]) = workspace();
    let mut id = timeout;
    for i in 0..6 {
        id = app.session.fork_view(id, "camera").unwrap();
        app.session
            .set_view_meta(id, &format!("nested group number {i}"), "");
    }
    app.perform_tab(Action::Exact(id));
    let mut ui = UiTest {
        width: Some(720.),
        ..Default::default()
    };
    ui.frame(&mut app, vec![]);
    ui.frame(&mut app, vec![]);
    let nested_height = ui.height;
    assert!(nested_height < 100., "navigation height: {nested_height}");
    assert!(ui.labels.iter().any(|(s, r)| s == "…" && r.max.x < 720.));
    assert!(
        ui.labels
            .iter()
            .any(|(s, r)| s.contains("nested") && s.contains("5  1") && r.max.x < 720.),
        "{:?}",
        ui.labels
    );
    ui.click(&mut app, "…", PointerButton::Primary);
    ui.frame(&mut app, vec![]);
    assert!(ui.ctx.memory(|m| m.is_popup_open(tree_id())));
    ui.click(&mut app, "retry", PointerButton::Primary);
    assert_eq!(app.active.last(), Some(&retry));
    assert!(!ui.ctx.memory(|m| m.is_popup_open(tree_id())));
    ui.click(&mut app, "全部", PointerButton::Primary);
    assert_eq!(app.active, [root]);
    assert!(app.session.view(id).is_some());
    let empty = app.session.duplicate_view(root).unwrap();
    app.perform_tab(Action::Exact(empty));
    for _ in 0..3 {
        ui.frame(&mut app, vec![]);
    }
    assert!(
        ui.height + 18. < nested_height,
        "empty {}, nested {}",
        ui.height,
        nested_height
    );
    assert!(!ui.labels.iter().any(|(s, _)| s.contains("ERROR")));
}

#[test]
fn headless_double_click_renames_only_the_target_tab() {
    let (mut app, [_, error, ..]) = workspace();
    let mut ui = UiTest::default();
    ui.click(&mut app, "ERROR", PointerButton::Primary);
    assert!(!app.rename_open);
    ui.click(&mut app, "ERROR", PointerButton::Primary);
    assert!(app.rename_open);
    assert_eq!(app.rename_target, Some(error));
}

#[test]
fn replacing_an_automatic_title_preserves_custom_labels() {
    let (mut app, [_, error, _, timeout, ..]) = workspace();
    app.session.update_view(error, "WARN").unwrap();
    assert_eq!(app.session.view(error).unwrap().title, "WARN");
    app.session.set_view_meta(error, "My branch", "note");
    app.session.update_view(error, "ERROR").unwrap();
    assert_eq!(app.session.view(error).unwrap().title, "My branch");
    assert_eq!(app.session.view(timeout).unwrap().parent, Some(error));
}

#[test]
fn selecting_active_file_returns_to_all_and_plus_targets_its_own_level() {
    let (mut app, [root, error, _, timeout, ..]) = workspace();
    app.filter_bar_open = true;
    app.perform_tab(Action::Select(timeout));
    app.perform_tab(Action::Select(root));
    assert_eq!(app.active, [root]);
    assert!(app.filter_input.is_empty());
    app.perform_tab(Action::Select(error));
    assert_eq!(app.active, [root, error, timeout]);
    app.perform_tab(Action::New(error));
    assert_eq!(app.active, [root, error]);
    assert!(app.filter_focus && app.filter_input.is_empty());
    assert_eq!(app.session.view(error).unwrap().query, "ERROR");
    assert_eq!(app.session.view(timeout).unwrap().parent, Some(error));
}
#[test]
fn close_shortcuts_rebuild_only_the_intended_branch() {
    let (mut app, [root, error, warn, timeout, ..]) = workspace();
    let mut ui = UiTest::default();
    app.perform_tab(Action::Exact(timeout));
    ui.key(&mut app, Key::W, Modifiers::CTRL);
    assert_eq!(app.active, [root, error]);
    assert!(app.session.view(warn).is_some());
    assert!(app.session.view(timeout).is_none());
    let (tab, leaf) = app.tabs.closed.pop().unwrap();
    assert_eq!(app.session.reopen_tab(&tab, false).unwrap(), timeout);
    assert_eq!(leaf, timeout);
    assert_eq!(app.session.visible_len(timeout), 1);
    ui.key(&mut app, Key::W, Modifiers::CTRL | Modifiers::SHIFT);
    assert!(app.active.is_empty());
    let (tab, _) = app.tabs.closed.pop().unwrap();
    assert_eq!(app.session.reopen_tab(&tab, false).unwrap(), root);
    assert_eq!(app.session.view_path(timeout), [root, error, timeout]);
    assert_eq!(app.session.visible_len(timeout), 1);
}
#[test]
fn palette_and_peek_do_not_add_chrome_rows() {
    let (mut app, [root, ..]) = workspace();
    let mut ui = UiTest {
        width: Some(680.),
        ..Default::default()
    };
    ui.frame(&mut app, vec![]);
    let height = ui.height;
    ui.key(&mut app, Key::P, Modifiers::CTRL | Modifiers::SHIFT);
    assert!(app.chrome.palette.is_some());
    ui.key(&mut app, Key::Escape, Modifiers::NONE);
    app.selected = app.session.line_ref(root, 0);
    ui.key(&mut app, Key::Enter, Modifiers::ALT);
    assert_eq!(app.tools.peek, app.selected);
    assert_eq!(height, ui.height);
    ui.key(&mut app, Key::Escape, Modifiers::NONE);
    assert!(app.tools.peek.is_none());
}
#[test]
fn panel_layout_and_narrow_status_can_render_together() {
    let (mut app, [root, error, _, timeout, ..]) = workspace();
    app.filter_bar_open = true;
    app.perform_tab(Action::Exact(timeout));
    app.selected = app.session.line_ref(root, 0);
    app.place_side(error);
    app.details.open = true;
    app.tools.peek = app.selected;
    let ctx = egui::Context::default();
    for width in [620., 1280., 720.] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 650.))),
                ..Default::default()
            },
            |ctx| {
                app.top_bar(ctx);
                egui::TopBottomPanel::bottom("status-test").show(ctx, |ui| app.status_bar(ui));
                app.message_panel(ctx);
                assert!(ctx.available_rect().height() > 525.);
                assert!(ctx.available_rect().width() >= width - 1.);
                egui::CentralPanel::default().show(ctx, |ui| app.main_view(ui));
                app.show_peek(ctx);
            },
        );
    }
}
#[test]
fn inspector_steps_in_focused_pane_and_ratio_sync_respects_ends() {
    let (mut app, [root, error, ..]) = workspace();
    app.details.open = true;
    let mut ui = UiTest::default();
    app.selected = app.session.line_ref(root, 0);
    ui.key(&mut app, Key::ArrowDown, Modifiers::NONE);
    assert_eq!(app.selected, app.session.line_ref(root, 1));
    app.place_side(error);
    app.details.side = true;
    app.side_selected = app.session.line_ref(error, 1);
    ui.key(&mut app, Key::ArrowUp, Modifiers::NONE);
    assert_eq!(app.side_selected, app.session.line_ref(error, 0));
    assert_eq!(app.selected, app.session.line_ref(root, 1));
    app.tools.split.mode = workspace_ui::Sync::Ratio;
    app.align_split(root, app.session.visible_len(root) - 1, error, true);
    assert!(matches!(app.side_scroll, Some(log_view::Scroll::Row(1))));
}

#[test]
fn keyboard_palette_opens_a_command_and_navigates_to_a_filtered_tab() {
    let (mut app, [_, _, _, timeout, ..]) = workspace();
    let ctx = egui::Context::default();
    let frame = |app: &mut NeoLogApp, events: Vec<Event>| {
        let _ = ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                app.handle_shortcuts(ctx);
                app.palette_ui(ctx);
            },
        );
    };
    let enter = Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    app.launch_palette(false);
    frame(&mut app, vec![]);
    frame(&mut app, vec![Event::Text("columns".into())]);
    frame(&mut app, vec![enter.clone()]);
    assert!(app.columns);
    app.launch_palette(true);
    frame(&mut app, vec![]);
    frame(&mut app, vec![Event::Text("timeout".into())]);
    frame(&mut app, vec![enter]);
    assert_eq!(app.active.last(), Some(&timeout));
}
