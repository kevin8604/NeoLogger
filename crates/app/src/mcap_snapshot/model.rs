use super::*;
use neolog_core::{session::ScanControl, McapPayloadKind, Severity};
use std::collections::BTreeMap;

#[derive(Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Past,
    Exact,
    Nearest,
}

#[derive(Default)]
pub struct Index {
    pub(super) memo: memo::Memo,
    pub clock: McapClock,
    pub fallback: usize,
    times: Vec<i64>,
    // Rows are positions on the selected clock; only all[] contains file line IDs.
    pub all: Vec<u32>,
    pub owner: Vec<u32>,
    pub streams: Vec<Stream>,
    pub nodes: BTreeMap<String, Vec<usize>>,
    pub tree: BTreeMap<String, bool>,
    pub warnings: Vec<u32>,
}
pub struct Stream {
    pub node: String,
    pub topic: String,
    pub rows: Vec<u32>,
}
#[derive(Clone, Default, Debug, Hash, PartialEq, Eq, Serialize, Deserialize, Ord, PartialOrd)]
pub struct Field {
    pub node: String,
    pub topic: String,
    pub name: String,
}

pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .filter(|(i, _)| *i > 0)
        .map(|(i, _)| &path[..i])
        .chain(std::iter::once(path))
}
impl Index {
    #[cfg(test)]
    pub fn build(b: &McapBag, ctl: &ScanControl) -> Self {
        Self::with_clock(b, McapClock::LogTime, ctl)
    }
    pub fn with_clock(b: &McapBag, clock: McapClock, ctl: &ScanControl) -> Self {
        let (times, fallback) = b.synchronized_times(clock, Some(ctl));
        let mut ix = Self {
            clock,
            times,
            fallback,
            ..Default::default()
        };
        if ctl.cancelled() {
            return ix;
        }
        let mut order = Vec::new();
        if clock != McapClock::LogTime {
            order.extend(0..b.len() as u32);
            order.sort_unstable_by_key(|&l| (ix.times[l as usize], l));
        }
        let mut ids = HashMap::new();
        for i in 0..b.len() {
            if i % 4096 == 0 {
                ctl.report(i, b.len());
                if ctl.cancelled() {
                    break;
                }
            }
            let line = order.get(i).map_or_else(|| b.log_line(i), |&l| l as usize);
            if b.payload_kind(line) != Some(McapPayloadKind::Message) {
                continue;
            }
            let topic = b.topic(line);
            let node = match b.node(line) {
                "" | "-" => topic,
                n => n,
            };
            let id = *ids.entry((node, topic)).or_insert_with(|| {
                let id = ix.streams.len();
                ix.streams.push(Stream {
                    node: node.into(),
                    topic: topic.into(),
                    rows: Vec::new(),
                });
                ix.nodes.entry(node.into()).or_default().push(id);
                for path in ancestors(node) {
                    ix.tree
                        .entry(path.into())
                        .and_modify(|branch| *branch |= path != node)
                        .or_insert(path != node);
                }
                id
            });
            let row = ix.all.len() as u32;
            ix.streams[id].rows.push(row);
            if b.severity(line) >= Severity::Warn {
                ix.warnings.push(row)
            }
            ix.all.push(line as u32);
            ix.owner.push(id as u32);
        }
        ix
    }
    pub fn line_time(&self, b: &McapBag, line: usize) -> i64 {
        self.times
            .get(line)
            .copied()
            .unwrap_or_else(|| b.clock(line))
    }
    pub fn time(&self, b: &McapBag, row: u32) -> i64 {
        self.line_time(b, self.all[row as usize] as usize)
    }
    pub fn row(&self, b: &McapBag, line: usize) -> Option<u32> {
        if line >= b.len() {
            return None;
        }
        self.all
            .binary_search_by_key(&(self.line_time(b, line), line as u32), |&l| {
                (self.line_time(b, l as usize), l)
            })
            .ok()
            .map(|i| i as u32)
    }
    pub fn stream(&self, f: &Field) -> Option<usize> {
        self.nodes
            .get(&f.node)?
            .iter()
            .copied()
            .find(|&id| self.streams[id].topic == f.topic)
    }
    // Resolve an offset within one stream, never borrow the next sample in Past.
    pub fn sample(&self, b: &McapBag, id: usize, row: u32, mode: Align) -> Option<usize> {
        let rows = &self.streams[id].rows;
        let t = self.time(b, row);
        let end = rows.partition_point(|&r| self.time(b, r) <= t);
        if self.owner[row as usize] as usize == id {
            return rows.binary_search(&row).ok();
        }
        let prev = end.checked_sub(1);
        let distance = |i: usize| self.time(b, rows[i]).abs_diff(t);
        match mode {
            Align::Exact => prev.filter(|&i| distance(i) == 0),
            Align::Nearest
                if end < rows.len() && prev.is_none_or(|i| distance(end) < distance(i)) =>
            {
                Some(end)
            }
            _ => prev,
        }
    }
    pub fn gap(&self, b: &McapBag, row: u32, ms: u64) -> bool {
        ms > 0
            && row > 0
            && self.time(b, row).abs_diff(self.time(b, row - 1)) > ms.saturating_mul(1_000_000)
    }
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub cells: Vec<Cell>,
    pub pair: Option<(u32, u32)>,
    pub changed: HashSet<String>,
    pub alarms: HashSet<String>,
    pub errors: Vec<String>,
}
#[derive(Clone)]
pub struct Cell {
    pub field: Field,
    pub sample: Option<u32>,
    pub has_prev: bool,
    pub before_sample: Option<u32>,
    pub value: Option<Value>,
    pub prev: Option<Value>,
    pub spark: Vec<f64>,
}
impl Cell {
    pub fn changed(&self) -> bool {
        self.value != self.prev && self.has_prev
    }
    pub fn delta(&self) -> Option<f64> {
        let a = self.prev.as_ref()?;
        let b = self.value.as_ref()?;
        let integer = |v: &Value| {
            v.as_i64()
                .map(i128::from)
                .or_else(|| v.as_u64().map(i128::from))
        };
        if let (Some(av), Some(bv)) = (integer(a), integer(b)) {
            return Some((bv - av) as f64);
        }
        Some(b.as_f64()? - a.as_f64()?)
    }
    pub fn query(&self) -> Option<String> {
        let topic = neolog_core::topics_query(std::slice::from_ref(&self.field.topic));
        let predicate = neolog_core::filter::exact_term(
            &format!("mcap.attr:{}", self.field.name),
            &self.value.as_ref()?.to_string(),
        );
        Some(format!("{topic} {predicate}"))
    }
}
#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Bounds {
    pub low: Option<f64>,
    pub high: Option<f64>,
}
impl Bounds {
    pub fn alarm(self, n: f64) -> bool {
        self.low.is_some_and(|v| n < v) || self.high.is_some_and(|v| n > v)
    }
}
pub type Limits = HashMap<Field, Bounds>;

