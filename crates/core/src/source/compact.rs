//! Fixed-size pages keep row lookup O(1) and appends local to the final page.
use crate::Severity;
use std::collections::HashMap;

const LINES: usize = 1024;
#[derive(Clone, Default)]
pub(super) struct Offsets {
    pages: Vec<Page>,
    len: usize,
}
#[derive(Clone)]
enum Page {
    Small(usize, Vec<u32>),
    Wide(Vec<usize>),
}
impl Offsets {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn get(&self, i: usize) -> Option<usize> {
        let j = i % LINES;
        match self.pages.get(i / LINES)? {
            Page::Small(b, x) => Some(*b + *x.get(j)? as usize),
            Page::Wide(x) => x.get(j).copied(),
        }
    }
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.pages.iter().flat_map(|page| {
            let (base, small, wide) = match page {
                Page::Small(b, items) => (*b, items.as_slice(), &[][..]),
                Page::Wide(items) => (0, &[][..], items.as_slice()),
            };
            small
                .iter()
                .map(move |&x| base + x as usize)
                .chain(wide.iter().copied())
        })
    }
    pub fn push(&mut self, pos: usize) {
        if self.len.is_multiple_of(LINES) {
            self.pages.push(Page::Small(pos, Vec::new()));
        }
        let p = self.pages.last_mut().unwrap();
        match p {
            Page::Small(base, x) => {
                if let Ok(d) = u32::try_from(pos - *base) {
                    x.push(d)
                } else {
                    let mut v: Vec<_> = x.iter().map(|i| *base + *i as usize).collect();
                    v.push(pos);
                    *p = Page::Wide(v);
                }
            }
            Page::Wide(x) => x.push(pos),
        }
        self.len += 1;
    }
    pub fn pop(&mut self) {
        if self.len == 0 {
            return;
        }
        match self.pages.last_mut().unwrap() {
            Page::Small(_, x) => {
                x.pop();
            }
            Page::Wide(x) => {
                x.pop();
            }
        }
        self.len -= 1;
        if self.len.is_multiple_of(LINES) {
            self.pages.pop();
        }
    }
}

