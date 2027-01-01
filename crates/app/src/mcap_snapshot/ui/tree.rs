use super::*;
use std::collections::BTreeMap;
pub(in crate::mcap_snapshot) enum AttrRow {
    Leaf(usize, Option<String>),
    Branch {
        key: String,
        name: String,
        level: usize,
        changed: usize,
        count: usize,
        first: usize,
    },
    Page {
        key: String,
        len: usize,
    },
}
fn parts(name: &str) -> Vec<&str> {
    // Escaped JSON keys can contain dots or brackets; keep their literal paths.
    if name.contains("[\"") {
        return vec![name];
    }
    let mut out = vec![];
    for part in name.split('.') {
        let mut rest = part;
        while let Some(i) = rest.find('[') {
            if i > 0 {
                out.push(&rest[..i]);
            }
            let Some(end) = rest[i..].find(']') else {
                return vec![name];
            };
            out.push(&rest[i..=i + end]);
            rest = &rest[i + end + 1..];
        }
        if !rest.is_empty() {
            out.push(rest);
        }
    }
    out
}
fn key(f: &Field, path: &str) -> String {
    format!("{}\0{}\0{}", f.node, f.topic, path)
}
#[derive(Default)]
struct Branch {
    count: usize,
    changed: usize,
    first: usize,
    children: BTreeMap<(usize, String), Branch>,
    leaf: Option<usize>,
    len: usize,
}
impl Branch {
    fn add(&mut self, s: &Snapshot, i: usize) {
        let cell = &s.cells[i];
        let mut node = self;
        let path = parts(&cell.field.name);
        for part in path {
            if part == "len" {
                node.len = cell
                    .value
                    .as_ref()
                    .and_then(Value::as_u64)
                    .unwrap_or_default() as usize;
            }
            let num = part.trim_matches(['[', ']']).parse::<usize>().unwrap_or(0);
            node = node.children.entry((num, part.into())).or_default();
            node.changed += usize::from(cell.changed());
            node.count += 1;
            node.first = i;
        }
        node.leaf = Some(i);
    }
    fn emit(&self, p: &Panel, s: &Snapshot, path: &str, level: usize, rows: &mut Vec<AttrRow>) {
        for ((_, name), node) in &self.children {
            let path = if path.is_empty() || name.starts_with('[') {
                format!("{path}{name}")
            } else {
                format!("{path}.{name}")
            };
            let field = &s.cells[node.first].field;
            let key = key(field, &path);
            if !node.children.is_empty() {
                rows.push(AttrRow::Branch {
                    key: key.clone(),
                    first: node.first,
                    name: name.clone(),
                    level,
                    changed: node.changed,
                    count: node.count,
                });
                if p.search.is_empty() && !p.changed_only && p.folded.contains(&key) {
                    continue;
                }
                if node.len > 256 {
                    rows.push(AttrRow::Page { key, len: node.len });
                }
                node.emit(p, s, &path, level + 1, rows);
            }
            if let Some(i) = node.leaf {
                rows.push(AttrRow::Leaf(
                    i,
                    Some(format!("{}{name}", "   ".repeat(level.min(9)))),
                ));
            }
        }
    }
}
pub(super) fn layout(p: &Panel, s: &Snapshot, ids: Vec<usize>) -> Vec<AttrRow> {
    let mut rows = vec![];
    let mut groups = BTreeMap::new();
    let mut pages = HashSet::new();
    for i in ids {
        let c = &s.cells[i];
        if p.tree_mode && !p.data.watch_rank.contains_key(&c.field) {
            groups
                .entry((&c.field.node, &c.field.topic))
                .or_insert_with(Branch::default)
                .add(s, i);
        } else {
            if let Some(path) = c.field.name.strip_suffix(".len") {
                if let Some(n) = c
                    .value
                    .as_ref()
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 256)
                {
                    let k = key(&c.field, path);
                    if pages.insert(k.clone()) {
                        rows.push(AttrRow::Page {
                            key: k,
                            len: n as usize,
                        });
                    }
                }
            }
            rows.push(AttrRow::Leaf(i, None));
        }
    }
    let multi = groups.len() > 1;
    for ((node, topic), group) in groups {
        if multi {
            let id = format!("{node}\0{topic}\0");
            let Some(v) = group.children.values().next() else {
                continue;
            };
            rows.push(AttrRow::Branch {
                key: id.clone(),
                first: v.first,
                name: topic.clone(),
                level: 0,
                changed: group.children.values().map(|b| b.changed).sum(),
                count: group.children.values().map(|b| b.count).sum(),
            });
            if p.folded.contains(&id) && p.search.is_empty() && !p.changed_only {
                continue;
            }
        }
        group.emit(p, s, "", usize::from(multi), &mut rows);
    }
    rows
}
fn json_branch(s: &Snapshot, f: &Field, parent: &str) -> Value {
    let mut root = Value::Null;
    let mut minima = HashMap::new();
    for c in s
        .cells
        .iter()
        .filter(|c| c.field.node == f.node && c.field.topic == f.topic)
    {
        for (idx, _) in c.field.name.match_indices('[') {
            if let Some(i) = c.field.name[idx + 1..]
                .split(']')
                .next()
                .and_then(|i| i.parse::<usize>().ok())
            {
                let min = minima.entry(&c.field.name[..idx]).or_insert(i);
                *min = (*min).min(i);
            }
        }
    }
    for c in s
        .cells
        .iter()
        .filter(|c| c.field.node == f.node && c.field.topic == f.topic)
    {
        if c.field.name.ends_with(".@folded") {
            continue;
        }
        let Some(v) = &c.value else { continue };
        let Some(path) = c
            .field
            .name
            .strip_prefix(parent)
            .filter(|tail| parent.is_empty() || tail.starts_with(['.', '[']))
        else {
            continue;
        };
        let mut target = &mut root;
        let mut base = parent.to_string();
        for part in parts(path) {
            if part == "len" && minima.contains_key(base.as_str()) {
                break;
            }
            if part.starts_with('[') && !part.contains('"') {
                if target.is_null() {
                    *target = Value::Array(Vec::new());
                }
                let Some(a) = target.as_array_mut() else {
                    break;
                };
                let i = part
                    .trim_matches(['[', ']'])
                    .parse::<usize>()
                    .unwrap_or(0)
                    .saturating_sub(*minima.get(base.as_str()).unwrap_or(&0));
                if i > 16384 {
                    break;
                }
                if a.len() <= i {
                    a.resize(i + 1, Value::Null);
                }
                target = &mut a[i];
                base.push_str(part);
            } else {
                if target.is_null() {
                    *target = Value::Object(Default::default());
                }
                if !target.is_object() {
                    break;
                }
                target = &mut target[part];
                if !base.is_empty() {
                    base.push('.');
                }
                base.push_str(part);
            }
            if base == c.field.name {
                *target = v.clone();
                break;
            }
        }
    }
    root
}
pub(super) fn paint(p: &mut Panel, ui: &mut Ui, frame: &Frame, s: &Snapshot, item: &AttrRow) {
    match item {
        AttrRow::Leaf(..) => {}
        AttrRow::Page { key, len } => {
            let pages = len.div_ceil(100);
            let cur = p.pages.get(key).copied().unwrap_or(0).min(pages - 1);
            let mut page = cur + 1;
            ui.horizontal(|ui| {
                ui.set_height(ROW);
                ui.weak(format!(
                    "{}  [{}–{}] / {len}",
                    key.rsplit('\0').next().unwrap(),
                    cur * 100,
                    ((cur + 1) * 100).min(*len) - 1
                ));
                if ui.add_enabled(cur > 0, egui::Button::new("◀")).clicked() {
                    page -= 1;
                }
                ui.add(
                    egui::DragValue::new(&mut page)
                        .range(1..=pages)
                        .suffix(format!("/{pages} 页")),
                );
                if ui
                    .add_enabled(cur + 1 < pages, egui::Button::new("▶"))
                    .clicked()
                {
                    page = (page + 1).min(pages);
                }
            });
            if page != cur + 1 {
                p.pages.insert(key.clone(), page - 1);
                p.revision += 1;
                p.data.table = None;
                ui.ctx().request_repaint();
            }
        }
        AttrRow::Branch {
            key,
            name,
            first,
            level,
            count,
            changed,
        } => {
            let folded = p.folded.contains(key) && p.search.is_empty() && !p.changed_only;
            let (r, resp) = row(ui, false);
            let prefix = if folded { "▶" } else { "▼" };
            let info = if folded && s.cells[*first].field.name.ends_with(".@folded") {
                if *changed > 0 {
                    "内容已变".to_string()
                } else {
                    "按需展开".to_string()
                }
            } else if *changed == 0 {
                format!("{count} 项")
            } else {
                format!("{count} 项 · {changed} 变化")
            };
            text(
                ui,
                r,
                5. + 12. * (*level).min(9) as f32,
                r.width() - 150.,
                &format!("{prefix}  {name}"),
                theme::p().text,
            );
            text(ui, r, r.width() - 146., r.width(), &info, theme::p().dim);
            if resp.clicked() {
                if !p.folded.remove(key) {
                    p.folded.insert(key.clone());
                }
                p.revision += 1;
                p.data.table = None;
                ui.ctx().request_repaint();
            }
            resp.context_menu(|ui| {
                let cell = &s.cells[*first];
                if let Some(sample) = cell.sample {
                    let line = frame.ix.all[sample as usize] as usize;
                    if frame.b.is_cdr(line) && ui.button("复制完整结构体 JSON").clicked() {
                        let doc = frame.s.doc(frame.id).unwrap().clone();
                        let path = key.rsplit('\0').next().unwrap().to_owned();
                        p.data.copy_error = None;
                        p.data.copy = Some(Job::start(move |_| {
                            let json = doc.bag().unwrap().ros_json(line, &path)?;
                            serde_json::to_string_pretty(&json).map_err(|e| e.to_string())
                        }));
                        ui.ctx().request_repaint();
                        ui.close_menu();
                    }
                }
                if folded {
                    ui.weak("展开后可复制当前页");
                    return;
                }
                if ui.button("复制结构体 JSON（已载入页）").clicked() {
                    let field = &s.cells[*first].field;
                    let json = json_branch(s, field, key.rsplit('\0').next().unwrap());
                    ui.ctx()
                        .copy_text(serde_json::to_string_pretty(&json).unwrap_or_default());
                    ui.close_menu();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_tree_fold_search_and_copy_preserve_paths() {
        let s = crate::test_bag::ros2("ros-tree", true);
        let b = s.doc(0).unwrap().bag().unwrap();
        assert_eq!(
            b.ros_json(2, "drive").unwrap(),
            serde_json::json!({"speed":18.25})
        );
        let ctl = neolog_core::session::ScanControl::default();
        let ix = Index::build(b, &ctl);
        let shot = Snapshot::read(&ix, b, "/robot/motor", 2, Align::Past, &Limits::new(), &ctl);
        let mut p = Panel {
            tree_mode: true,
            ..Default::default()
        };
        let ids: Vec<_> = (0..shot.cells.len()).collect();
        let entries = layout(&p, &shot, ids.clone());
        let field = &shot
            .cells
            .iter()
            .find(|c| c.field.name == "drive.speed")
            .unwrap()
            .field;
        assert_eq!(
            json_branch(&shot, field, "drive"),
            serde_json::json!({"speed":18.25})
        );
        let k = key(field, "drive");
        p.folded.insert(k.clone());
        assert_eq!(layout(&p, &shot, ids.clone()).len() + 1, entries.len());
        p.search = "speed".into();
        assert_eq!(layout(&p, &shot, ids).len(), entries.len());
        let collapsed = Snapshot::paged(
            &ix,
            b,
            Inspection {
                node: "/robot/motor",
                row: 2,
                mode: Align::Past,
                baseline: None,
                limits: &Limits::new(),
                pins: &HashSet::new(),
            },
            &ctl,
            &Pages::from([(k, usize::MAX)]),
            false,
        );
        assert!(collapsed
            .cells
            .iter()
            .any(|c| c.field.name == "drive.@folded" && c.changed()));
        assert!(!collapsed
            .cells
            .iter()
            .any(|c| c.field.name == "drive.speed"));
    }
}
