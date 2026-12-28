//! Tab order is presentation state. Changing it never rebuilds a filter.
use super::*;

impl Session {
    pub fn siblings(&self, id: ViewId) -> &[ViewId] {
        let Some(node) = self.view(id) else {
            return &[];
        };
        match node.parent {
            Some(parent) => self.view(parent).map_or(&[], |p| &p.children),
            None => &self.roots,
        }
    }

    fn sibling_list(&mut self, parent: Option<ViewId>) -> &mut Vec<ViewId> {
        match parent {
            Some(p) => &mut self.views[p as usize].as_mut().unwrap().children,
            None => &mut self.roots,
        }
    }

    /// Pinned tabs form the leading group of each row, including the file row.
    pub fn pin_view(&mut self, id: ViewId, pinned: bool) -> bool {
        let Some(node) = self.view(id) else {
            return false;
        };
        if node.pinned == pinned {
            return false;
        }
        let parent = node.parent;
        let siblings = self.siblings(id);
        let Some(from) = siblings.iter().position(|&v| v == id) else {
            return false;
        };
        let boundary = siblings.partition_point(|&v| self.view(v).is_some_and(|n| n.pinned));
        let list = self.sibling_list(parent);
        list.remove(from);
        list.insert(
            if pinned {
                boundary
            } else {
                boundary.saturating_sub(1)
            },
            id,
        );
        self.views[id as usize].as_mut().unwrap().pinned = pinned;
        self.touch();
        true
    }

    /// Move to the target's old slot. Never reparent a filter during drag/drop.
    pub fn move_tab(&mut self, id: ViewId, target: ViewId) -> bool {
        let (Some(a), Some(b)) = (self.view(id), self.view(target)) else {
            return false;
        };
        if id == target || a.parent != b.parent || a.pinned != b.pinned {
            return false;
        }
        let list = self.sibling_list(a.parent);
        let (Some(from), Some(to)) = (
            list.iter().position(|&v| v == id),
            list.iter().position(|&v| v == target),
        ) else {
            return false;
        };
        list.remove(from);
        list.insert(to, id);
        self.touch();
        true
    }

    /// Duplicate one tab, sharing immutable data until either filter changes.
    pub fn duplicate_view(&mut self, id: ViewId) -> Option<ViewId> {
        let node = self.view(id)?;
        let parent = node.parent;
        let next = self.next_view;
        let copy = ViewNode {
            id: next,
            title: format!("{} · 副本", node.title),
            note: node.note.clone(),
            query: node.query.clone(),
            base: node.base.clone(),
            filters: node.filters.clone(),
            rows: node.rows.clone(),
            parent,
            children: vec![],
            pinned: false,
        };
        let siblings = self.siblings(id);
        let pos = if node.pinned {
            siblings.partition_point(|&v| self.view(v).is_some_and(|n| n.pinned))
        } else {
            siblings.iter().position(|&v| v == id)? + 1
        };
        self.push_view(copy);
        self.sibling_list(parent).insert(pos, next);
        self.touch();
        Some(next)
    }

    pub fn branch_pinned(&self, id: ViewId) -> bool {
        let mut stack = vec![id];
        while let Some(v) = stack.pop() {
            if let Some(node) = self.view(v) {
                if node.pinned {
                    return true;
                }
                stack.extend(&node.children);
            }
        }
        false
    }

    /// Keep the existing snapshot format. Nodes are emitted in display order
    /// and rebuilt in ID order so parents exist before their filters are run.
    pub(crate) fn ordered_tabs(&self) -> impl Iterator<Item = &ViewNode> {
        let mut stack: Vec<_> = self.roots.iter().copied().rev().collect();
        std::iter::from_fn(move || {
            let node = self.view(stack.pop()?)?;
            stack.extend(node.children.iter().rev().copied());
            Some(node)
        })
    }
}

/// Undo data is scoped to one session. Disk-backed documents keep only their
/// opening parameters. Never hold their mappings or cached row bitmaps here.
#[derive(Clone)]
pub struct ClosedTab {
    nodes: Vec<ViewNode>,
    index: usize,
    docs: Vec<LogDoc>,
    marks: BTreeMap<DocId, crate::RowSet>,
    notes: BTreeMap<LineRef, crate::persist::BookmarkNote>,
    rules: Vec<HighlightRule>,
}
impl Session {
    pub fn close_for_undo(&mut self, id: ViewId) -> Option<ClosedTab> {
        let index = self.siblings(id).iter().position(|&v| v == id)?;
        let mut nodes = vec![];
        let mut stack = vec![id];
        let mut sources = BTreeSet::new();
        while let Some(v) = stack.pop() {
            let mut n = self.view(v)?.clone();
            stack.extend(n.children.iter().copied());
            match &n.base {
                Base::Doc(d) => {
                    sources.insert(*d);
                }
                Base::Merged(ds) => sources.extend(ds),
                Base::View(_) => {}
            }
            n.rows = Rows::List(Arc::default());
            nodes.push(n);
        }
        let mut docs: Vec<_> = sources
            .iter()
            .filter_map(|&d| self.doc(d).cloned())
            .collect();
        let mut marks = BTreeMap::new();
        let mut notes = BTreeMap::new();
        let mut rules = vec![];
        if !docs.is_empty() {
            for &d in &sources {
                if let Some(m) = self.bookmarks.get(&d) {
                    marks.insert(d, m.clone());
                }
            }
            notes.extend(
                self.notes
                    .iter()
                    .filter(|(l, _)| sources.contains(&l.doc))
                    .map(|(l, n)| (*l, n.clone())),
            );
            rules.extend(
                self.rules
                    .iter()
                    .filter(|r| matches!(r.scope, crate::RuleScope::Doc(d) if sources.contains(&d)))
                    .cloned(),
            );
        }
        self.remove_view(id);
        docs.retain(|doc| self.doc(doc.id).is_none());
        for doc in &mut docs {
            if !doc.ephemeral && !doc.memory_only {
                let mut info = LogDoc::missing(doc.id, doc.path.clone());
                info.plugin_id = doc.plugin_id.clone();
                info.archive_member = doc.archive_member.clone();
                info.encoding = doc.encoding;
                info.unmapped = doc.unmapped;
                info.offset_ns = doc.offset_ns;
                info.zone_minutes = doc.zone_minutes;
                info.day_base = doc.day_base;
                *doc = info;
            }
        }
        Some(ClosedTab {
            nodes,
            index,
            docs,
            marks,
            notes,
            rules,
        })
    }

