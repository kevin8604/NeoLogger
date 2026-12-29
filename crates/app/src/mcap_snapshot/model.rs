use super::*;
use neolog_core::{session::ScanControl, McapPayloadKind, Severity};
use std::collections::BTreeMap;

#[derive(Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Past,
    Exact,
    Nearest,
}

#[derive(Default)]
pub struct Index {
    // Rows are positions on the recording clock; only all[] contains file line IDs.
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
    pub fn build(b: &McapBag, ctl: &ScanControl) -> Self {
        let mut ix = Self::default();
        let mut ids = HashMap::new();
        for i in 0..b.len() {
            if i % 4096 == 0 {
                ctl.report(i, b.len());
                if ctl.cancelled() {
                    break;
                }
            }
            let line = b.log_line(i);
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
    pub fn time(&self, b: &McapBag, row: u32) -> i64 {
        b.clock(self.all[row as usize] as usize)
    }
    pub fn row(&self, b: &McapBag, line: usize) -> Option<u32> {
        if line >= b.len() {
            return None;
        }
        self.all
            .binary_search_by_key(&(b.clock(line), line as u32), |&l| (b.clock(l as usize), l))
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

#[derive(Default)]
pub struct Snapshot {
    pub cells: Vec<Cell>,
    pub pair: Option<(u32, u32)>,
    pub changed: HashSet<String>,
    pub alarms: HashSet<String>,
    pub errors: Vec<String>,
}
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
    pub fn inspect(ix: &Index, b: &McapBag, request: Inspection<'_>, ctl: &ScanControl) -> Self {
        let Inspection {
            node,
            row,
            mode,
            limits,
            baseline,
            pins,
        } = request;
        let mut out = Self {
            pair: baseline.map(|a| (a, row)),
            ..Default::default()
        };
        let time = ix.time(b, row);
        let first = ix.all.partition_point(|&l| b.clock(l as usize) < time);
        let mut ids: HashSet<_> = ix.nodes[node].iter().copied().collect();
        ids.extend(pins.iter().filter_map(|k| ix.stream(k)));
        let end = ix.all.partition_point(|&l| b.clock(l as usize) <= time);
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
            let read = |i: usize| b.attributes(ix.all[rows[i] as usize] as usize);
            let mut current = match read(i) {
                Ok(v) => v,
                Err(e) => {
                    if selected {
                        out.errors.push(format!("{} · {e}", stream.topic))
                    }
                    out.alarms.extend(ancestors(&stream.node).map(String::from));
                    BTreeMap::new()
                }
            };
            let previous = match baseline {
                Some(a) => ix.sample(b, id, a, mode),
                None => idx.and_then(|i| i.checked_sub(1)),
            };
            let mut prev = match previous.map(read) {
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    if selected {
                        out.errors.push(format!("{} · {e}", stream.topic))
                    }
                    BTreeMap::new()
                }
                None => BTreeMap::new(),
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
            if baseline.is_none() && idx.is_some() && current.values().any(Value::is_number) {
                for j in i.saturating_sub(15)..i.saturating_sub(1) {
                    if ctl.cancelled() {
                        return out;
                    }
                    if let Ok(values) = read(j) {
                        for (k, v) in values {
                            if let Some(x) = v.as_f64() {
                                sparks.entry(k).or_default().push(x)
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
                let value = current.remove(&name);
                let before = prev.remove(&name);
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
        out
    }
}

pub fn display(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}
#[derive(Default)]
pub struct History {
    pub series: Arc<Vec<chart::PlotSeries>>,
    pub labels: Vec<Vec<String>>,
    pub changes: Vec<u32>,
    pub skipped: usize,
    pub stats: String,
}
// Decode a record once for all overlaid fields on the same stream.
#[derive(Default)]
struct Track {
    points: Vec<chart::PlotPoint>,
    labels: Vec<String>,
    codes: HashMap<String, usize>,
}
impl Track {
    fn push(&mut self, row: u32, t: i64, v: &Value) {
        let n = if let Some(n) = v.as_f64().filter(|_| self.labels.is_empty()) {
            n
        } else {
            let first = self.labels.is_empty();
            let mut encode = |text: String| {
                if let Some(code) = self.codes.get(&text) {
                    return *code as f64;
                }
                let id = self.labels.len();
                self.codes.insert(text.clone(), id);
                self.labels.push(text);
                id as f64
            };
            if first {
                for point in &mut self.points {
                    point.value = encode(point.value.to_string());
                }
            }
            encode(v.to_string())
        };
        self.points.push(chart::PlotPoint {
            time_ns: t,
            line: row as usize,
            value: n,
        });
    }
    fn stats(&self) -> String {
        if !self.labels.is_empty() {
            return format!("{} 种状态", self.labels.len());
        }
        if self.points.is_empty() {
            return String::new();
        }
        let (mut min, mut max, mut mean) = (f64::INFINITY, f64::NEG_INFINITY, 0.);
        for (i, p) in self.points.iter().enumerate() {
            min = min.min(p.value);
            max = max.max(p.value);
            mean += (p.value - mean) / (i + 1) as f64;
        }
        format!("最小 {min}   最大 {max}   均值 {mean:.3}")
    }
}
impl History {
    pub fn build(
        ix: &Index,
        b: &McapBag,
        fields: &[(Field, egui::Color32)],
        ctl: &ScanControl,
    ) -> Self {
        let mut result = Self::default();
        let mut groups = BTreeMap::new();
        let mut tracks: Vec<_> = fields.iter().map(|_| Track::default()).collect();
        for (k, (field, _)) in fields.iter().enumerate() {
            if let Some(id) = ix.stream(field) {
                groups.entry(id).or_insert_with(Vec::new).push(k);
            }
        }
        let total = groups.keys().map(|&id| ix.streams[id].rows.len()).sum();
        let mut done = 0;
        for (id, keys) in groups {
            let wanted = keys
                .iter()
                .map(|&k| fields[k].0.name.as_str())
                .collect::<Vec<_>>();
            let mut last = None;
            for &r in &ix.streams[id].rows {
                if ctl.cancelled() {
                    return Self::default();
                }
                if done % 128 == 0 {
                    ctl.report(done, total);
                }
                done += 1;
                let Ok(mut attrs) = b.selected_attributes(ix.all[r as usize] as usize, &wanted)
                else {
                    result.skipped += 1;
                    continue;
                };
                for &k in &keys {
                    let value = attrs.remove(&fields[k].0.name);
                    if let Some(v) = &value {
                        tracks[k].push(r, ix.time(b, r), v);
                    }
                    if k == 0 {
                        if last.as_ref().is_some_and(|previous| *previous != value) {
                            result.changes.push(r)
                        }
                        last = Some(value);
                    }
                }
            }
        }
        let mut series = Vec::new();
        for (track, (field, color)) in tracks.into_iter().zip(fields) {
            if series.is_empty() {
                result.stats = track.stats();
            }
            result.labels.push(track.labels);
            series.push(chart::PlotSeries {
                name: format!("{} · {} · {}", field.node, field.topic, field.name),
                color: *color,
                points: track.points,
            });
        }
        result.series = Arc::new(series);
        result
    }
    pub fn point(&self, row: u32) -> Option<(chart::PlotPoint, Option<f64>)> {
        let pts = &self.series.first()?.points;
        let i = pts.binary_search_by_key(&(row as usize), |p| p.line).ok()?;
        Some((pts[i], i.checked_sub(1).map(|j| pts[j].value)))
    }
    pub fn value(&self, n: f64) -> String {
        self.labels
            .first()
            .and_then(|l| l.get(n as usize))
            .cloned()
            .unwrap_or_else(|| n.to_string())
    }
}
