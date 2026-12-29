//! A view keeps a root-relative mask. Iterating candidates never walks the
//! view tree. A suffix refresh keeps all ranks before the first dirty word.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

#[derive(Default)]
pub struct ScanControl {
    cancelled: AtomicBool,
    done: AtomicUsize,
    total: AtomicUsize,
}
impl ScanControl {
    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
    pub fn progress(&self) -> (usize, usize) {
        (self.done.load(Relaxed), self.total.load(Relaxed))
    }
    pub fn report(&self, done: usize, total: usize) {
        self.done.store(done, Relaxed);
        self.total.store(total, Relaxed);
    }
}
impl Session {
    pub fn set_scan_control(&mut self, control: Option<Arc<ScanControl>>) {
        self.scan_control = control;
    }

    pub(crate) fn compute_rows(&self, base: &Base, query: &Query) -> Rows {
        let input = match base {
            Base::Doc(d) => {
                if let Some(bag) = self
                    .doc(*d)
                    .and_then(LogDoc::bag)
                    .filter(|b| b.has_log_permutation())
                {
                    Rows::List(Arc::new(
                        (0..bag.len())
                            .map(|i| LineRef::new(*d, bag.log_line(i)))
                            .collect(),
                    ))
                } else {
                    Rows::Doc(*d)
                }
            }
            Base::Merged(ids) => {
                let docs: Vec<_> = ids.iter().filter_map(|d| self.doc(*d)).collect();
                use crate::filter::SearchOrder;
                let rows = match query.order {
                    Some(SearchOrder::File) => docs
                        .iter()
                        .flat_map(|d| (0..d.len()).map(|i| LineRef::new(d.id, i)))
                        .collect(),
                    Some(SearchOrder::Level) => {
                        let mut levels: [Vec<LineRef>; 7] = Default::default();
                        for doc in docs {
                            let plugin = self.plugin_for(doc.id);
                            let mut i = 0;
                            while i < doc.len() {
                                if self.scan_cancelled() {
                                    break;
                                }
                                let end = doc.event_bounds(i).1.max(i + 1);
                                let level = doc
                                    .indexed_fields(i)
                                    .map(|f| f.0)
                                    .unwrap_or_else(|| plugin.severity(&doc.line_text(i)));
                                let bucket = level.map_or(6, |l| 5 - l as usize);
                                levels[bucket].extend((i..end).map(|j| LineRef::new(doc.id, j)));
                                i = end;
                            }
                        }
                        levels.into_iter().flatten().collect()
                    }
                    _ => merge_docs(&docs),
                };
                Rows::List(Arc::new(rows))
            }
            Base::View(parent) => self
                .view(*parent)
                .map(|n| n.rows.clone())
                .unwrap_or_else(|| Rows::List(Arc::default())),
        };
        self.filter_input(input, query, 0, Bitmap::default()).0
    }

