use super::*;
use neolog_core::session::ScanControl;
use std::collections::BTreeMap;

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Watch {
    pub field: Field,
    pub alias: String,
    pub group: String,
    pub unit: String,
    pub precision: Option<usize>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Desk {
    pub hide_rows: bool,
    pub watches: Vec<Watch>,
    pub plans: BTreeMap<String, Vec<Watch>>,
    #[serde(skip)]
    pub plan: String,
    #[serde(skip)]
    pub searching: bool,
    #[serde(skip)]
    pub focus_search: bool,
    #[serde(skip)]
    pub watching: bool,
    #[serde(skip)]
    pub search: String,
    #[serde(skip)]
    pub group: Option<String>,
    #[serde(skip)]
    pub edit: Option<Field>,
    #[serde(skip)]
    pub navigation: bool,
    pub step: Option<f64>,
}
#[derive(Default)]
pub(super) struct DeskCache {
    pub search: Cache<(u32, Align, String), Results>,
    pub events: Cache<(Field, Bounds, Option<f64>), Events>,
    pub watch: Cache<(u32, Align, Vec<Field>), Vec<Cell>>,
}
pub(super) struct Hit {
    pub field: Field,
    pub ty: String,
    pub value: String,
    pub row: u32,
    pub aligned: bool,
}
#[derive(Default)]
pub(super) struct Results {
    pub hits: Vec<Hit>,
    pub skipped: usize,
    pub missing: usize,
    pub truncated: bool,
}
impl Results {
    pub fn find(
        ix: &Index,
        b: &McapBag,
        row: u32,
        align: Align,
        query: &str,
        ctl: &ScanControl,
    ) -> Self {
        let query = query.trim().to_lowercase();
        let (scope, needle) = query
            .split_once(':')
            .filter(|(k, _)| matches!(*k, "type" | "name" | "value" | "node" | "topic"))
            .unwrap_or(("", &query));
        let contains = |v: &str| v.to_lowercase().contains(needle);
        let mut res = Self::default();
        for (id, s) in ix.streams.iter().enumerate() {
            if ctl.cancelled() {
                break;
            }
            ctl.report(id, ix.streams.len());
            let at = ix.sample(b, id, row, align);
            let aligned = at.is_some();
            if !aligned {
                res.missing += 1;
            }
            // An unmatched stream can still contribute names and types.
            // Do not leak future values into Past or Exact.
            let Some(at) = at.or_else(|| ix.sample(b, id, row, Align::Nearest)) else {
                continue;
            };
            let sample = s.rows[at];
            let start = res.hits.len();
            let stream_match = (matches!(scope, "" | "node") && contains(&s.node))
                || (matches!(scope, "" | "topic") && contains(&s.topic));
            let result = b.visit_attributes(ix.all[sample as usize] as usize, |name, spec, v| {
                if ctl.cancelled() {
                    return false;
                }
                let kind = ui::kind(Some(&v));
                let text = || display(&v);
                if stream_match
                    || (matches!(scope, "" | "name") && contains(name))
                    || (matches!(scope, "" | "type") && (contains(kind) || contains(spec)))
                    || (aligned && matches!(scope, "" | "value") && contains(&text()))
                {
                    if res.hits.len() >= 10000 {
                        res.truncated = true;
                        return false;
                    }
                    res.hits.push(Hit {
                        field: Field {
                            node: s.node.clone(),
                            topic: s.topic.clone(),
                            name: name.into(),
                        },
                        ty: if spec.is_empty() {
                            kind.into()
                        } else {
                            spec.into()
                        },
                        value: if aligned {
                            text().chars().take(256).collect()
                        } else {
                            "— 未对齐，点击定位到最近采样".into()
                        },
                        aligned,
                        row: sample,
                    });
                }
                true
            });
            if res.truncated {
                break;
            }
            if result.is_err() {
                res.hits.truncate(start);
                res.skipped += 1;
            }
        }
        res
    }
}

// One projection for all monitored fields of a stream, per sample.
pub(super) fn monitor(
    ix: &Index,
    b: &McapBag,
    row: u32,
    align: Align,
    fields: Vec<Field>,
    ctl: &ScanControl,
) -> Vec<Cell> {
    let mut groups = BTreeMap::<usize, Vec<usize>>::new();
    let mut cells = fields
        .iter()
        .enumerate()
        .map(|(i, field)| {
            if let Some(id) = ix.stream(field) {
                groups.entry(id).or_default().push(i);
            }
            Cell {
                field: field.clone(),
                prev: None,
                value: None,
                has_prev: false,
                before_sample: None,
                sample: None,
                spark: vec![],
            }
        })
        .collect::<Vec<_>>();
    for (id, ids) in groups {
        let Some(at) = ix.sample(b, id, row, align) else {
            continue;
        };
        let rows = &ix.streams[id].rows;
        let names = ids
            .iter()
            .map(|&i| fields[i].name.as_str())
            .collect::<Vec<_>>();
        for (j, &sample) in rows
            .iter()
            .enumerate()
            .take(at + 1)
            .skip(at.saturating_sub(15))
        {
            if ctl.cancelled() {
                return vec![];
            }
            let Ok(mut attrs) = b.selected_attributes(ix.all[sample as usize] as usize, &names)
            else {
                for &i in &ids {
                    cells[i].spark.clear();
                }
                continue;
            };
            for &i in &ids {
                let c = &mut cells[i];
                let v = attrs.remove(&c.field.name);
                if let Some(n) = v.as_ref().and_then(Value::as_f64) {
                    c.spark.push(n);
                } else {
                    c.spark.clear();
                }
                if j == at {
                    c.sample = Some(sample);
                    c.value = v;
                } else if j + 1 == at {
                    c.before_sample = Some(sample);
                    c.has_prev = true;
                    c.prev = v;
                }
            }
        }
    }
    cells
}

impl Panel {
    pub(super) fn migrate_watches(&mut self) {
        let mut seen = HashSet::new();
        self.desk.watches.retain(|w| seen.insert(w.field.clone()));
        for field in std::mem::take(&mut self.legacy_pins)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        {
            if seen.insert(field.clone()) {
                self.desk.watches.push(Watch {
                    field,
                    ..Default::default()
                });
            }
        }
    }
    pub(super) fn sync_watch_rows(&mut self) {
        let rank = &mut self.data.watch_rank;
        let rows = if self.desk.hide_rows {
            &[][..]
        } else {
            self.desk.watches.as_slice()
        };
        if rows.len() == rank.len()
            && rows
                .iter()
                .enumerate()
                .all(|(i, w)| rank.get(&w.field) == Some(&i))
        {
            return;
        }
        rank.clear();
        rank.extend(rows.iter().enumerate().map(|(i, w)| (w.field.clone(), i)));
        self.data.table = None;
        self.revision += 1;
    }
    pub(super) fn toggle_watch(&mut self, field: &Field) -> bool {
        if let Some(i) = self.desk.watches.iter().position(|w| &w.field == field) {
            self.desk.watches.remove(i);
            false
        } else {
            self.desk.watches.push(Watch {
                field: field.clone(),
                group: self.desk.group.clone().unwrap_or_default(),
                ..Default::default()
            });
            true
        }
    }
}
