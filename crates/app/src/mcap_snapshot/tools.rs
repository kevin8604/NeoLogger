use super::*;
use neolog_core::session::ScanControl;
use std::io::{self, Write};

#[derive(Clone, Default, PartialEq)]
pub(super) struct SnapshotKey {
    pub fast: bool,
    pub folded: bool,
    pub node: String,
    pub row: u32,
    pub mode: Align,
    pub baseline: Option<u32>,
    pub revision: u64,
}

/// Ties on the recording clock are common. Keep the exact physical ID as well.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Anchor {
    line: u32,
    time: i64,
}
impl Anchor {
    pub fn new(ix: &Index, b: &McapBag, row: u32) -> Self {
        Self {
            line: ix.all[row as usize],
            time: b.clock(ix.all[row as usize] as usize),
        }
    }
    pub fn row(self, ix: &Index, b: &McapBag) -> Option<u32> {
        ix.row(b, self.line as usize)
            .filter(|_| b.clock(self.line as usize) == self.time)
    }
}
impl Panel {
    pub(super) fn pair(&self, ix: &Index, b: &McapBag) -> Option<(u32, u32)> {
        Some((self.anchors[0]?.row(ix, b)?, self.anchors[1]?.row(ix, b)?))
    }
    pub(super) fn set_limit(&mut self, field: &Field, bounds: Bounds) {
        if self.limits.get(field).copied().unwrap_or_default() == bounds {
            return;
        }
        if bounds == Bounds::default() {
            self.limits.remove(field);
        } else {
            self.limits.insert(field.clone(), bounds);
        }
        self.revision += 1;
    }
    pub(super) fn show_curves(&mut self) {
        self.mini = false;
        self.list = false;
        self.history_stats = false;
    }
    pub(super) fn toggle_curve(&mut self, field: &Field) {
        if self.fields.contains(field) {
            self.fields.retain(|k| k != field);
        } else {
            self.fields.push(field.clone());
            self.show_curves();
        }
        if self.fields.is_empty() {
            self.max = false;
            if self.mode == Mode::Changes {
                self.mode = Mode::All
            }
        }
    }
}
/// One pass per affected stream even with multiple rules. No payload reads
/// are needed for the gap and severity checks.
pub(super) fn alarms(
    ix: &Index,
    b: &McapBag,
    gap: u64,
    limits: &Limits,
    ctl: &ScanControl,
) -> Vec<u32> {
    let mut rows = ix.warnings.clone();
    if gap != 0 {
        for i in 1..ix.all.len() {
            if i % 4096 == 0 && ctl.cancelled() {
                return Vec::new();
            }
            if ix.gap(b, i as u32, gap) {
                rows.push(i as u32)
            }
        }
    }
    let mut grouped = HashMap::new();
    for (k, limit) in limits {
        if let Some(id) = ix.stream(k) {
            grouped
                .entry(id)
                .or_insert_with(Vec::new)
                .push((&k.name, limit))
        }
    }
    let total = grouped.keys().map(|&id| ix.streams[id].rows.len()).sum();
    let mut done = 0;
    for (id, rules) in grouped {
        let names = rules.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>();
        for &r in &ix.streams[id].rows {
            if ctl.cancelled() {
                return Vec::new();
            }
            if done % 128 == 0 {
                ctl.report(done, total);
            }
            done += 1;
            if let Ok(attrs) = b.selected_attributes(ix.all[r as usize] as usize, &names) {
                if rules.iter().any(|(name, lim)| {
                    attrs
                        .get(*name)
                        .and_then(Value::as_f64)
                        .is_some_and(|x| lim.alarm(x))
                }) {
                    rows.push(r)
                }
            }
        }
    }
    rows.sort_unstable();
    rows.dedup();
    rows
}
pub(super) struct Ticks {
    pub width: usize,
    pub alarms: Arc<Vec<u32>>,
    pub marks: Arc<Vec<u32>>,
    pub positions: Vec<(usize, bool)>,
}
impl Index {
    pub(super) fn nearest(&self, b: &McapBag, t: i64) -> u32 {
        let j = self
            .all
            .partition_point(|&l| self.line_time(b, l as usize) < t);
        if j > 0
            && (j == self.all.len()
                || self.time(b, j as u32 - 1).abs_diff(t) <= self.time(b, j as u32).abs_diff(t))
        {
            j as u32 - 1
        } else {
            j as u32
        }
    }
}
pub(super) struct Reading {
    pub row: u32,
    pub value: Option<Value>,
    pub error: Option<String>,
}
impl Reading {
    fn read(ix: &Index, b: &McapBag, row: u32, name: &str) -> Self {
        let (value, error) = match b.selected_attributes(ix.all[row as usize] as usize, &[name]) {
            Ok(mut values) => (values.remove(name), None),
            Err(e) => (None, Some(e)),
        };
        Self { row, value, error }
    }
    pub fn page(
        ix: &Index,
        b: &McapBag,
        field: &Field,
        start: usize,
        ctl: &ScanControl,
    ) -> Vec<Self> {
        let rows = &ix.streams[ix.stream(field).unwrap()].rows;
        rows.iter()
            .skip(start)
            .take(PAGE * 2)
            .take_while(|_| !ctl.cancelled())
            .map(|&r| Self::read(ix, b, r, &field.name))
            .collect()
    }
}
pub(super) const PAGE: usize = 128;
pub(crate) struct HistoryExport {
    ix: Arc<Index>,
    field: Field,
}
impl HistoryExport {
    pub(super) fn new(ix: Arc<Index>, field: Field) -> Self {
        Self { ix, field }
    }
    pub(crate) fn prepare(
        self,
        s: &Session,
        id: DocId,
        path: std::path::PathBuf,
        ctl: &ScanControl,
    ) -> io::Result<crate::export::Staged> {
        let b = s
            .doc(id)
            .and_then(|doc| doc.bag())
            .ok_or_else(|| io::Error::other("录包已关闭"))?;
        let stream = self
            .ix
            .stream(&self.field)
            .ok_or_else(|| io::Error::other("找不到属性"))?;
        let rows = &self.ix.streams[stream].rows;
        crate::export::Staged::write(s, path, rows.len(), |w| self.write(b, rows, w, ctl))
    }
    fn write(
        &self,
        b: &McapBag,
        rows: &[u32],
        w: &mut impl Write,
        ctl: &ScanControl,
    ) -> io::Result<()> {
        let f = &self.field;
        let clock = match self.ix.clock {
            McapClock::HeaderStamp => "header_stamp",
            McapClock::PublishTime => "publish_time",
            McapClock::LogTime => "log_time",
        };
        write!(
            w,
            "\u{feff}{clock}_ns,line,node,topic,attribute,value_json,status\r\n"
        )?;
        for (i, &r) in rows.iter().enumerate() {
            if i % 128 == 0 {
                ctl.report(i, rows.len());
                if ctl.cancelled() {
                    return Err(io::Error::other("已取消导出"));
                }
            }
            let reading = Reading::read(&self.ix, b, r, &f.name);
            let json = reading
                .value
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default();
            let status = reading
                .error
                .as_deref()
                .unwrap_or(if reading.value.is_some() {
                    "ok"
                } else {
                    "missing"
                });
            write!(
                w,
                "{},{}",
                self.ix.time(b, r),
                u64::from(self.ix.all[r as usize]) + 1
            )?;
            for v in [&f.node[..], &f.topic, &f.name, &json, status] {
                w.write_all(b",")?;
                crate::export::write_csv_cell(w, v)?;
            }
            w.write_all(b"\r\n")?;
        }
        Ok(())
    }
}