pub struct Inspection<'a> {
    pub node: &'a str,
    pub row: u32,
    pub mode: Align,
    pub baseline: Option<u32>,
    pub limits: &'a Limits,
    pub pins: &'a HashSet<Field>,
}
impl Snapshot {
    #[cfg(test)]
    pub fn read(
        ix: &Index,
        b: &McapBag,
        node: &str,
        row: u32,
        mode: Align,
        limits: &Limits,
        ctl: &ScanControl,
    ) -> Self {
        Self::inspect(
            ix,
            b,
            Inspection {
                node,
                row,
                mode,
                limits,
                baseline: None,
                pins: &HashSet::new(),
            },
            ctl,
        )
    }
    #[cfg(test)]
    pub fn inspect(ix: &Index, b: &McapBag, request: Inspection<'_>, ctl: &ScanControl) -> Self {
        Self::paged(ix, b, request, ctl, &Pages::new(), false)
    }
    pub fn paged(
        ix: &Index,
        b: &McapBag,
        request: Inspection<'_>,
        ctl: &ScanControl,
        pages: &Pages,
        fast: bool,
    ) -> Self {
        let Inspection {
            node,
            row,
            mode,
            limits,
            baseline,
            pins,
        } = request;
        let key = memo::ShotKey(
            b.definition_revision(),
            node.into(),
            row,
            mode,
            baseline,
            pages.clone(),
            fast,
        );
        let cacheable = pins.is_empty() && limits.is_empty();
        if cacheable {
            if let Some(s) = ix.memo.shots.lock().unwrap().get(&key) {
                return (*s).clone();
            }
        }
        let mut out = Self {
            pair: baseline.map(|a| (a, row)),
            ..Default::default()
        };
        let time = ix.time(b, row);
        let first = ix
            .all
            .partition_point(|&l| ix.line_time(b, l as usize) < time);
        let mut ids: HashSet<_> = ix.nodes[node].iter().copied().collect();
        ids.extend(pins.iter().filter_map(|k| ix.stream(k)));
        let end = ix
            .all
            .partition_point(|&l| ix.line_time(b, l as usize) <= time);
        ids.extend(ix.owner[first..end].iter().map(|&id| id as usize));
        // Even if two samples share a timestamp, keep warnings from both.
        let start = ix.warnings.partition_point(|&r| (r as usize) < first);
        for &r in ix.warnings[start..]
            .iter()
            .take_while(|&&r| (r as usize) < end)
        {
            let stream = &ix.streams[ix.owner[r as usize] as usize];
            out.alarms.extend(ancestors(&stream.node).map(String::from));
        }
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort_unstable();
        for id in ids {
            if ctl.cancelled() {
                break;
            }
            let stream = &ix.streams[id];
            let local = stream.node == node;
            let external: Vec<_> = pins
                .iter()
                .filter(|k| k.node == stream.node && k.topic == stream.topic)
                .collect();
            let selected = local || !external.is_empty();
            let rows = &stream.rows;
            let idx = ix.sample(b, id, row, mode);
            let sample = idx.map(|i| rows[i]);
            // For an unmatched clock expose field names only, never the reference value.
            let i = idx
                .or_else(|| ix.sample(b, id, row, Align::Nearest))
                .unwrap();
            let prefix = format!("{}\0{}\0", stream.node, stream.topic);
            let pages = pages
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|s| (s.to_owned(), *v)))
                .collect::<Pages>();
            let read = |i: usize| {
                let line = ix.all[rows[i] as usize] as usize;
                let mut values = ix.memo.read(b, line, &pages)?;
                if b.is_cdr(line) && (!pins.is_empty() || !limits.is_empty()) {
                    let extra = pins
                        .iter()
                        .chain(limits.keys())
                        .filter(|k| {
                            k.node == stream.node
                                && k.topic == stream.topic
                                && !values.contains_key(&k.name)
                        })
                        .map(|k| k.name.as_str())
                        .collect::<Vec<_>>();
                    if !extra.is_empty() {
                        Arc::make_mut(&mut values).extend(b.selected_attributes(line, &extra)?);
                    }
                }
                Ok::<_, String>(values)
            };
            let current = match read(i) {
                Ok(v) => v,
                Err(e) => {
                    if selected {
                        out.errors.push(format!("{} · {e}", stream.topic))
                    }
                    out.alarms.extend(ancestors(&stream.node).map(String::from));
                    Arc::default()
                }
            };
            let previous = match baseline {
                Some(a) => ix.sample(b, id, a, mode),
                None => idx.and_then(|i| i.checked_sub(1)),
            };
            let prev = match previous.map(read) {
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    if selected {
                        out.errors.push(format!("{} · {e}", stream.topic))
                    }
                    Arc::default()
                }
                None => Arc::default(),
            };
            let changed = if baseline.is_some() {
                if idx.is_none() {
                    !prev.is_empty()
                } else {
                    current != prev
                }
            } else {
                sample.is_some_and(|r| ix.time(b, r) == time) && i > 0 && current != prev
            };
            if changed {
                out.changed
                    .extend(ancestors(&stream.node).map(String::from))
            }
            if sample.is_some_and(|r| {
                b.severity(ix.all[r as usize] as usize) >= Severity::Warn
                    || limits.iter().any(|(f, limit)| {
                        f.node == stream.node
                            && f.topic == stream.topic
                            && current
                                .get(&f.name)
                                .and_then(Value::as_f64)
                                .is_some_and(|v| limit.alarm(v))
                    })
            }) {
                out.alarms.extend(ancestors(&stream.node).map(String::from))
            }
            if !selected {
                continue;
            }
            let mut sparks: HashMap<String, Vec<f64>> = HashMap::new();
            if !fast
                && baseline.is_none()
                && idx.is_some()
                && current.values().any(Value::is_number)
            {
                for j in i.saturating_sub(15)..i.saturating_sub(1) {
                    if ctl.cancelled() {
                        return out;
                    }
                    if let Ok(values) = read(j) {
                        for (k, v) in values.iter() {
                            if let Some(x) = v.as_f64() {
                                sparks.entry(k.clone()).or_default().push(x)
                            }
                        }
                    }
                }
            }
            let mut keys: std::collections::BTreeSet<_> =
                prev.keys().chain(current.keys()).cloned().collect();
            keys.extend(external.iter().map(|k| k.name.clone()));
            for name in keys {
                if !local && !external.iter().any(|k| k.name == name) {
                    continue;
                }
                let value = current.get(&name).cloned();
                let before = prev.get(&name).cloned();
                let mut spark = sparks.remove(&name).unwrap_or_default();
                if let Some(x) = before.as_ref().and_then(Value::as_f64) {
                    spark.push(x)
                }
                if let Some(x) = value
                    .as_ref()
                    .and_then(Value::as_f64)
                    .filter(|_| idx.is_some())
                {
                    spark.push(x)
                }
                out.cells.push(Cell {
                    field: Field {
                        node: stream.node.clone(),
                        topic: stream.topic.clone(),
                        name,
                    },
                    sample,
                    has_prev: baseline.is_some() || previous.is_some(),
                    before_sample: previous.map(|j| rows[j]),
                    value: idx.and(value),
                    prev: before,
                    spark,
                });
            }
        }
        if cacheable && !ctl.cancelled() && out.errors.is_empty() {
            let size = out.bytes() + memo::page_bytes(pages) + node.len();
            ix.memo
                .shots
                .lock()
                .unwrap()
                .put(key, Arc::new(out.clone()), size);
        }
        out
    }
}

pub fn display(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}
mod history;
pub use history::{Events, History};