    fn filter_input(
        &self,
        input: Rows,
        query: &Query,
        dirty: usize,
        mut bits: Bitmap,
    ) -> (Rows, usize) {
        if query.is_all() {
            return (input, dirty);
        }
        let (source, parent) = match input {
            Rows::Doc(id) => (BitsSource::Doc(id), None),
            Rows::List(list) => (BitsSource::List(list), None),
            Rows::Bits(b) => (b.source, Some(b.bits)),
        };
        let size = match &source {
            BitsSource::Doc(id) => self.docs[*id as usize].len(),
            BitsSource::List(list) => list.len(),
            BitsSource::Parent(_) => unreachable!("new masks use document or timeline coordinates"),
        };
        let mask = parent.as_deref().filter(|m| m.count_ones() != m.len());
        let total = mask.map_or(size, Bitmap::count_ones);
        let rank = |pos| mask.map_or(pos, |m| m.count_before(pos));
        let position = |i| mask.map_or(i, |m| m.select(i).unwrap_or(size));
        let at = |i| source.get(i).unwrap();
        // A new match can add preceding context. Recheck just enough earlier
        // matches to restore the left edge of that window.
        let mut from = dirty.min(bits.len()).min(size);
        if query.around > 0 {
            from = position(rank(from).saturating_sub(query.around)).min(from);
        }
        let single = if let BitsSource::Doc(id) = &source {
            Some(&self.docs[*id as usize])
        } else {
            None
        };
        let multiline = single.map_or_else(
            || self.docs.iter().any(LogDoc::has_continuations),
            LogDoc::has_continuations,
        );
        if multiline && from > 0 && from < size {
            if let Some(d) = single {
                from = d.event_bounds(from).0;
            } else if query.around > 0 {
                from = 0;
            }
        }
        let begin = rank(from).saturating_sub(query.around);
        let start = position(begin);
        bits.reset_tail(from, size);
        let plugins = self.plugin_table();
        let bookmarks = query.uses_bookmarks();
        let highlights = query.uses_highlights();
        let scans = query.scans_text();
        let metadata = query.expr.metadata_only();
        let templates = query.expr.uses_template();
        let previous = PreviousCache::default();
        let mut filled = rank(from);
        let mut visit = |idx: usize, pos: usize| {
            if idx % 1024 == 0 {
                if let Some(c) = &self.scan_control {
                    c.report(idx, total);
                    if c.cancelled() {
                        return false;
                    }
                }
            }
            let lr = at(pos);
            let doc = &self.docs[lr.doc as usize];
            let line = lr.line as usize;
            let row = BagRow {
                doc,
                line,
                previous: &previous,
                ctl: self.scan_control.as_deref(),
                id: lr.doc,
            };
            let matched = if doc.bag().is_some() && !scans {
                query.matches_index(&row)
            } else {
                let fields = if metadata {
                    doc.indexed_fields(line)
                } else {
                    None
                };
                let text = if fields.is_some() {
                    crate::source::LineText::Plain("")
                } else {
                    doc.line_text(line)
                };
                let head = templates
                    .then(|| doc.event_bounds(line).0)
                    .filter(|&h| h != line)
                    .map(|h| doc.line_text(h));
                let ctx = MatchCtx {
                    event_head: head.as_deref(),
                    highlighted: highlights && self.rules_for(lr).any(|r| r.is_match(&text)),
                    text: &text,
                    plugin: plugins[lr.doc as usize].as_ref(),
                    time: doc.time_at(line).unwrap_or(0),
                    bookmarked: bookmarks && self.is_bookmarked(lr),
                };
                if doc.bag().is_some() {
                    query.matches_bag(&row, &ctx)
                } else if let Some((level, module)) = fields {
                    query.expr.matches_metadata(&ctx, level, module)
                } else {
                    query.matches(&ctx)
                }
            };
            if matched {
                if query.around == 0 {
                    bits.set(pos);
                } else {
                    let end = idx
                        .saturating_add(query.around)
                        .saturating_add(1)
                        .min(total);
                    for i in idx.saturating_sub(query.around).max(filled)..end {
                        bits.set(position(i));
                    }
                    filled = filled.max(end);
                }
            }
            true
        };
        if let Some(m) = mask {
            for (offset, pos) in m.positions(start).enumerate() {
                if !visit(begin + offset, pos) {
                    break;
                }
            }
        } else {
            for i in start..size {
                if !visit(i, i) {
                    break;
                }
            }
        }
        if multiline {
            if let Some(d) = single {
                let mut i = from;
                while i < size {
                    if i % 1024 == 0 && self.scan_control.as_ref().is_some_and(|c| c.cancelled()) {
                        break;
                    }
                    if !bits.get(i) {
                        i += 1;
                        continue;
                    }
                    let (a, b) = d.event_bounds(i);
                    for j in a..b {
                        if mask.is_none_or(|m| m.get(j)) {
                            bits.set(j);
                        }
                    }
                    i = b;
                }
            } else {
                let mut heads = std::collections::HashSet::new();
                for i in bits.positions(from) {
                    let l = at(i);
                    let doc = &self.docs[l.doc as usize];
                    if doc.has_continuations() {
                        heads.insert(self.event_head(l));
                    }
                }
                if !heads.is_empty() {
                    for i in from..size {
                        if !bits.get(i)
                            && mask.is_none_or(|m| m.get(i))
                            && heads.contains(&self.event_head(at(i)))
                        {
                            bits.set(i);
                        }
                    }
                }
            }
        }
        bits.finish_from(from);
        let bits = parent
            .filter(|m| m.count_ones() == bits.count_ones())
            .unwrap_or_else(|| Arc::new(bits));
        (Rows::Bits(BitRows { source, bits }), from)
    }