const N: usize = 256;
#[derive(Clone, Default)]
pub(super) struct Times {
    pages: Vec<Ticks>,
    tail: Vec<i64>,
}
#[derive(Clone)]
enum Ticks {
    Linear(i64, i64),
    Runs(Box<[(u8, i64)]>),
    Short(i64, i64, Box<[u16]>),
    Long(i64, i64, Box<[u32]>),
    Exact(Box<[i64]>),
}
impl Ticks {
    fn pack(v: &[i64]) -> Self {
        let mut min = v[0];
        let mut max = min;
        let mut changes = 0;
        let mut prev = min;
        for &t in v {
            min = min.min(t);
            max = max.max(t);
            changes += usize::from(t != prev);
            prev = t;
        }
        if let Some(step) = v[1].checked_sub(v[0]) {
            if step
                .checked_mul(N as i64 - 1)
                .and_then(|span| v[0].checked_add(span))
                == Some(v[N - 1])
                && v.iter()
                    .enumerate()
                    .all(|(i, &t)| t == v[0] + step * i as i64)
            {
                return Self::Linear(v[0], step);
            }
        }
        if changes < 24 {
            return Self::Runs(
                v.iter()
                    .enumerate()
                    .filter(|&(i, t)| i == 0 || v[i - 1] != *t)
                    .map(|(i, &t)| (i as u8, t))
                    .collect(),
            );
        }
        if let Some(span) = max.checked_sub(min) {
            // Prefer the smallest representation that preserves every nanosecond.
            for unit in [1_000_000_000, 1_000_000, 1_000, 1] {
                if span / unit > u32::MAX as i64 {
                    break;
                }
                if unit != 1 && (span % unit != 0 || v.iter().any(|t| (t - min) % unit != 0)) {
                    continue;
                }
                if span / unit <= u16::MAX as i64 {
                    return Self::Short(
                        min,
                        unit,
                        v.iter().map(|t| ((t - min) / unit) as u16).collect(),
                    );
                }
                return Self::Long(
                    min,
                    unit,
                    v.iter().map(|t| ((t - min) / unit) as u32).collect(),
                );
            }
        }
        Self::Exact(v.into())
    }
    fn at(&self, i: usize) -> i64 {
        match self {
            Self::Linear(t, d) => t + d * i as i64,
            Self::Runs(r) => r[r.partition_point(|x| x.0 as usize <= i) - 1].1,
            Self::Short(b, u, x) => b + u * x[i] as i64,
            Self::Long(b, u, x) => b + u * x[i] as i64,
            Self::Exact(v) => v[i],
        }
    }
}
impl Times {
    pub fn get(&self, i: usize) -> Option<i64> {
        if i / N == self.pages.len() {
            self.tail.get(i % N).copied()
        } else {
            Some(self.pages.get(i / N)?.at(i % N))
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        (0..self.pages.len() * N + self.tail.len()).map(|i| self.get(i).unwrap())
    }
    pub fn push(&mut self, t: i64) {
        self.tail.push(t);
        if self.tail.len() == N {
            self.pages.push(Ticks::pack(&self.tail));
            self.tail.clear();
        }
    }
    pub fn truncate(&mut self, n: usize) {
        if n / N < self.pages.len() {
            self.tail.clear();
            self.tail
                .extend((0..n % N).map(|i| self.pages[n / N].at(i)));
            self.pages.truncate(n / N);
        } else if n / N == self.pages.len() {
            self.tail.truncate(n % N)
        }
    }
}

// Low 3 bits encode severity. Reserve the final module ID for a slow-path
// lookup: an adversarial JSON log can have a different long module per row.
const MISS: u16 = 8191;
#[derive(Clone, Default)]
pub(super) struct Fields {
    low: Vec<u8>,
    high: Vec<u8>,
    pub modules: Vec<String>,
    ids: HashMap<String, u16>,
    recent: u16,
}
impl Fields {
    pub fn len(&self) -> usize {
        self.low.len()
    }
    pub fn with_modules(modules: Vec<String>) -> Self {
        let ids = modules
            .iter()
            .enumerate()
            .map(|(i, m)| (m.clone(), i as u16 + 1))
            .collect();
        Self {
            modules,
            ids,
            ..Self::default()
        }
    }
    pub fn reserve(&mut self, extra: usize) {
        self.low.reserve_exact(extra)
    }
    pub fn truncate(&mut self, n: usize) {
        self.low.truncate(n);
        self.high.truncate(n);
    }
    // Allocate the high byte only when the module dictionary outgrows five bits.
    pub fn code(&self, i: usize) -> Option<u16> {
        Some(u16::from_le_bytes([
            *self.low.get(i)?,
            self.high.get(i).copied().unwrap_or_default(),
        ]))
    }
    pub fn push_code(&mut self, bits: u16) {
        let [lo, hi] = bits.to_le_bytes();
        if hi != 0 && self.high.is_empty() {
            self.high.reserve_exact(self.low.capacity());
            self.high.resize(self.low.len(), 0);
        }
        if hi != 0 || !self.high.is_empty() {
            self.high.push(hi)
        }
        self.low.push(lo);
    }
    pub fn push(&mut self, level: Option<Severity>, module: Option<&str>) {
        let id = match module {
            None => 0,
            Some(m) if self.recent != 0 && self.modules[self.recent as usize - 1] == m => {
                self.recent
            }
            Some(m) if m.len() > 256 => MISS,
            Some(m) => {
                if let Some(&id) = self.ids.get(m) {
                    self.recent = id;
                    id
                } else if self.modules.len() >= MISS as usize - 1 {
                    MISS
                } else {
                    self.modules.push(m.into());
                    self.recent = self.modules.len() as u16;
                    self.ids.insert(m.into(), self.recent);
                    self.recent
                }
            }
        };
        self.push_code(id << 3 | level.map_or(0, |s| s as u16 + 1));
    }
    pub fn get(&self, i: usize) -> Option<(Option<Severity>, Option<&str>)> {
        use Severity::*;
        let bits = self.code(i)?;
        let level = match bits & 7 {
            0 => None,
            1 => Some(Trace),
            2 => Some(Debug),
            3 => Some(Info),
            4 => Some(Warn),
            5 => Some(Error),
            6 => Some(Fatal),
            _ => return None,
        };
        let module = match bits >> 3 {
            0 => None,
            MISS => return None,
            n => Some(self.modules.get(n as usize - 1)?.as_str()),
        };
        Some((level, module))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_across_page_boundaries() {
        let mut t = Times::default();
        let mut v = vec![7; N * 2];
        for unit in [1, 999, 1_000_000, 1_000_000_000, 123_456_789] {
            v.extend((0..N as i64).rev().map(|i| i * unit - 33));
        }
        v.extend([i64::MAX, i64::MIN].repeat(N));
        for &x in &v {
            t.push(x)
        }
        assert!(t.iter().eq(v.iter().copied()));
        for i in [v.len() - 1, N * 2, N + 1, N, 0] {
            t.truncate(i);
            t.push(-1);
            assert!(t.iter().eq(v[..i].iter().copied().chain([-1])));
        }
    }
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn wide_raw_offsets() {
        let mut a = Offsets::default();
        for i in 0..=LINES {
            a.push(i << 33)
        }
        a.pop();
        assert_eq!(a.get(LINES - 1), Some((LINES - 1) << 33));
        assert_eq!(a.get(LINES), None);
    }

    #[test]
    fn dictionary_expands_and_falls_back_for_unbounded_strings() {
        let mut f = Fields::default();
        for i in 0..99 {
            f.push(Some(Severity::Warn), Some(&format!("service{i}")))
        }
        for i in 0..99 {
            let name = format!("service{i}");
            assert_eq!(f.get(i), Some((Some(Severity::Warn), Some(name.as_str()))));
        }
        f.truncate(1);
        f.push(None, Some(&"x".repeat(257)));
        assert_eq!(f.get(1), None);
        f.push(None, None);
        assert_eq!(f.get(2), Some((None, None)));
    }
}