    /// Called on a worker snapshot. Publish only after the entire branch is ready.
    pub fn reopen_tab(&mut self, tab: &ClosedTab, follow: bool) -> Result<ViewId, String> {
        let first = &tab.nodes[0];
        if first.parent.is_some_and(|p| self.view(p).is_none())
            || tab
                .nodes
                .iter()
                .any(|n| !matches!(self.views.get(n.id as usize), Some(None)))
        {
            return Err("原标签层级已变化".into());
        }
        for saved in &tab.docs {
            let d = saved.id;
            if !self.docs.get(d as usize).is_some_and(|doc| doc.retired) {
                return Err("原文档位置已变化".into());
            }
            self.docs[d as usize] = saved.clone();
            if !saved.ephemeral && !saved.memory_only {
                self.docs[d as usize].unmapped |= follow;
                self.reload_doc(d, ReloadMode::Rewrite)
                    .map_err(|e| format!("{} · {e}", saved.path.display()))?;
            }
            let len = self.docs[d as usize].len();
            if let Some(mut marks) = tab.marks.get(&d).cloned() {
                marks.truncate_rows(len);
                Arc::make_mut(&mut self.bookmarks).insert(d, marks);
            }
            Arc::make_mut(&mut self.notes).extend(
                tab.notes
                    .iter()
                    .filter(|(l, _)| l.doc == d && (l.line as usize) < len)
                    .map(|(l, n)| (*l, n.clone())),
            );
            self.rules.extend(
                tab.rules
                    .iter()
                    .filter(|r| matches!(r.scope,crate::RuleScope::Doc(id) if id==d))
                    .cloned(),
            );
            self.normalize_marks(d);
            self.doc_epochs.insert(d, self.revision + 1);
            self.marks_rev = self.revision + 1;
            self.rules_rev = self.revision + 1;
        }
        for n in &tab.nodes {
            self.views[n.id as usize] = Some(n.clone());
        }
        let boundary = self
            .siblings(first.id)
            .partition_point(|&v| self.view(v).is_some_and(|n| n.pinned));
        let list = self.sibling_list(first.parent);
        list.insert(tab.index.clamp(boundary, list.len()), first.id);
        self.recompute_subtree(first.id);
        self.touch();
        Ok(first.id)
    }
}

impl ClosedTab {
    pub fn root_id(&self) -> ViewId {
        self.nodes[0].id
    }
}
#[derive(Clone, Default)]
pub struct Marks {
    marks: Arc<BTreeMap<DocId, crate::RowSet>>,
    notes: Arc<BTreeMap<LineRef, crate::persist::BookmarkNote>>,
}
impl Session {
    pub fn capture_marks(&self) -> Marks {
        Marks {
            marks: self.bookmarks.clone(),
            notes: self.notes.clone(),
        }
    }
    pub fn restore_marks(&mut self, m: &Marks) {
        self.bookmarks = m.marks.clone();
        self.notes = m.notes.clone();
        self.recompute_bookmark_views();
        self.touch();
    }
    pub fn relocate(&mut self, d: DocId, path: std::path::PathBuf) -> Result<(), String> {
        if !self.doc(d).is_some_and(|doc| doc.missing) {
            return Err("仅可重新定位不可用的文件".into());
        }
        let old = std::mem::replace(&mut self.docs[d as usize].path, path);
        if let Err(e) = self.reload_doc(d, ReloadMode::Rewrite) {
            self.docs[d as usize].path = old;
            return Err(e.to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    #[test]
    fn reopen_reloads_sources_and_preserves_live_views() {
        let mut s = Session::new(PluginRegistry::new(vec![]));
        let file = std::env::temp_dir().join(format!("reopen-{}-test.log", std::process::id()));
        std::fs::write(&file, "hello\n").unwrap();
        let d = s.open_path(&file).unwrap();
        let root = s.create_doc_view(d).unwrap();
        let v = s.fork_view(root, "hello").unwrap();
        s.toggle_bookmark(LineRef::new(d, 0));
        let closed = s.close_for_undo(root).unwrap();
        assert!(s.doc(d).is_none());
        std::fs::write(&file, "hello\nhello again\n").unwrap();
        let other = s.open_text("other.log", "different");
        s.create_doc_view(other).unwrap();
        s.reopen_tab(&closed, false).unwrap();
        assert_eq!(s.visible_len(v), 2);
        assert_eq!(s.bookmark_count(d), 1);
        assert_eq!(s.roots().len(), 2);
        drop(s);
        std::fs::remove_file(file).unwrap();
    }
}
