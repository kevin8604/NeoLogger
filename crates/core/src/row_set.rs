//! Ordered row positions with rank/select. Tiny or very sparse sets stay flat.
//! Otherwise use Roaring-style high keys and adaptive 12-bit containers.
const WIDTH: usize = 4096;
#[derive(Clone, Debug, Default)]
pub struct RowSet {
    flat: Vec<u32>,
    pages: Vec<Page>,
    len: usize,
}
#[derive(Clone, Debug)]
struct Page {
    key: usize,
    before: usize,
    len: usize,
    data: Data,
}
#[derive(Clone, Debug)]
enum Data {
    Range(u16, u16),
    Array(Vec<u16>),
    Bits(Box<[u64; 64]>),
}
impl Data {
    fn select(&self, mut rank: usize) -> u16 {
        match self {
            Self::Range(a, _) => a + rank as u16,
            Self::Array(v) => v[rank],
            Self::Bits(v) => {
                for (i, &word) in v.iter().enumerate() {
                    let n = word.count_ones() as usize;
                    if rank < n {
                        let mut w = word;
                        for _ in 0..rank {
                            w &= w - 1
                        }
                        return (64 * i + w.trailing_zeros() as usize) as u16;
                    }
                    rank -= n;
                }
                unreachable!()
            }
        }
    }
    fn contains(&self, x: u16) -> bool {
        match self {
            Self::Range(a, b) => *a <= x && x <= *b,
            Self::Array(v) => v.binary_search(&x).is_ok(),
            Self::Bits(v) => v[x as usize / 64] & (1 << (x % 64)) != 0,
        }
    }
    fn insert(&mut self, x: u16) -> bool {
        match self {
            Self::Range(a, b) => {
                if x == *b + 1 {
                    *b = x;
                    return true;
                }
                if x + 1 == *a {
                    *a = x;
                    return true;
                }
                if x >= *a && x <= *b {
                    return false;
                }
                *self = Self::Array((*a..=*b).collect());
                self.insert(x)
            }
            Self::Array(v) => {
                let Err(i) = v.binary_search(&x) else {
                    return false;
                };
                v.insert(i, x);
                if v.len() > 256 {
                    let mut words = Box::new([0u64; 64]);
                    for &y in v.iter() {
                        words[y as usize / 64] |= 1 << (y % 64)
                    }
                    *self = Self::Bits(words);
                }
                true
            }
            Self::Bits(v) => {
                let w = &mut v[x as usize / 64];
                let prev = *w;
                *w |= 1 << (x % 64);
                prev != *w
            }
        }
    }
    fn values(&self) -> impl Iterator<Item = u16> + '_ {
        let (range, array, words) = match self {
            Self::Range(a, b) => (*a..*b + 1, &[][..], &[][..]),
            Self::Array(v) => (0..0, v.as_slice(), &[][..]),
            Self::Bits(v) => (0..0, &[][..], &v[..]),
        };
        range
            .chain(array.iter().copied())
            .chain(words.iter().enumerate().flat_map(|(i, &w)| {
                let mut bits = w;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let j = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some((i * 64 + j as usize) as u16)
                })
            }))
    }
}
impl RowSet {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.flat.iter().map(|&i| i as usize).chain(
            self.pages
                .iter()
                .flat_map(|p| p.data.values().map(move |i| p.key * WIDTH + i as usize)),
        )
    }
    pub fn get(&self, i: usize) -> Option<usize> {
        if i >= self.len {
            return None;
        }
        if self.pages.is_empty() {
            return Some(self.flat[i] as usize);
        }
        let p = &self.pages[self.pages.partition_point(|p| p.before <= i) - 1];
        Some(p.key * WIDTH + p.data.select(i - p.before) as usize)
    }
    pub fn binary_search(&self, &x: &usize) -> Result<usize, usize> {
        let (mut a, mut b) = (0, self.len);
        while a < b {
            let mid = a + (b - a) / 2;
            match self.get(mid).unwrap().cmp(&x) {
                std::cmp::Ordering::Equal => return Ok(mid),
                std::cmp::Ordering::Less => a = mid + 1,
                _ => b = mid,
            }
        }
        Err(a)
    }
    pub fn contains(&self, &x: &u32) -> bool {
        if self.pages.is_empty() {
            return self.flat.binary_search(&x).is_ok();
        }
        let x = x as usize;
        self.pages
            .binary_search_by_key(&(x / WIDTH), |p| p.key)
            .is_ok_and(|i| self.pages[i].data.contains((x % WIDTH) as u16))
    }
    pub fn insert(&mut self, x: u32) -> bool {
        if self.pages.is_empty() {
            let Err(i) = self.flat.binary_search(&x) else {
                return false;
            };
            self.flat.insert(i, x);
            self.len += 1;
            if self.len >= 64
                && self.len.is_power_of_two()
                && self.flat.windows(2).filter(|w| w[1] - w[0] < 64).count() >= self.len / 4
            {
                self.len = 0;
                for v in std::mem::take(&mut self.flat) {
                    self.paged(v as usize);
                }
            }
            return true;
        }
        self.paged(x as usize)
    }
    #[inline]
    pub fn push(&mut self, x: usize) {
        if let Some(page) = self.pages.last_mut() {
            if let Data::Range(_, end) = &mut page.data {
                if x / WIDTH == page.key && (x % WIDTH) as u16 == *end + 1 {
                    *end += 1;
                    page.len += 1;
                    self.len += 1;
                    return;
                }
            }
        }

        if x <= u32::MAX as usize {
            self.insert(x as u32);
        } else {
            if !self.flat.is_empty() {
                self.len = 0;
                for v in std::mem::take(&mut self.flat) {
                    self.paged(v as usize);
                }
            }
            self.paged(x);
        }
    }
    fn paged(&mut self, x: usize) -> bool {
        let key = x / WIDTH;
        let lo = (x % WIDTH) as u16;
        let i = if self.pages.last().is_some_and(|p| p.key == key) {
            self.pages.len() - 1
        } else {
            self.pages.partition_point(|p| p.key < key)
        };
        if self.pages.get(i).is_some_and(|p| p.key == key) {
            let p = &mut self.pages[i];
            if !p.data.insert(lo) {
                return false;
            }
            p.len += 1;
            if p.len == WIDTH {
                p.data = Data::Range(0, WIDTH as u16 - 1)
            }
        } else {
            let before = self.pages.get(i).map_or(self.len, |p| p.before);
            self.pages.insert(
                i,
                Page {
                    key,
                    before,
                    len: 1,
                    data: Data::Range(lo, lo),
                },
            );
        }
        for p in &mut self.pages[i + 1..] {
            p.before += 1
        }
        self.len += 1;
        true
    }
    pub fn remove(&mut self, &x: &u32) {
        if self.pages.is_empty() {
            if let Ok(i) = self.flat.binary_search(&x) {
                self.flat.remove(i);
                self.len -= 1;
            }
            return;
        }
        let x = x as usize;
        let Ok(i) = self.pages.binary_search_by_key(&(x / WIDTH), |p| p.key) else {
            return;
        };
        let p = &mut self.pages[i];
        let lo = (x % WIDTH) as u16;
        if !p.data.contains(lo) {
            return;
        }
        let mut values = p.data.values().filter(|&y| y != lo);
        let next = values.next().map(|a| {
            let mut data = Data::Range(a, a);
            for v in values {
                data.insert(v);
            }
            data
        });
        for p in &mut self.pages[i + 1..] {
            p.before -= 1
        }
        if let Some(data) = next {
            self.pages[i].data = data;
            self.pages[i].len -= 1
        } else {
            self.pages.remove(i);
        }
        self.len -= 1;
    }
    pub(crate) fn truncate_rows(&mut self, limit: usize) {
        if self.len > 0 && self.get(self.len - 1).unwrap() >= limit {
            *self = self.iter().take_while(|&x| x < limit).collect()
        }
    }
}
impl FromIterator<usize> for RowSet {
    fn from_iter<I: IntoIterator<Item = usize>>(it: I) -> Self {
        let mut out = Self::default();
        for x in it {
            out.push(x)
        }
        out
    }
}
// Keep session.json compatible and stream both ways, without a temporary array.
impl serde::Serialize for RowSet {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.iter())
    }
}
impl<'de> serde::Deserialize<'de> for RowSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Positions;
        impl<'de> serde::de::Visitor<'de> for Positions {
            type Value = RowSet;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an array of row numbers")
            }
            fn visit_seq<S: serde::de::SeqAccess<'de>>(
                self,
                mut seq: S,
            ) -> Result<RowSet, S::Error> {
                let mut out = RowSet::default();
                while let Some(i) = seq.next_element::<u32>()? {
                    out.insert(i);
                }
                Ok(out)
            }
        }
        d.deserialize_seq(Positions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rank_select_mixed_containers() {
        let mut s = RowSet::default();
        let mut expected = std::collections::BTreeSet::new();
        for x in (0..9000)
            .chain((10000..25000).rev().step_by(3))
            .chain([0, u32::MAX, 5])
        {
            assert_eq!(s.insert(x), expected.insert(x));
        }
        for x in [5000, 0, 4095, u32::MAX, 4096, 9999, 24999] {
            s.remove(&x);
            expected.remove(&x);
        }
        assert!(s.iter().eq(expected.iter().map(|&x| x as usize)));
        for (i, &x) in expected.iter().enumerate() {
            assert_eq!(s.get(i), Some(x as usize));
            assert!(s.contains(&x));
            assert_eq!(s.binary_search(&(x as usize)), Ok(i));
        }
    }
}
