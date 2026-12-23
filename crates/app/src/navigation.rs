//! Per-view reading positions and bounded navigation, independent of tab MRU.
use crate::mcap_analysis::Bookmark;
use neolog_core::{persist::ViewPosition, DocId, LineRef, Session, ViewId};
use std::collections::HashMap;

pub const LIMIT: usize = 128;
pub struct Location {
    pub pos: ViewPosition,
    pub chart: Option<Bookmark>,
}

#[derive(Default)]
pub struct History {
    positions: HashMap<ViewId, ViewPosition>,
    back: Vec<Location>,
    forward: Vec<Location>,
}

pub fn capture(
    session: &Session,
    view: ViewId,
    offset: f32,
    row: usize,
    selected: Option<LineRef>,
) -> ViewPosition {
    ViewPosition {
        view,
        offset,
        top: session
            .line_ref(view, row)
            .and_then(|lr| session.line_time(lr))
            .map(|time| (row, time)),
        selected: selected.and_then(|lr| {
            let doc = session.doc(lr.doc)?;
            Some((doc.path.clone(), lr.line, session.line_time(lr)))
        }),
    }
}

pub fn selection(session: &Session, pos: &ViewPosition) -> Option<LineRef> {
    let (path, line, time) = pos.selected.as_ref()?;
    session.view_docs(pos.view).into_iter().find_map(|id| {
        let doc = session.doc(id)?;
        if doc.path != *path || *line as usize >= doc.len() {
            return None;
        }
        let lr = LineRef {
            doc: id,
            line: *line,
        };
        (session.line_time(lr) == *time).then_some(lr)
    })
}

impl History {
    pub fn save(&self, session: &Session, current: Option<ViewPosition>) -> Vec<ViewPosition> {
        let mut out: Vec<_> = self
            .positions
            .values()
            .filter(|pos| {
                session.view(pos.view).is_some()
                    && current
                        .as_ref()
                        .is_none_or(|active| active.view != pos.view)
            })
            .cloned()
            .collect();
        out.extend(current);
        out.sort_by_key(|p| p.view);
        out
    }

    pub fn load(&mut self, positions: Vec<ViewPosition>) {
        self.positions = positions
            .into_iter()
            .filter(|p| p.offset.is_finite() && p.offset >= 0.0)
            .map(|p| (p.view, p))
            .collect();
    }

    pub fn position(&self, view: ViewId) -> Option<ViewPosition> {
        self.positions.get(&view).cloned()
    }

    pub fn remember(&mut self, pos: ViewPosition) {
        self.positions.insert(pos.view, pos);
    }

    pub fn record(&mut self, origin: Location) {
        self.remember(origin.pos.clone());
        if self.back.len() >= LIMIT {
            self.back.remove(0);
        }
        self.back.push(origin);
        self.forward.clear();
    }

    pub fn can(&self, forward: bool) -> bool {
        !(if forward { &self.forward } else { &self.back }).is_empty()
    }

    pub fn travel(&mut self, forward: bool, current: Location) -> Option<Location> {
        let (from, to) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        let target = from.pop()?;
        self.positions.insert(current.pos.view, current.pos.clone());
        to.push(current);
        Some(target)
    }

    pub fn prune(&mut self, session: &Session, rewritten: Option<DocId>) {
        let valid = |id: ViewId| {
            session.view(id).is_some()
                && rewritten.is_none_or(|doc| {
                    let root = session.view_path(id).first().copied().unwrap_or(id);
                    !session.view_docs(root).contains(&doc)
                })
        };
        self.positions.retain(|id, _| valid(*id));
        self.back.retain(|entry| valid(entry.pos.view));
        self.forward.retain(|entry| valid(entry.pos.view));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neolog_core::{PluginRegistry, SessionSnapshot};

    fn fixture() -> (Session, ViewId, ViewId) {
        let mut session = Session::new(PluginRegistry::new(neolog_plugins::builtin_plugins()));
        let doc = session.open_text(
            "nav.log",
            "2025-01-01 00:00:00 INFO a\n2025-01-01 00:00:02 WARN b\n",
        );
        let root = session.create_doc_view(doc).unwrap();
        let child = session.fork_view(root, "WARN").unwrap();
        (session, root, child)
    }

    fn at(session: &Session, view: ViewId, offset: f32) -> Location {
        Location {
            pos: capture(session, view, offset, 0, session.line_ref(view, 0)),
            chart: None,
        }
    }

    #[test]
    fn back_forward_new_branch_and_closed_view() {
        let (mut session, root, child) = fixture();
        let mut history = History::default();
        history.record(at(&session, root, 23.0));
        let back = history.travel(false, at(&session, child, 42.0)).unwrap();
        assert_eq!(back.pos.view, root);
        assert_eq!(back.pos.offset, 23.0);
        assert_eq!(selection(&session, &back.pos), session.line_ref(root, 0));
        let next = history.travel(true, back).unwrap();
        assert_eq!(next.pos.offset, 42.0);
        assert_eq!(selection(&session, &next.pos), session.line_ref(child, 0));
        let back = history.travel(false, next).unwrap();
        history.record(back);
        assert!(!history.can(true));
        history.record(at(&session, child, 0.0));
        session.remove_view(child);
        history.prune(&session, None);
        assert!(history.position(child).is_none());
        history.prune(&session, Some(0));
        assert!(!history.can(false));
    }

    #[test]
    fn view_positions_roundtrip_and_old_sessions_still_open() {
        let (session, root, child) = fixture();
        let mut snapshot = session.snapshot();
        snapshot.positions = vec![at(&session, root, 14.0).pos, at(&session, child, 108.0).pos];
        snapshot.leaves = vec![(root, child)];
        let saved = SessionSnapshot::from_json(&snapshot.to_json().unwrap()).unwrap();
        assert_eq!(saved.leaves, [(root, child)]);
        let mut history = History::default();
        history.load(saved.positions);
        let p = history.position(child).unwrap();
        assert_eq!(p.offset, 108.0);
        assert_eq!(selection(&session, &p), session.line_ref(child, 0));
        let earlier = SessionSnapshot::from_json(r#"{"version":1,"active":[0]}"#).unwrap();
        assert!(earlier.positions.is_empty() && earlier.leaves.is_empty());
    }
}
