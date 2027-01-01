use super::*;
use std::sync::Mutex;
type Fields = [(Field, egui::Color32)];
type Preview = Arc<Mutex<Option<Arc<History>>>>;
const DETAIL: usize = 16384;
const BLOCK: usize = 128;

#[derive(Default)]
pub struct History {
    pub series: Arc<Vec<chart::PlotSeries>>,
    pub labels: Vec<Vec<String>>,
    pub changes: Vec<u32>,
    pub skipped: usize,
    pub stats: String,
    pub summaries: Vec<String>,
    pub gaps: Vec<Vec<u32>>,
    tracks: Vec<Track>,
}
#[derive(Default)]
struct Track {
    id: Option<usize>,
    offset: usize,
    // Time and row are already in Index. NaN marks a missing or bad sample.
    values: Vec<f64>,
    labels: Vec<String>,
    codes: HashMap<String, usize>,
    levels: Vec<Vec<Bucket>>,
    gaps: Vec<u32>,
}
#[derive(Clone, Copy, Default)]
struct Bucket {
    first: usize,
    last: usize,
    min: usize,
    max: usize,
    sum: f64,
    count: usize,
}
impl Bucket {
    fn merge(&mut self, other: Self, values: &[f64]) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = other;
            return;
        }
        self.last = other.last;
        if values[self.min] > values[other.min] {
            self.min = other.min;
        }
        if values[self.max] < values[other.max] {
            self.max = other.max;
        }
        self.sum += other.sum;
        self.count += other.count;
    }
    fn from(values: &[f64], lo: usize, hi: usize) -> Self {
        let mut out = Self::default();
        for i in lo..hi {
            let n = values[i];
            if n.is_finite() {
                out.merge(
                    Self {
                        first: i,
                        last: i,
                        min: i,
                        max: i,
                        sum: n,
                        count: 1,
                    },
                    values,
                );
            }
        }
        out
    }
}
impl Track {
    fn code(&mut self, text: String) -> f64 {
        if let Some(c) = self.codes.get(&text) {
            return *c as f64;
        }
        let id = self.labels.len();
        self.codes.insert(text.clone(), id);
        self.labels.push(text);
        id as f64
    }
    fn push(&mut self, row: u32, v: Option<&Value>) {
        let n = if let Some(v) = v {
            if let Some(n) = v.as_f64().filter(|_| self.labels.is_empty()) {
                n
            } else {
                if self.labels.is_empty() {
                    for i in 0..self.values.len() {
                        let n = self.values[i];
                        if n.is_finite() {
                            self.values[i] = self.code(n.to_string());
                        }
                    }
                }
                self.code(v.to_string())
            }
        } else {
            if self.values.last().is_none_or(|n| n.is_finite()) {
                self.gaps.push(row);
            }
            f64::NAN
        };
        self.values.push(n);
    }
    fn aggregate(&mut self, ctl: &ScanControl) -> String {
        let mut total = Bucket::default();
        let mut level = vec![];
        for start in (0..self.values.len()).step_by(BLOCK) {
            if ctl.cancelled() {
                return String::new();
            }
            let bucket = Bucket::from(&self.values, start, (start + BLOCK).min(self.values.len()));
            total.merge(bucket, &self.values);
            level.push(bucket);
        }
        while level.len() > 1 {
            let parents = level
                .chunks(16)
                .map(|group| {
                    let mut p = Bucket::default();
                    for &b in group {
                        p.merge(b, &self.values);
                    }
                    p
                })
                .collect();
            self.levels.push(level);
            level = parents;
        }
        if !self.labels.is_empty() {
            format!("{} 种状态", self.labels.len())
        } else if total.count == 0 {
            "无有效采样".into()
        } else {
            format!(
                "最小 {}   最大 {}   均值 {:.3}",
                self.values[total.min],
                self.values[total.max],
                total.sum / total.count as f64
            )
        }
    }
    fn points(&self, ix: &Index, b: &McapBag, range: Option<(i64, i64)>) -> Vec<chart::PlotPoint> {
        let Some(id) = self.id else { return vec![] };
        let rows = &ix.streams[id].rows[self.offset..self.offset + self.values.len()];
        let (lo, hi) = range.map_or((0, rows.len()), |(a, z)| {
            (
                rows.partition_point(|&r| ix.time(b, r) < a)
                    .saturating_sub(1),
                (rows.partition_point(|&r| ix.time(b, r) <= z) + 1).min(rows.len()),
            )
        });
        let mut out = Vec::new();
        let mut emit = |i: usize| {
            let row = rows[i];
            if self.values[i].is_finite()
                && out
                    .last()
                    .is_none_or(|p: &chart::PlotPoint| p.line < row as usize)
            {
                out.push(chart::PlotPoint {
                    time_ns: ix.time(b, row),
                    line: row as usize,
                    value: self.values[i],
                });
            }
        };
        if hi.saturating_sub(lo) <= DETAIL {
            for i in lo..hi {
                emit(i);
            }
        } else {
            let mut step = BLOCK;
            let mut level = 0;
            while step * 2048 < hi - lo && level + 1 < self.levels.len() {
                step *= 16;
                level += 1;
            }
            for j in lo / step..hi.div_ceil(step) {
                let start = lo.max(j * step);
                let end = hi.min((j + 1) * step);
                let a = if end - start == step {
                    self.levels[level][j]
                } else {
                    Bucket::from(&self.values, start, end)
                };
                if a.count != 0 {
                    for i in [a.first, a.min.min(a.max), a.min.max(a.max), a.last] {
                        emit(i);
                    }
                }
            }
        }
        out
    }
}
impl History {
    #[cfg(test)]
    pub fn build(ix: &Index, b: &McapBag, fields: &Fields, ctl: &ScanControl) -> Arc<Self> {
        Self::progress(ix, b, fields, ctl, None)
    }
    pub fn progress(
        ix: &Index,
        b: &McapBag,
        fields: &Fields,
        ctl: &ScanControl,
        preview: Option<(u32, Preview)>,
    ) -> Arc<Self> {
        let key = (
            b.definition_revision(),
            fields.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
        );
        if let Some(h) = ix.memo.history.lock().unwrap().get(&key) {
            return h;
        }
        if let Some((row, slot)) = preview.filter(|_| {
            fields.iter().any(|(k, _)| {
                ix.stream(k)
                    .is_some_and(|i| ix.streams[i].rows.len() > DETAIL)
            })
        }) {
            let first = Self::scan(ix, b, fields, ctl, Some(row));
            if !ctl.cancelled() {
                *slot.lock().unwrap() = Some(Arc::new(first));
            }
        }
        let h = Arc::new(Self::scan(ix, b, fields, ctl, None));
        if !ctl.cancelled() && b.definition_revision() == key.0 {
            ix.memo
                .history
                .lock()
                .unwrap()
                .put(key, h.clone(), h.bytes());
        }
        h
    }
    fn scan(
        ix: &Index,
        b: &McapBag,
        fields: &Fields,
        ctl: &ScanControl,
        focus: Option<u32>,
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
            let rows = &ix.streams[id].rows;
            let (start, end) = focus.map_or((0, rows.len()), |r| {
                let mid = rows.partition_point(|&v| v < r);
                (mid.saturating_sub(512), (mid + 512).min(rows.len()))
            });
            for &k in &keys {
                tracks[k].id = Some(id);
                tracks[k].offset = start;
                tracks[k].values.reserve_exact(end - start);
            }
            let wanted = keys
                .iter()
                .map(|&k| fields[k].0.name.as_str())
                .collect::<Vec<_>>();
            let mut last = None;
            for &r in &rows[start..end] {
                if ctl.cancelled() {
                    return Self::default();
                }
                if done % 128 == 0 {
                    ctl.report(done, total);
                }
                done += 1;
                match b.selected_attributes(ix.all[r as usize] as usize, &wanted) {
                    Ok(mut attrs) => {
                        for &k in &keys {
                            let v = attrs.remove(&fields[k].0.name);
                            tracks[k].push(r, v.as_ref());
                            if k == 0 {
                                if last.as_ref().is_some_and(|prev| *prev != v) {
                                    result.changes.push(r);
                                }
                                last = Some(v);
                            }
                        }
                    }
                    Err(_) => {
                        for &k in &keys {
                            tracks[k].push(r, None);
                        }
                        last = None;
                        result.skipped += 1;
                    }
                }
            }
        }
        let mut series = vec![];
        for (tr, (field, color)) in tracks.iter_mut().zip(fields) {
            if ctl.cancelled() {
                return Self::default();
            }
            let stats = tr.aggregate(ctl);
            result.summaries.push(format!(
                "{} 条采样 · {} 处缺失 · {}",
                tr.values.len(),
                tr.gaps.len(),
                stats
            ));
            if series.is_empty() {
                result.stats = stats;
            }
            tr.codes = HashMap::new();
            result.labels.push(std::mem::take(&mut tr.labels));
            result.gaps.push(std::mem::take(&mut tr.gaps));
            series.push(chart::PlotSeries {
                name: format!("{} · {} · {}", field.node, field.topic, field.name),
                color: *color,
                points: tr.points(ix, b, None),
            });
        }
        result.series = Arc::new(series);
        result.tracks = tracks;
        result
    }
    fn bytes(&self) -> usize {
        1024 + self
            .summaries
            .iter()
            .map(|s| 24 + s.capacity())
            .sum::<usize>()
            + self.changes.capacity() * 4
            + self
                .tracks
                .iter()
                .map(|t| {
                    t.values.capacity() * 8
                        + t.levels
                            .iter()
                            .map(|v| v.capacity() * std::mem::size_of::<Bucket>())
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self
                .labels
                .iter()
                .flatten()
                .map(|v| v.capacity() + 24)
                .sum::<usize>()
            + self.gaps.iter().map(|v| v.capacity() * 4).sum::<usize>()
            + self
                .series
                .iter()
                .map(|s| {
                    s.name.len() * 2 + s.points.capacity() * std::mem::size_of::<chart::PlotPoint>()
                })
                .sum::<usize>()
    }
    pub fn detail(
        &self,
        ix: &Index,
        b: &McapBag,
        range: (i64, i64),
    ) -> Arc<Vec<chart::PlotSeries>> {
        Arc::new(
            self.series
                .iter()
                .zip(&self.tracks)
                .map(|(s, t)| {
                    if t.values.len() <= DETAIL {
                        return s.clone();
                    }
                    let mut points = t.points(ix, b, Some(range));
                    if let Some(p) = s
                        .points
                        .first()
                        .filter(|v| points.first().is_none_or(|a| a.line > v.line))
                    {
                        points.insert(0, *p);
                    }
                    if let Some(p) = s
                        .points
                        .last()
                        .filter(|v| points.last().is_none_or(|a| a.line < v.line))
                    {
                        points.push(*p);
                    }
                    chart::PlotSeries {
                        name: s.name.clone(),
                        color: s.color,
                        points,
                    }
                })
                .collect(),
        )
    }
    pub fn point(&self, index: usize) -> Option<(f64, Option<f64>)> {
        let track = self.tracks.first()?;
        let i = index.checked_sub(track.offset)?;
        let v = *track.values.get(i)?;
        v.is_finite().then(|| {
            (
                v,
                i.checked_sub(1)
                    .map(|j| track.values[j])
                    .filter(|n| n.is_finite()),
            )
        })
    }
    pub fn value(&self, n: f64) -> String {
        self.labels
            .first()
            .and_then(|l| l.get(n as usize))
            .cloned()
            .unwrap_or_else(|| n.to_string())
    }
}

// Use the complete, undecimated primary series. A missing sample cuts the
// segment: never infer a step or a recovery across a decoding failure.
#[derive(Default)]
pub struct Events {
    pub low: Option<(u32, f64)>,
    pub high: Option<(u32, f64)>,
    pub largest: Option<(u32, f64)>,
    pub alarms: Vec<u32>,
    pub recoveries: Vec<u32>,
    pub jumps: Vec<u32>,
}
impl History {
    pub fn events(
        &self,
        ix: &Index,
        bounds: Bounds,
        step: Option<f64>,
        ctl: &ScanControl,
    ) -> Events {
        let mut e = Events::default();
        let Some(track) = self.tracks.first() else {
            return e;
        };
        let Some(id) = track.id else { return e };
        if self.labels.first().is_some_and(|v| !v.is_empty()) {
            return e;
        }
        let mut previous: Option<f64> = None;
        for (i, &x) in track.values.iter().enumerate() {
            if i % 4096 == 0 && ctl.cancelled() {
                return Events::default();
            }
            if !x.is_finite() {
                previous = None;
                continue;
            }
            let r = ix.streams[id].rows[track.offset + i];
            if e.low.is_none_or(|(_, v)| x < v) {
                e.low = Some((r, x));
            }
            if e.high.is_none_or(|(_, v)| x > v) {
                e.high = Some((r, x));
            }
            let was = previous.is_some_and(|v| bounds.alarm(v));
            let now = bounds.alarm(x);
            if now && !was {
                e.alarms.push(r);
            }
            if was && !now {
                e.recoveries.push(r);
            }
            if let Some(v) = previous {
                let d = (x - v).abs();
                if d > 0. && e.largest.is_none_or(|(_, old)| old < d) {
                    e.largest = Some((r, d));
                }
                if step.is_some_and(|s| d > s) {
                    e.jumps.push(r);
                }
            }
            previous = Some(x);
        }
        e
    }
}