    pub(super) fn refresh_tail(&mut self, doc: DocId, start: usize) {
        self.doc_epochs.insert(doc, self.revision + 1);
        for root in self.roots.clone() {
            if !self.view_docs(root).contains(&doc) {
                continue;
            }
            let mut dirty = start;
            let input = match &self.view(root).unwrap().base {
                Base::Doc(_) => Rows::Doc(doc),
                Base::Merged(ids) => {
                    if matches!(
                        self.view(root).unwrap().filters.order,
                        Some(crate::filter::SearchOrder::File | crate::filter::SearchOrder::Level)
                    ) {
                        self.recompute_subtree(root);
                        continue;
                    }
                    let ids = ids.clone();
                    let prior = match &self.view(root).unwrap().rows {
                        Rows::List(v) => v,
                        Rows::Bits(BitRows {
                            source: BitsSource::List(v),
                            ..
                        }) => v,
                        _ => {
                            self.recompute_subtree(root);
                            continue;
                        }
                    };
                    let n = self.docs[doc as usize].len();
                    let old_n = prior.len().saturating_sub(
                        ids.iter()
                            .filter(|&&id| id != doc)
                            .map(|&id| self.docs[id as usize].len())
                            .sum::<usize>(),
                    );
                    let first = self.docs[doc as usize].time_at(start).unwrap_or(0);
                    // Late messages and an edited last line can move earlier in the
                    // merge. Preserve tie order by remerging only this affected tree.
                    if start != old_n
                        || prior
                            .last()
                            .is_some_and(|&lr| self.line_time(lr).unwrap_or(0) >= first)
                        || (start + 1..n).any(|i| {
                            self.docs[doc as usize].time_at(i)
                                < self.docs[doc as usize].time_at(i - 1)
                        })
                    {
                        self.recompute_subtree(root);
                        continue;
                    }
                    dirty = prior.len();
                    let mut list = prior.clone();
                    // Release dependent timeline references before growing the list.
                    self.detach_list(root);
                    Arc::make_mut(&mut list).extend((start..n).map(|i| LineRef::new(doc, i)));
                    Rows::List(list)
                }
                _ => continue,
            };
            self.extend_tree(root, input, dirty);
        }
    }
    fn detach_list(&mut self, id: ViewId) {
        let Some(node) = self.views[id as usize].as_mut() else {
            return;
        };
        match &mut node.rows {
            Rows::Bits(b) => b.source = BitsSource::List(Arc::default()),
            Rows::List(v) => *v = Arc::default(),
            Rows::Doc(_) => {}
        }
        for child in node.children.clone() {
            self.detach_list(child);
        }
    }

    fn extend_tree(&mut self, id: ViewId, input: Rows, dirty: usize) {
        let node = self.views[id as usize].as_mut().unwrap();
        let children = node.children.clone();
        let q = node.filters.clone();
        let old = std::mem::replace(&mut node.rows, Rows::Doc(0));
        let bits = match old {
            Rows::Bits(b) if !q.is_all() => Arc::unwrap_or_clone(b.bits),
            _ => Bitmap::default(),
        };
        let (rows, dirty) = self.filter_input(input, &q, dirty, bits);
        let kept = match &rows {
            Rows::Bits(b) => b.bits.count_before(dirty),
            _ => dirty,
        };
        self.appends.insert(id, (self.rows_rev(id), kept));
        self.row_epochs.insert(id, self.revision + 1);
        self.views[id as usize].as_mut().unwrap().rows = rows.clone();
        for child in children {
            if matches!(self.view(child).unwrap().base, Base::View(_)) {
                self.extend_tree(child, rows.clone(), dirty);
            } else {
                self.recompute_subtree(child);
            }
        }
    }
}
