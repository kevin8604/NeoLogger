//! Save only inspection settings, never decoded values, row lists or plot caches.
use super::*;
use std::{collections::BTreeMap, path::PathBuf};
pub(super) mod rules {
    use super::*;
    pub fn serialize<S: serde::Serializer>(map: &Limits, s: S) -> Result<S::Ok, S::Error> {
        let mut list: Vec<_> = map.iter().collect();
        list.sort_by_key(|(k, _)| *k);
        list.serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Limits, D::Error> {
        Ok(Vec::<(Field, Bounds)>::deserialize(d)?
            .into_iter()
            .collect())
    }
}
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved {
    panel: Option<Value>,
    view: Option<(i64, i64)>,
    messages: bool,
}
impl Workspace {
    pub fn save(&self, s: &Session) -> BTreeMap<PathBuf, Value> {
        let mut result = BTreeMap::new();
        for &root in s.roots() {
            let Some(neolog_core::Base::Doc(id)) = s.view(root).map(|v| &v.base) else {
                continue;
            };
            let Some(doc) = s.doc(*id) else { continue };
            if let Some(value) = self.restored.get(&doc.path) {
                result.insert(doc.path.clone(), value.clone());
                continue;
            }
            let panel = self.panels.get(id);
            if panel.is_none() && !self.messages.contains(id) {
                continue;
            }
            let state = Saved {
                messages: self.messages.contains(id),
                view: panel.and_then(|p| p.data.chart.view.or(p.zoom)),
                panel: panel.and_then(|p| serde_json::to_value(p).ok()),
            };
            if let Ok(value) = serde_json::to_value(state) {
                result.insert(doc.path.clone(), value);
            }
        }
        result
    }
    pub fn restore_open(&mut self, s: &Session) {
        if self.restored.is_empty() {
            return;
        }
        for &root in s.roots() {
            let Some(neolog_core::Base::Doc(id)) = s.view(root).map(|v| &v.base) else {
                continue;
            };
            let Some(doc) = s.doc(*id).filter(|d| d.bag().is_some()) else {
                continue;
            };
            let Some(value) = self.restored.remove(&doc.path) else {
                continue;
            };
            let Ok(state) = serde_json::from_value::<Saved>(value) else {
                continue;
            };
            self.enable(*id, !state.messages);
            if let Some(mut p) = state
                .panel
                .and_then(|v| serde_json::from_value::<Panel>(v).ok())
            {
                p.migrate_watches();
                p.zoom = state.view.filter(|(a, b)| a < b);
                p.reveal = true;
                p.stale_ms = p.stale_ms.min(86_400_000);
                p.gap_ms = p.gap_ms.min(86_400_000);
                self.panels.insert(*id, p);
            }
        }
    }
}
