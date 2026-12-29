//! Per-open-recording byte-bounded caches, independent of the compressed chunk cache.
use super::*;
use std::{collections::BTreeMap, hash::Hash, sync::Mutex};

pub(super) type Pages = BTreeMap<String, usize>;
type Values = BTreeMap<String, Value>;
#[derive(Clone, Hash, Eq, PartialEq)]
pub(super) struct ShotKey(
    pub u64,
    pub String,
    pub u32,
    pub Align,
    pub Option<u32>,
    pub Pages,
    pub bool,
);

pub(super) struct Lru<K, V, const LIMIT: usize> {
    entries: HashMap<K, (u64, usize, Arc<V>)>,
    used: usize,
    clock: u64,
}
impl<K, V, const LIMIT: usize> Default for Lru<K, V, LIMIT> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            used: 0,
            clock: 0,
        }
    }
}
impl<K: Hash + Eq + Clone, V, const LIMIT: usize> Lru<K, V, LIMIT> {
    pub fn get(&mut self, k: &K) -> Option<Arc<V>> {
        self.clock += 1;
        let e = self.entries.get_mut(k)?;
        e.0 = self.clock;
        Some(e.2.clone())
    }
    pub fn put(&mut self, k: K, v: Arc<V>, bytes: usize) {
        if bytes > LIMIT || self.entries.contains_key(&k) {
            return;
        }
        while self.used + bytes > LIMIT || self.entries.len() >= 2048 {
            let key = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.0)
                .unwrap()
                .0
                .clone();
            self.used -= self.entries.remove(&key).unwrap().1;
        }
        self.used += bytes;
        self.clock += 1;
        self.entries.insert(k, (self.clock, bytes, v));
    }
}
#[derive(Default)]
pub(super) struct Memo {
    pub shots: Mutex<Lru<ShotKey, Snapshot, { 32 << 20 }>>,
    messages: Mutex<Lru<(u64, usize, Pages), Values, { 96 << 20 }>>,
    pub history: Mutex<Lru<(u64, Vec<Field>), History, { 256 << 20 }>>,
}
fn string(v: &Value) -> usize {
    v.as_str().map_or(0, str::len)
}
impl Memo {
    pub fn read(&self, b: &McapBag, line: usize, pages: &Pages) -> Result<Arc<Values>, String> {
        let k = (b.definition_revision(), line, pages.clone());
        if let Some(hit) = self.messages.lock().unwrap().get(&k) {
            return Ok(hit);
        }
        let map = Arc::new(b.paged_attributes(line, pages)?);
        let cost = 256
            + map
                .iter()
                .map(|(k, v)| 128 + k.capacity() + string(v))
                .sum::<usize>()
            + page_bytes(pages);
        self.messages.lock().unwrap().put(k, map.clone(), cost);
        Ok(map)
    }
}
pub fn page_bytes(p: &Pages) -> usize {
    p.keys().map(|s| s.len() + 80).sum()
}
impl Snapshot {
    pub(super) fn bytes(&self) -> usize {
        512 + self
            .cells
            .iter()
            .map(|c| {
                std::mem::size_of::<Cell>()
                    + c.field.node.capacity()
                    + c.field.topic.capacity()
                    + c.field.name.capacity()
                    + c.spark.capacity() * 8
                    + c.value.as_ref().map_or(0, string)
                    + c.prev.as_ref().map_or(0, string)
            })
            .sum::<usize>()
            + self
                .changed
                .iter()
                .chain(&self.alarms)
                .chain(&self.errors)
                .map(|s| s.len() + 64)
                .sum::<usize>()
    }
}
