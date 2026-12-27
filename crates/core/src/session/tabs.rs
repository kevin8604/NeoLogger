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
