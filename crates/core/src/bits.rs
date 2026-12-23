/// Root positions. Dense masks use 64-bit words and a 32-bit rank per word.
/// Sparse masks store only the sorted matching positions.
#[derive(Clone, Debug, Default)]
pub struct Bitmap {
    sparse: Option<Vec<u32>>,
    words: Vec<u64>,
    ranks: Vec<u32>,
    len: usize,
    ones: usize,
}

impl Bitmap {
    pub fn new(len: usize) -> Self {
        Self {
            sparse: None,
            words: vec![0; len.div_ceil(64)],
            ranks: Vec::new(),
            len,
            ones: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn count_ones(&self) -> usize {
        self.ones
    }

    pub fn set(&mut self, idx: usize) {
        if idx >= self.len {
            return;
        }
        if let Some(entries) = &mut self.sparse {
            if let Err(i) = entries.binary_search(&(idx as u32)) {
                entries.insert(i, idx as u32);
            }
            if entries.len() > self.len / 32 {
                self.densify();
            }
            return;
        }
        self.words[idx / 64] |= 1 << (idx % 64);
    }

    pub fn get(&self, idx: usize) -> bool {
        if let Some(v) = &self.sparse {
            return idx < self.len && v.binary_search(&(idx as u32)).is_ok();
        }
        idx < self.len && self.words[idx / 64] & (1 << (idx % 64)) != 0
    }

    /// Keep [0, from), preparing to replace the remaining bits.
    pub fn reset_tail(&mut self, from: usize, len: usize) {
        if let Some(entries) = &mut self.sparse {
            entries.truncate(entries.partition_point(|&i| (i as usize) < from.min(len)));
            self.len = len;
            if len > u32::MAX as usize {
                self.densify();
            }
            return;
        }
        let word = from / 64;
        self.words.resize(len.div_ceil(64), 0);
        if word < self.words.len() {
            self.words[word] &= (1u64 << (from % 64)) - 1;
            self.words[word + 1..].fill(0);
        }
        self.len = len;
    }

    /// Ascending set positions without a rank-table search for every row.
    pub fn positions(&self, start: usize) -> impl Iterator<Item = usize> + '_ {
        let first = start / 64;
        let sparse = self.sparse.as_deref().unwrap_or_default();
        sparse[sparse.partition_point(|&i| (i as usize) < start)..]
            .iter()
            .map(|&i| i as usize)
            .chain(
                self.words
                    .iter()
                    .enumerate()
                    .skip(first)
                    .flat_map(move |(i, &word)| {
                        let mut w = if i == first {
                            word & (!0u64 << (start % 64))
                        } else {
                            word
                        };
                        std::iter::from_fn(move || {
                            if w == 0 {
                                return None;
                            }
                            let pos = w.trailing_zeros() as usize;
                            w &= w - 1;
                            Some(i * 64 + pos)
                        })
                    }),
            )
    }
    fn densify(&mut self) {
        let Some(entries) = self.sparse.take() else {
            return;
        };
        self.words = vec![0; self.len.div_ceil(64)];
        for i in entries {
            self.set(i as usize);
        }
    }

    /// Builds the rank table. Must be called once after all `set` calls.
    pub fn finish(&mut self) {
        self.finish_from(0);
    }

    pub fn finish_from(&mut self, start: usize) {
        if let Some(v) = &self.sparse {
            self.ones = v.len();
            return;
        }
        let first = (start / 64)
            .min(self.words.len())
            .min(self.ranks.len().saturating_sub(1));
        self.ranks.truncate(first + 1);
        if self.ranks.is_empty() {
            self.ranks.push(0);
        }
        let mut total = self.ranks[first];
        self.ranks.reserve(self.words.len() - first);
        for word in &self.words[first..] {
            total += word.count_ones();
            self.ranks.push(total);
        }
        self.ones = total as usize;
        if self.len >= 1024 && self.len <= u32::MAX as usize && self.ones < self.len / 64 {
            let entries = self.positions(0).map(|i| i as u32).collect();
            self.sparse = Some(entries);
            self.words = Vec::new();
            self.ranks = Vec::new();
        }
    }

    fn rank_before_word(&self, word: usize) -> u32 {
        self.ranks.get(word).copied().unwrap_or(self.ones as u32)
    }

    /// Index of the `k`-th set bit (0-based).
    pub fn select(&self, k: usize) -> Option<usize> {
        if k >= self.ones {
            return None;
        }
        if let Some(v) = &self.sparse {
            return Some(v[k] as usize);
        }
        if self.ones == self.len {
            return Some(k);
        }
        let k = k as u32;
        let word = self.ranks.partition_point(|&r| r <= k).saturating_sub(1);
        let mut remaining = k - self.rank_before_word(word);
        let mut bits = *self.words.get(word)?;
        while remaining > 0 {
            bits &= bits - 1;
            remaining -= 1;
        }
        Some(word * 64 + bits.trailing_zeros() as usize)
    }

    /// Number of set bits before `idx`.
    pub fn count_before(&self, idx: usize) -> usize {
        if let Some(v) = &self.sparse {
            return v.partition_point(|&i| (i as usize) < idx);
        }
        let idx = idx.min(self.len);
        let word = idx / 64;
        let mut count = self.rank_before_word(word) as usize;
        if word < self.words.len() {
            let mask = if idx % 64 == 0 {
                0
            } else {
                (1u64 << (idx % 64)) - 1
            };
            count += (self.words[word] & mask).count_ones() as usize;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_and_rank() {
        let mut bits = Bitmap::new(300);
        for idx in [0, 1, 63, 64, 65, 129, 299] {
            bits.set(idx);
        }
        bits.finish();
        assert_eq!(bits.count_ones(), 7);
        let selected: Vec<usize> = (0..bits.count_ones())
            .filter_map(|k| bits.select(k))
            .collect();
        assert_eq!(selected, vec![0, 1, 63, 64, 65, 129, 299]);
        assert_eq!(bits.count_before(64), 3);
        assert_eq!(bits.count_before(65), 4);
        assert_eq!(bits.count_before(300), 7);
        assert_eq!(bits.select(7), None);
    }

    #[test]
    fn empty_bitmap() {
        let mut bits = Bitmap::new(0);
        bits.finish();
        assert_eq!(bits.count_ones(), 0);
        assert_eq!(bits.select(0), None);
    }
}
