use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::bits::Bitmap;
use crate::filter::{invert_query, parse_query, IndexedLine, MatchCtx, Query};
use crate::mcap::{self, HistoryKind};
use crate::merge::merge_docs;
use crate::plugin::Severity;
use crate::plugin::{LogPlugin, PluginRegistry};
use crate::source::{DocId, LineRef, LogDoc, TextEncoding};
use crate::style::{HighlightRule, RowStyle};

pub type ViewId = u32;

#[derive(Clone, Debug)]
pub enum Base {
    Doc(DocId),
    Merged(Vec<DocId>),
    View(ViewId),
}

/// How the caller classified the on-disk change when reloading a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadMode {
    /// The file kept its prefix and grew; existing line numbers stay valid.
    Append,
    /// The file was truncated, replaced or rotated; line anchors are invalid.
    Rewrite,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReloadReport {
    pub lines: usize,
    pub dropped_bookmarks: usize,
}

#[derive(Clone, Debug)]
pub enum BitsSource {
    Doc(DocId),
    List(Arc<Vec<LineRef>>),
    Parent(Arc<Rows>),
}

impl BitsSource {
    fn get(&self, idx: usize) -> Option<LineRef> {
        match self {
            BitsSource::Doc(doc) => Some(LineRef::new(*doc, idx)),
            BitsSource::List(list) => list.get(idx).copied(),
            BitsSource::Parent(rows) => Some(rows.get_unchecked(idx)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BitRows {
    pub source: BitsSource,
    pub bits: Arc<Bitmap>,
}

impl BitRows {
    pub fn get(&self, idx: usize) -> Option<LineRef> {
        self.source.get(self.bits.select(idx)?)
    }
}

#[derive(Clone, Debug)]
pub enum Rows {
    /// Zero-copy view over every line of one document.
    Doc(DocId),
    /// Materialized line references (merged views).
    List(Arc<Vec<LineRef>>),
    /// Bitmap over the parent rows: one bit per candidate, ~1/64 the memory.
    Bits(BitRows),
}

impl Rows {
    pub fn len(&self, docs: &[LogDoc]) -> usize {
        match self {
            Rows::Doc(doc) => docs.get(*doc as usize).map_or(0, |d| d.len()),
            Rows::List(list) => list.len(),
            Rows::Bits(rows) => rows.bits.count_ones(),
        }
    }

    pub fn is_empty(&self, docs: &[LogDoc]) -> bool {
        self.len(docs) == 0
    }

    pub fn get(&self, idx: usize, _docs: &[LogDoc]) -> LineRef {
        match self {
            Rows::Doc(doc) => LineRef::new(*doc, idx),
            Rows::List(list) => list[idx],
            Rows::Bits(rows) => rows.get(idx).expect("bitmap row index out of range"),
        }
    }

    fn get_unchecked(&self, idx: usize) -> LineRef {
        match self {
            Rows::Doc(doc) => LineRef::new(*doc, idx),
            Rows::List(list) => list[idx],
            Rows::Bits(rows) => rows.get(idx).expect("bitmap row index out of range"),
        }
    }
}

#[derive(Clone)]
pub struct ViewNode {
    pub id: ViewId,
    pub title: String,
    pub note: String,
    pub query: String,
    pub base: Base,
    pub filters: Query,
    pub rows: Rows,
    pub parent: Option<ViewId>,
    pub children: Vec<ViewId>,
    pub pinned: bool,
}

#[cfg(test)]
mod ordinary_tests;
mod scan;
mod tabs;
pub use scan::ScanControl;
pub use tabs::{ClosedTab, Marks};

#[derive(Clone)]
pub struct Session {
    pub(crate) plugins: PluginRegistry,
    pub(crate) docs: Vec<LogDoc>,
    pub(crate) views: Vec<Option<ViewNode>>,
    pub(crate) roots: Vec<ViewId>,
    pub(crate) notes: Arc<BTreeMap<LineRef, crate::persist::BookmarkNote>>,
    pub(crate) bookmarks: Arc<BTreeMap<DocId, crate::RowSet>>,
    pub(crate) rules: Vec<HighlightRule>,
    pub(crate) next_view: ViewId,
    pub(crate) next_rule: u64,
    revision: u64,
    structure_rev: u64,
    row_epochs: BTreeMap<ViewId, u64>,
    appends: BTreeMap<ViewId, (u64, usize)>,
    doc_epochs: BTreeMap<DocId, u64>,
    marks_rev: u64,
    rules_rev: u64,
    scan_control: Option<Arc<ScanControl>>,
}

impl Session {
    pub fn new(plugins: PluginRegistry) -> Self {
        Self {
            plugins,
            docs: Vec::new(),
            views: Vec::new(),
            roots: Vec::new(),
            notes: Arc::default(),
            bookmarks: Arc::default(),
            rules: Vec::new(),
            next_view: 0,
            next_rule: 0,
            revision: 0,
            structure_rev: 0,
            row_epochs: Default::default(),
            appends: Default::default(),
            doc_epochs: Default::default(),
            marks_rev: 0,
            rules_rev: 0,
            scan_control: None,
        }
    }

    /// Bumped whenever rows or line text can change. UI caches (wrap layout,
    /// galley metrics) key on it.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Bumped with every session mutation, including views, bookmarks and reloads.
    /// The app autosaves when this moves.
    pub fn structure_rev(&self) -> u64 {
        self.structure_rev
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.structure_rev = self.structure_rev.wrapping_add(1);
    }

    pub fn scan_cancelled(&self) -> bool {
        self.scan_control.as_ref().is_some_and(|c| c.cancelled())
    }
    /// The previous generation and the number of unchanged visible rows.
    pub fn appended_after(&self, v: ViewId) -> Option<(u64, usize)> {
        self.appends.get(&v).copied()
    }
    pub fn rows_rev(&self, id: ViewId) -> u64 {
        self.row_epochs.get(&id).copied().unwrap_or(0)
    }
    pub fn content_rev(&self, id: DocId) -> u64 {
        self.doc_epochs.get(&id).copied().unwrap_or(0)
    }
    pub fn bookmark_rev(&self) -> u64 {
        self.marks_rev
    }
    pub fn highlight_rev(&self) -> u64 {
        self.rules_rev
    }

    fn rebuild_doc(&mut self, doc: DocId) {
        self.doc_epochs.insert(doc, self.revision + 1);
        self.normalize_marks(doc);
        let roots = self.roots.clone();
        for id in roots {
            if self.view_docs(id).contains(&doc) {
                self.recompute_subtree(id);
            }
        }
    }

    pub fn plugins(&self) -> &PluginRegistry {
        &self.plugins
    }

    pub fn docs(&self) -> &[LogDoc] {
        &self.docs
    }

    pub fn doc(&self, id: DocId) -> Option<&LogDoc> {
        self.docs.get(id as usize).filter(|d| !d.retired)
    }

    pub fn view(&self, id: ViewId) -> Option<&ViewNode> {
        self.views.get(id as usize).and_then(|v| v.as_ref())
    }

    pub fn roots(&self) -> &[ViewId] {
        &self.roots
    }

    pub fn views(&self) -> impl Iterator<Item = &ViewNode> {
        self.views.iter().flatten()
    }

    pub fn doc_ids(&self) -> impl Iterator<Item = DocId> + '_ {
        self.docs.iter().filter(|d| !d.retired).map(|d| d.id)
    }

    pub fn view_path(&self, id: ViewId) -> Vec<ViewId> {
        let mut path = Vec::new();
        let mut cursor = Some(id);
        while let Some(current) = cursor {
            path.push(current);
            cursor = self.view(current).and_then(|v| v.parent);
        }
        path.reverse();
        path
    }

    pub fn view_docs(&self, id: ViewId) -> Vec<DocId> {
        let mut cursor = Some(id);
        while let Some(current) = cursor {
            let Some(node) = self.view(current) else {
                return Vec::new();
            };
            match &node.base {
                Base::Doc(doc) => return vec![*doc],
                Base::Merged(docs) => return docs.clone(),
                Base::View(parent) => cursor = Some(*parent),
            }
        }
        Vec::new()
    }

    pub fn total_lines(&self) -> usize {
        self.docs.iter().map(|d| d.len()).sum()
    }

    pub fn open_path(&mut self, path: impl AsRef<Path>) -> io::Result<DocId> {
        self.open_path_with(path, None)
    }

    pub fn open_path_with(
        &mut self,
        path: impl AsRef<Path>,
        encoding: Option<TextEncoding>,
    ) -> io::Result<DocId> {
        if let Some(doc) = self.docs.iter().find(|d| {
            !d.retired
                && !d.missing
                && !d.ephemeral
                && d.path == path.as_ref()
                && encoding.is_none_or(|e| d.encoding == e)
        }) {
            return Ok(doc.id);
        }
        self.open_distinct(path.as_ref(), encoding)
    }
    // Legacy sessions may have two independent documents for the same path.
    pub(crate) fn open_distinct(
        &mut self,
        path: &Path,
        encoding: Option<TextEncoding>,
    ) -> io::Result<DocId> {
        let id = self.docs.len() as DocId;
        let doc = LogDoc::open_with(id, path, encoding)?;
        Ok(self.attach_document(doc))
    }

    /// Accepts a document indexed off the UI thread. IDs are assigned here only.
    pub fn attach_document(&mut self, mut doc: LogDoc) -> DocId {
        let id = self.docs.len() as DocId;
        doc.id = id;
        Self::prepare_document(&mut doc, &self.plugins, |_, _| true);
        self.attach_prepared(doc)
    }

    pub fn prepare_document(
        doc: &mut LogDoc,
        plugins: &PluginRegistry,
        progress: impl FnMut(usize, usize) -> bool,
    ) -> bool {
        if doc.bag().is_some() {
            doc.plugin_id = "mcap".into();
            return true;
        }
        let sample = doc.sample_lines(200);
        let plugin = plugins.detect(&doc.path, &sample.iter().map(|x| &**x).collect::<Vec<_>>());
        doc.index_times(plugin.as_ref(), progress)
    }

    pub fn attach_prepared(&mut self, mut doc: LogDoc) -> DocId {
        let id = self.docs.len() as DocId;
        doc.id = id;
        self.docs.push(doc);
        self.touch();
        id
    }

    pub fn open_text(&mut self, name: &str, content: &str) -> DocId {
        let id = self.docs.len() as DocId;
        let mut doc = LogDoc::from_string(id, name, content);
        let plugin = {
            let sample = doc.sample_lines(200);
            self.plugins.detect(
                Path::new(name),
                &sample.iter().map(|x| &**x).collect::<Vec<_>>(),
            )
        };
        apply_plugin(&mut doc, plugin.as_ref());
        self.docs.push(doc);
        self.touch();
        id
    }

    /// Avoid a large synchronous remerge for late messages, partial rows or
    /// an event that now spans a large part of the old document.
    pub fn expensive_append(&self, patch: &crate::source::AppendPatch, limit: usize) -> bool {
        let Some(doc) = self.doc(patch.doc) else {
            return true;
        };
        if doc.len().saturating_sub(doc.append_from(patch)) >= limit {
            return true;
        }
        self.roots
            .iter()
            .filter_map(|id| self.view(*id))
            .any(|root| {
                let Base::Merged(ids) = &root.base else {
                    return false;
                };
                if !ids.contains(&patch.doc) {
                    return false;
                }
                let list = match &root.rows {
                    Rows::List(list)
                    | Rows::Bits(BitRows {
                        source: BitsSource::List(list),
                        ..
                    }) => list,
                    _ => return true,
                };
                list.len() >= limit
                    && (matches!(
                        root.filters.order,
                        Some(crate::filter::SearchOrder::Level | crate::filter::SearchOrder::File)
                    ) || list.last().is_some_and(|&lr| {
                        !doc.strictly_after(patch, self.line_time(lr).unwrap_or(0))
                    }))
            })
    }

    pub fn publish_append(
        &mut self,
        patch: crate::source::AppendPatch,
    ) -> io::Result<ReloadReport> {
        let id = patch.doc;
        if !self.doc(id).is_some_and(|d| {
            d.indexed_bytes() == patch.old_len
                && d.path == patch.path
                && d.plugin_id == patch.plugin
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "追加期间文档已变化",
            ));
        }
        let start = self.docs[id as usize].install_append(patch);
        let lines = self.docs[id as usize].len();
        if start < lines {
            if start == 0 {
                self.normalize_marks(id);
            }
            self.refresh_tail(id, start);
            // The file already persists its own tail. Appending alone must not
            // serialize the entire session (including every bookmark).
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(ReloadReport {
            lines,
            dropped_bookmarks: 0,
        })
    }

    /// Re-maps a document from disk, keeping its id, plugin and day base.
    /// Callers classify the on-disk change from file metadata: an append keeps
    /// line numbers meaningful, while a rewrite (truncation or rotation) drops
    /// every bookmark for that document. Views are rebuilt afterwards.
    pub fn reload_doc(&mut self, doc_id: DocId, mode: ReloadMode) -> io::Result<ReloadReport> {
        let Some(old) = self.doc(doc_id) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "文档不存在"));
        };
        let path = old.path.clone();
        let plugin_id = old.plugin_id.clone();
        let day_base = old.day_base;
        let (offset, zone) = (old.offset_ns, old.zone_minutes);
        let encoding = old.encoding;
        let unmapped = old.unmapped;
        let member = old.archive_member.clone();
        if member.is_none() && matches!(mode, ReloadMode::Append) {
            if self.docs[doc_id as usize].bag().is_none() {
                let plugin = self.plugins.by_id(&plugin_id);
                if !self.docs[doc_id as usize].missing
                    && path.metadata()?.len() == self.docs[doc_id as usize].indexed_bytes()
                {
                    return Ok(ReloadReport {
                        lines: self.docs[doc_id as usize].len(),
                        dropped_bookmarks: 0,
                    });
                }
                if let Some(patch) = self.docs[doc_id as usize].read_append(plugin.as_ref())? {
                    return self.publish_append(patch);
                }
            } else if !self.docs[doc_id as usize].bag_shared() {
                if let Some(report) = self.append_mcap_file(doc_id)? {
                    return Ok(report);
                }
            }
        }
        let mut doc = if member.is_some() {
            LogDoc::open_member(
                doc_id,
                &path,
                member.as_deref(),
                Some(encoding),
                &mut |_, _| true,
            )?
        } else if unmapped {
            LogDoc::open_owned(doc_id, &path, Some(encoding))?
        } else {
            LogDoc::open_with(doc_id, &path, Some(encoding))?
        };
        doc.day_base = day_base;
        doc.offset_ns = offset;
        doc.zone_minutes = zone;
        doc.missing = false;
        doc.unmapped |= unmapped;
        let plugin = self.plugins.by_id(if doc.bag().is_some() {
            "mcap"
        } else {
            &plugin_id
        });
        apply_plugin(&mut doc, plugin.as_ref());
        let lines = doc.len();
        self.docs[doc_id as usize] = doc;
        std::sync::Arc::make_mut(&mut self.notes).retain(|lr, _| {
            lr.doc != doc_id || (mode == ReloadMode::Append && (lr.line as usize) < lines)
        });
        let dropped_bookmarks = match mode {
            ReloadMode::Rewrite => std::sync::Arc::make_mut(&mut self.bookmarks)
                .remove(&doc_id)
                .map_or(0, |set| set.len()),
            ReloadMode::Append => {
                match std::sync::Arc::make_mut(&mut self.bookmarks).get_mut(&doc_id) {
                    Some(set) => {
                        let before = set.len();
                        set.truncate_rows(lines);
                        before - set.len()
                    }
                    None => 0,
                }
            }
        };
        self.rebuild_doc(doc_id);
        if self.docs[doc_id as usize].bag().is_some() {
            self.rebuild_mcap_series();
        }
        self.touch();
        Ok(ReloadReport {
            lines,
            dropped_bookmarks,
        })
    }

    /// Re-decodes one file with an explicit encoding and rebuilds its timeline.
    pub fn set_doc_encoding(&mut self, doc_id: DocId, encoding: TextEncoding) -> io::Result<()> {
        let Some(old) = self.doc(doc_id) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "文档不存在"));
        };
        if old.bag().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MCAP 不使用文本编码",
            ));
        }
        if old.missing || !old.path.is_file() {
            if let Some(slot) = self.docs.get_mut(doc_id as usize) {
                slot.encoding = encoding;
            }
            self.touch();
            return Ok(());
        }
        let path = old.path.clone();
        let plugin_id = old.plugin_id.clone();
        let day_base = old.day_base;
        let (offset, zone) = (old.offset_ns, old.zone_minutes);
        let unmapped = old.unmapped;
        let mut doc = if old.archive_member.is_some() {
            LogDoc::open_member(
                doc_id,
                &path,
                old.archive_member.as_deref(),
                Some(encoding),
                &mut |_, _| true,
            )?
        } else if unmapped {
            LogDoc::open_owned(doc_id, &path, Some(encoding))?
        } else {
            LogDoc::open_with(doc_id, &path, Some(encoding))?
        };
        doc.day_base = day_base;
        doc.offset_ns = offset;
        doc.zone_minutes = zone;
        doc.unmapped |= unmapped;
        let plugin = self.plugins.by_id(if doc.bag().is_some() {
            "mcap"
        } else {
            &plugin_id
        });
        apply_plugin(&mut doc, plugin.as_ref());
        let lines = doc.len();
        self.docs[doc_id as usize] = doc;
        if let Some(set) = std::sync::Arc::make_mut(&mut self.bookmarks).get_mut(&doc_id) {
            set.truncate_rows(lines);
            if set.is_empty() {
                std::sync::Arc::make_mut(&mut self.bookmarks).remove(&doc_id);
            }
        }
        self.rebuild_doc(doc_id);
        self.touch();
        Ok(())
    }

    /// Marks a previously opened file as unavailable without dropping its views.
    pub fn mark_unavailable(&mut self, doc_id: DocId) -> bool {
        let Some(doc) = self.docs.get_mut(doc_id as usize) else {
            return false;
        };
        if doc.missing || !doc.path.is_absolute() {
            return false;
        }
        doc.missing = true;
        self.touch();
        true
    }

    /// Drops the file mapping and uses bounded reads so rotation can replace it.
    pub fn unpin_doc(&mut self, doc_id: DocId) -> io::Result<ReloadReport> {
        let Some(doc) = self.docs.get_mut(doc_id as usize) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "文档不存在"));
        };
        if doc.missing || doc.archive_member.is_some() || !doc.path.is_file() {
            return Ok(ReloadReport {
                lines: doc.len(),
                dropped_bookmarks: 0,
            });
        }
        if doc.unmapped {
            return Ok(ReloadReport {
                lines: doc.len(),
                dropped_bookmarks: 0,
            });
        }
        if doc.bag().is_none() {
            doc.unpin();
            if doc.path.metadata()?.len() == doc.indexed_bytes() {
                return Ok(ReloadReport {
                    lines: doc.len(),
                    dropped_bookmarks: 0,
                });
            }
        }
        self.reload_doc(doc_id, ReloadMode::Append)
    }

    /// Adds a document to an existing time-merged view and rebuilds it.
    pub fn append_merged_doc(&mut self, view: ViewId, doc: DocId) -> bool {
        if self.doc(doc).is_none() {
            return false;
        }
        let added = {
            let Some(node) = self
                .views
                .get_mut(view as usize)
                .and_then(|slot| slot.as_mut())
            else {
                return false;
            };
            let Base::Merged(docs) = &mut node.base else {
                return false;
            };
            if docs.contains(&doc) {
                return false;
            }
            docs.push(doc);
            true
        };
        if added {
            self.recompute_subtree(view);
            self.touch();
        }
        added
    }

    pub(crate) fn push_unavailable(
        &mut self,
        path: impl Into<std::path::PathBuf>,
        plugin_id: &str,
        day_base: i64,
        encoding: Option<TextEncoding>,
    ) -> DocId {
        let id = self.docs.len() as DocId;
        let mut doc = LogDoc::missing(id, path);
        doc.day_base = day_base;
        doc.plugin_id = plugin_id.to_string();
        if let Some(encoding) = encoding {
            doc.encoding = encoding;
        }
        self.docs.push(doc);
        self.touch();
        id
    }

    pub fn calibrate(&mut self, id: DocId, offset: i64, zone: i32) -> Result<(), String> {
        let d = self.docs.get_mut(id as usize).ok_or("文件不存在")?;
        if !(-840..=840).contains(&zone) || d.bag().is_some() {
            return Err("仅支持普通日志，时区范围 ±14 小时".into());
        }
        d.offset_ns = offset;
        if d.zone_minutes != zone {
            d.zone_minutes = zone;
            let plugin = d.plugin_id.clone();
            self.set_doc_plugin(id, &plugin);
        } else {
            self.rebuild_doc(id);
            self.touch();
        }
        Ok(())
    }

    pub fn set_doc_plugin(&mut self, doc_id: DocId, plugin_id: &str) -> bool {
        let plugin = self.plugins.all().find(|p| p.id() == plugin_id).cloned();
        let Some(plugin) = plugin else {
            return false;
        };
        let Some(doc) = self.docs.get_mut(doc_id as usize) else {
            return false;
        };
        if doc.bag().is_some() && plugin_id != "mcap" {
            return false;
        }
        apply_plugin(doc, plugin.as_ref());
        self.rebuild_doc(doc_id);
        self.touch();
        true
    }

    /// Borrows the plugin without cloning the `Arc`; used on per-row hot paths.
    pub fn plugin_for(&self, doc: DocId) -> &dyn LogPlugin {
        self.docs.get(doc as usize).map_or_else(
            || self.plugins.fallback_ref(),
            |d| self.plugins.get(&d.plugin_id),
        )
    }

    pub fn plugin_id_of(&self, doc: DocId) -> &str {
        self.docs
            .get(doc as usize)
            .map(|d| d.plugin_id.as_str())
            .unwrap_or("plain")
    }

    pub fn create_doc_view(&mut self, doc: DocId) -> Option<ViewId> {
        let doc_ref = self.doc(doc)?;
        let id = self.next_view;
        let node = ViewNode {
            id,
            title: doc_ref.short_name(),
            note: String::new(),
            query: String::new(),
            base: Base::Doc(doc),
            filters: Query::all(),
            rows: self.compute_rows(&Base::Doc(doc), &Query::all()),
            parent: None,
            children: Vec::new(),
            pinned: false,
        };
        self.push_view(node);
        self.roots.push(id);
        if self.docs[doc as usize].bag().is_some() {
            if let Ok(child) = self.fork_view(id, "field:log=1") {
                self.set_view_meta(child, "日志", "日志型通道");
            }
        }
        self.touch();
        Some(id)
    }

    /// Opens the history of a topic, a publisher node, or one property.
    /// Property histories are change-only lines appended after the messages.
    /// Asking for the same history again returns the existing child view.
    pub fn open_mcap_history(&mut self, root: ViewId, kind: HistoryKind) -> Result<ViewId, String> {
        let query = kind.query();
        if let Some(existing) = self.find_query(root, &query) {
            return Ok(existing);
        }
        let doc = self
            .root_doc(root)
            .ok_or_else(|| "这个标签没有 MCAP 文档".to_string())?;
        if self
            .docs
            .get(doc as usize)
            .and_then(|doc| doc.mcap())
            .is_none()
        {
            return Err("当前文档不是 MCAP".to_string());
        }
        let id = self.fork_view(root, &query)?;
        let truncated = if let Some(key) = kind.series_key() {
            self.materialize_series(doc, &key)?
        } else {
            false
        };
        let note = if truncated {
            "原始采样已保留前 10000 行"
        } else {
            ""
        };
        self.set_view_meta(id, &kind.title(), note);
        Ok(id)
    }

    fn root_doc(&self, root: ViewId) -> Option<DocId> {
        match self.view(root).map(|view| &view.base) {
            Some(Base::Doc(doc)) => Some(*doc),
            _ => None,
        }
    }

    fn find_query(&self, root: ViewId, query: &str) -> Option<ViewId> {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let Some(node) = self.view(id) else {
                continue;
            };
            if id != root && node.query == query {
                return Some(id);
            }
            stack.extend(node.children.iter().copied());
        }
        None
    }

    fn materialize_series(&mut self, doc: DocId, key: &str) -> Result<bool, String> {
        let mut keys = self
            .docs
            .get(doc as usize)
            .and_then(|document| document.mcap())
            .map(|catalog| catalog.series.clone())
            .ok_or_else(|| "当前文档不是 MCAP".to_string())?;
        if !keys.iter().any(|existing| existing == key) {
            keys.push(key.to_string());
        }
        Ok(self.rewrite_series(doc, &keys))
    }

    /// Rebuilds property-history lines after a reload or session restore.
    pub(crate) fn rebuild_mcap_series(&mut self) {
        let mut by_doc: BTreeMap<DocId, Vec<String>> = BTreeMap::new();
        let views: Vec<(ViewId, String)> = self
            .views
            .iter()
            .flatten()
            .filter(|view| view.query.starts_with("field:series="))
            .map(|view| (view.id, view.query.clone()))
            .collect();
        for (id, query) in views {
            let Some(key) = query.strip_prefix("field:series=") else {
                continue;
            };
            let Some(root) = self.view_path(id).first().copied() else {
                continue;
            };
            let Some(doc) = self.root_doc(root) else {
                continue;
            };
            if self
                .docs
                .get(doc as usize)
                .and_then(|document| document.mcap())
                .is_none()
            {
                continue;
            }
            let list = by_doc.entry(doc).or_default();
            if !list.iter().any(|existing| existing == key) {
                list.push(key.to_string());
            }
        }
        for (doc, keys) in by_doc {
            self.rewrite_series(doc, &keys);
        }
    }

    fn rewrite_series(&mut self, doc: DocId, keys: &[String]) -> bool {
        let mut truncated = false;
        for series in keys {
            let Some((topic, field, raw)) = split_series(series) else {
                continue;
            };
            let (text, cut) = {
                let Some(bag) = self
                    .docs
                    .get(doc as usize)
                    .and_then(|document| document.bag())
                else {
                    continue;
                };
                bag.project(&topic, &field, raw)
            };
            truncated |= cut;
            let history = self.upsert_history(doc, series, text);
            self.retarget_series(doc, series, history);
        }
        self.touch();
        truncated
    }

    fn upsert_history(&mut self, owner: DocId, key: &str, text: String) -> DocId {
        let marker = format!("{}#history#{key}", self.docs[owner as usize].path.display());
        if let Some(index) = self
            .docs
            .iter()
            .position(|doc| doc.ephemeral && doc.path.to_string_lossy() == marker)
        {
            let id = index as DocId;
            self.docs[index] = history_doc(id, marker, text);
            let plugin = self.plugins.by_id("mcap");
            apply_plugin(&mut self.docs[index], plugin.as_ref());
            return id;
        }
        let id = self.docs.len() as DocId;
        let mut doc = history_doc(id, marker, text);
        let plugin = self.plugins.by_id("mcap");
        apply_plugin(&mut doc, plugin.as_ref());
        self.docs.push(doc);
        id
    }

    fn retarget_series(&mut self, owner: DocId, key: &str, history: DocId) {
        let query = format!("field:series={key}");
        let views: Vec<ViewId> = self
            .views
            .iter()
            .flatten()
            .filter(|view| view.query == query)
            .map(|view| view.id)
            .collect();
        for id in views {
            let Some(root) = self.view_path(id).first().copied() else {
                continue;
            };
            if self.root_doc(root) != Some(owner) {
                continue;
            }
            if let Some(node) = self.views[id as usize].as_mut() {
                node.base = Base::Doc(history);
            }
            self.recompute_subtree(id);
        }
    }

    pub fn open_time_range(
        &mut self,
        doc: DocId,
        start: i64,
        end: i64,
        topics: &[String],
        clock: crate::mcap_analysis::McapClock,
    ) -> Result<ViewId, String> {
        if start >= end {
            return Err("时间范围的起点必须早于终点".to_string());
        }
        let root = match self.doc_root(doc) {
            Some(root) => root,
            None => self
                .create_doc_view(doc)
                .ok_or_else(|| "文档不存在，无法派生时间范围".to_string())?,
        };
        self.derive_range(root, start, end, topics, clock, None)
    }

    /// Derive directly from the requested view, preserving its filters.
    pub fn derive_range(
        &mut self,
        root: ViewId,
        start: i64,
        end: i64,
        topics: &[String],
        clock: crate::McapClock,
        node: Option<&str>,
    ) -> Result<ViewId, String> {
        if start >= end {
            return Err("无效的时间范围".into());
        }
        let mut query = crate::time_range_query(start, end, topics, clock);
        let node = node.filter(|n| !n.is_empty() && *n != "-");
        if let Some(node) = node {
            query.push(' ');
            query.push_str(&mcap::field_term("node", node));
        }
        let parent = self.view(root).ok_or("视图不存在")?;
        if let Some(&id) = parent
            .children
            .iter()
            .find(|&&id| self.view(id).is_some_and(|v| v.query == query))
        {
            return Ok(id);
        }
        let id = self.fork_view(root, &query)?;
        let duration = end.saturating_sub(start) as f64 / 1e9;
        let scope = match node {
            Some(n) => format!(" · {n}"),
            None if !topics.is_empty() => format!(" · {} Topic", topics.len()),
            _ => String::new(),
        };
        self.set_view_meta(
            id,
            &format!("时段{scope} · {duration:.3}s"),
            "绝对时间范围内的消息",
        );
        Ok(id)
    }

    pub fn open_time_window(
        &mut self,
        doc: DocId,
        start: i64,
        end: i64,
        node: Option<&str>,
    ) -> Result<ViewId, String> {
        let root = self.host_root(doc).ok_or("没有可以挂时间窗的视图")?;
        self.derive_range(root, start, end, &[], crate::McapClock::LogTime, node)
    }

    /// Ignore closed files, unavailable placeholders and synthetic histories.
    pub fn all_files_root(&mut self) -> Result<ViewId, String> {
        let ids: Vec<_> = self
            .roots
            .iter()
            .flat_map(|&r| self.view_docs(r))
            .filter(|&d| self.doc(d).is_some_and(|d| !d.missing && !d.ephemeral))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if let [doc] = ids.as_slice() {
            return self
                .doc_root(*doc)
                .or_else(|| self.create_doc_view(*doc))
                .ok_or_else(|| "没有可用的文件".into());
        }
        if let Some(&root) = self.roots.iter().find(|&&r| {
            self.view(r)
                .is_some_and(|v| v.query.is_empty() && matches!(&v.base,Base::Merged(d) if d==&ids))
        }) {
            return Ok(root);
        }
        self.create_merged_view(&ids, "时间关联 · 全部文件")
    }

    fn doc_root(&self, doc: DocId) -> Option<ViewId> {
        self.roots.iter().copied().find(|root| {
            matches!(self.view(*root).map(|view| &view.base), Some(Base::Doc(id)) if *id == doc)
        })
    }

    fn host_root(&self, doc: DocId) -> Option<ViewId> {
        self.doc_root(doc).or_else(|| {
            self.roots.iter().copied().find(|root| {
                matches!(self.view(*root).map(|view| &view.base), Some(Base::Merged(docs)) if docs.contains(&doc))
            })
        })
    }

    fn append_mcap_file(&mut self, doc_id: DocId) -> io::Result<Option<ReloadReport>> {
        let Some(doc) = self.docs.get(doc_id as usize) else {
            return Ok(None);
        };
        let Some(stored) = doc.bag().map(|bag| bag.stored_len()) else {
            return Ok(None);
        };
        let path = doc.path.clone();
        let lines_now = doc.len();
        let file = std::fs::File::open(&path)?;
        let len = file.metadata()?.len();
        if len < stored {
            return Ok(None);
        }
        if len == stored {
            return Ok(Some(ReloadReport {
                lines: lines_now,
                dropped_bookmarks: 0,
            }));
        }
        self.docs[doc_id as usize].extend_mcap(file, len);
        self.docs[doc_id as usize].missing = false;
        let lines = self.docs[doc_id as usize].len();
        let dropped_bookmarks = match std::sync::Arc::make_mut(&mut self.bookmarks).get_mut(&doc_id)
        {
            Some(set) => {
                let before = set.len();
                set.truncate_rows(lines);
                before - set.len()
            }
            None => 0,
        };
        self.rebuild_doc(doc_id);
        self.rebuild_mcap_series();
        self.touch();
        Ok(Some(ReloadReport {
            lines,
            dropped_bookmarks,
        }))
    }

    pub fn create_merged_view(
        &mut self,
        docs: &[DocId],
        title: impl Into<String>,
    ) -> Result<ViewId, String> {
        self.search_view(docs, title, "")
    }
    pub fn search_view(
        &mut self,
        docs: &[DocId],
        title: impl Into<String>,
        query: &str,
    ) -> Result<ViewId, String> {
        let filters = parse_query(query)?;
        if docs.is_empty() {
            return Err("没有选择要合并的日志文件".to_string());
        }
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for id in docs {
            if self.doc(*id).is_none() {
                return Err(format!("文档 {id} 不存在"));
            }
            if seen.insert(*id) {
                ordered.push(*id);
            }
        }
        let base = Base::Merged(ordered.clone());
        let rows = self.compute_rows(&base, &filters);
        let title = title.into();
        let title = if title.is_empty() {
            format!("合并 · {} 个文件", ordered.len())
        } else {
            title
        };
        let id = self.next_view;
        let node = ViewNode {
            id,
            title,
            note: String::new(),
            query: query.into(),
            base,
            filters,
            rows,
            parent: None,
            children: Vec::new(),
            pinned: false,
        };
        self.push_view(node);
        self.roots.push(id);
        self.touch();
        Ok(id)
    }

    pub fn fork_view(&mut self, parent: ViewId, query: &str) -> Result<ViewId, String> {
        let parent_node = self
            .view(parent)
            .ok_or_else(|| "父视图不存在".to_string())?;
        let filters = parse_query(query)?;
        let base = Base::View(parent);
        let rows = self.compute_rows(&base, &filters);
        let trimmed = query.trim();
        let title = if trimmed.is_empty() {
            format!("{} · 全部", parent_node.title)
        } else {
            truncate(trimmed, 22)
        };
        let id = self.next_view;
        let node = ViewNode {
            id,
            title,
            note: String::new(),
            query: trimmed.to_string(),
            base,
            filters,
            rows,
            parent: Some(parent),
            children: Vec::new(),
            pinned: false,
        };
        self.push_view(node);
        if let Some(parent_node) = self.views[parent as usize].as_mut() {
            parent_node.children.push(id);
        }
        self.touch();
        Ok(id)
    }

    /// Opens the complement of `query`.
    ///
    /// When `query` is the view's own filter, the new tab is a sibling under
    /// the parent, so it can show the rows this view excluded. A filtered root
    /// keeps the same document base, because a child of that root would only
    /// see rows the root already kept.
    pub fn fork_inverted(&mut self, current: ViewId, query: &str) -> Result<ViewId, String> {
        let inverted = invert_query(query)?;
        let node = self.view(current).ok_or_else(|| "视图不存在".to_string())?;
        let same = node.query.trim() == query.trim();
        if !same {
            return self.fork_view(current, &inverted);
        }
        if let Some(parent) = node.parent {
            return self.fork_view(parent, &inverted);
        }
        self.fork_on_same_base(current, &inverted)
    }

    fn fork_on_same_base(&mut self, current: ViewId, query: &str) -> Result<ViewId, String> {
        let base = self
            .view(current)
            .ok_or_else(|| "视图不存在".to_string())?
            .base
            .clone();
        if let Base::View(parent) = base {
            return self.fork_view(parent, query);
        }
        let filters = parse_query(query)?;
        let rows = self.compute_rows(&base, &filters);
        let trimmed = query.trim();
        let title = if trimmed.is_empty() {
            "全部".to_string()
        } else {
            truncate(trimmed, 22)
        };
        let id = self.next_view;
        let node = ViewNode {
            id,
            title,
            note: String::new(),
            query: trimmed.to_string(),
            base,
            filters,
            rows,
            parent: Some(current),
            children: Vec::new(),
            pinned: false,
        };
        self.push_view(node);
        if let Some(parent_node) = self.views[current as usize].as_mut() {
            parent_node.children.push(id);
        }
        self.touch();
        Ok(id)
    }

    pub fn update_view(&mut self, id: ViewId, query: &str) -> Result<(), String> {
        let current = self.view(id).ok_or_else(|| "视图不存在".to_string())?;
        let filters = parse_query(query)?;
        let auto_title = current.parent.is_some()
            && (current.title == self.default_view_title(current)
                || current.title == truncate(&current.query, 22));
        {
            let node = self.views[id as usize].as_mut().unwrap();
            node.query = query.trim().to_string();
            node.filters = filters;
        }
        if auto_title {
            let title = self.default_view_title(self.view(id).unwrap());
            self.views[id as usize].as_mut().unwrap().title = title;
        }
        self.recompute_subtree(id);
        self.touch();
        Ok(())
    }

    /// Renames a view and replaces its note. An empty title restores the
    /// automatic name derived from the base and query.
    pub fn set_view_meta(&mut self, id: ViewId, title: &str, note: &str) -> bool {
        let Some(node) = self.view(id) else {
            return false;
        };
        let title = if title.trim().is_empty() {
            self.default_view_title(node)
        } else {
            title.trim().to_string()
        };
        let note = note.trim().to_string();
        let Some(node) = self.views[id as usize].as_mut() else {
            return false;
        };
        node.title = title;
        node.note = note;
        self.touch();
        true
    }

    fn default_view_title(&self, node: &ViewNode) -> String {
        if !node.query.is_empty() {
            return node.query.clone();
        }
        match &node.base {
            Base::Doc(doc) => self
                .doc(*doc)
                .map(|doc| doc.short_name())
                .unwrap_or_else(|| "文档".to_string()),
            Base::Merged(docs) => format!("合并 · {} 个文件", docs.len()),
            Base::View(parent) => self
                .view(*parent)
                .map(|parent_node| format!("{} · 全部", parent_node.title))
                .unwrap_or_else(|| "全部".to_string()),
        }
    }

    /// Removes a filtered view but keeps its descendants: they are reparented
    /// to the removed view's parent and recomputed against the new base.
    /// Roots are rejected because their children would lose the document base.
    pub fn remove_view_level(&mut self, id: ViewId) -> bool {
        let Some(node) = self.view(id) else {
            return false;
        };
        let Some(parent) = node.parent else {
            return false;
        };
        let children = node.children.clone();
        let parent_title = self
            .view(parent)
            .map(|parent_node| parent_node.title.clone())
            .unwrap_or_default();
        let position = self.views[parent as usize]
            .as_ref()
            .and_then(|parent_node| parent_node.children.iter().position(|c| *c == id));
        let Some(position) = position else {
            return false;
        };
        if let Some(parent_node) = self.views[parent as usize].as_mut() {
            parent_node
                .children
                .splice(position..=position, children.iter().copied());
        }
        for child in &children {
            if let Some(child_node) = self.views[*child as usize].as_mut() {
                child_node.parent = Some(parent);
                if matches!(child_node.base, Base::View(old) if old == id) {
                    child_node.base = Base::View(parent);
                }
                if child_node.query.is_empty() {
                    child_node.title = format!("{parent_title} · 全部");
                }
            }
        }
        self.views[id as usize] = None;
        for child in &children {
            self.recompute_subtree(*child);
        }
        self.touch();
        true
    }

    pub fn remove_view(&mut self, id: ViewId) {
        let Some(node) = self.view(id) else { return };
        let parent = node.parent;

        let mut stack = vec![id];
        let mut removed = Vec::new();
        while let Some(current) = stack.pop() {
            if let Some(node) = self.view(current) {
                stack.extend(node.children.iter().copied());
            }
            removed.push(current);
        }

        if let Some(parent) = parent {
            if let Some(node) = self.views[parent as usize].as_mut() {
                node.children.retain(|child| *child != id);
            }
        } else {
            self.roots.retain(|root| *root != id);
        }
        let mut released = BTreeSet::new();
        for view in removed {
            self.row_epochs.remove(&view);
            self.appends.remove(&view);
            if let Some(node) = self.views[view as usize].take() {
                match node.base {
                    Base::Doc(doc) => {
                        released.insert(doc);
                    }
                    Base::Merged(ids) => released.extend(ids),
                    _ => {}
                }
            }
        }
        for node in self.views.iter().flatten() {
            match &node.base {
                Base::Doc(d) => {
                    released.remove(d);
                }
                Base::Merged(ids) => {
                    for d in ids {
                        released.remove(d);
                    }
                }
                _ => {}
            }
        }
        for d in released {
            if self.docs[d as usize].bag().is_some() {
                continue;
            }
            // Keep ID slots stable for other views, navigation and pending jobs.
            let mut slot = LogDoc::missing(d, std::path::PathBuf::new());
            slot.ephemeral = true;
            slot.retired = true;
            self.docs[d as usize] = slot;
            self.doc_epochs.remove(&d);
            std::sync::Arc::make_mut(&mut self.bookmarks).remove(&d);
            std::sync::Arc::make_mut(&mut self.notes).retain(|l, _| l.doc != d);
            self.rules
                .retain(|r| !matches!(r.scope,crate::RuleScope::Doc(id) if id==d));
        }
        self.touch();
    }

    /// Find positions in visible order. Stream root offsets and filtered
    /// positions directly, preserving the rank used for F3 and result clicks.
    pub fn find_rows(
        &self,
        view: ViewId,
        mut matches: impl FnMut(&str) -> bool,
        mut progress: impl FnMut(usize, usize) -> bool,
    ) -> crate::RowSet {
        let mut hits = crate::RowSet::default();
        let Some(node) = self.view(view) else {
            return hits;
        };
        let n = node.rows.len(&self.docs);
        let mut visit = |row: usize, line: &str| {
            if row.is_multiple_of(1024) && !progress(row, n) {
                return false;
            }
            if matches(line) {
                hits.push(row)
            }
            true
        };
        match &node.rows {
            Rows::Doc(d) => {
                let doc = &self.docs[*d as usize];
                if let Some(lines) = doc.direct_lines() {
                    for (i, line) in lines.enumerate() {
                        if !visit(i, line) {
                            break;
                        }
                    }
                } else {
                    for i in 0..n {
                        if !visit(i, &doc.line_text(i)) {
                            break;
                        }
                    }
                }
            }
            Rows::Bits(rows) => {
                for (i, pos) in rows.bits.positions(0).enumerate() {
                    if let Some(lr) = rows.source.get(pos) {
                        if !visit(i, &self.line_text(lr)) {
                            break;
                        }
                    }
                }
            }
            Rows::List(list) => {
                for (i, &lr) in list.iter().enumerate() {
                    if !visit(i, &self.line_text(lr)) {
                        break;
                    }
                }
            }
        }
        hits
    }

    pub fn visible_len(&self, view: ViewId) -> usize {
        self.view(view).map_or(0, |v| v.rows.len(&self.docs))
    }

    pub fn line_ref(&self, view: ViewId, idx: usize) -> Option<LineRef> {
        let node = self.view(view)?;
        (idx < node.rows.len(&self.docs)).then(|| node.rows.get(idx, &self.docs))
    }

    pub fn line_text(&self, lr: LineRef) -> crate::source::LineText<'_> {
        let doc = &self.docs[lr.doc as usize];
        doc.line_text(lr.line as usize)
    }

    /// Text of the whole event, one physical line per row.
    pub fn event_text(&self, lr: LineRef) -> String {
        let Some(doc) = self.doc(lr.doc) else {
            return String::new();
        };
        let (start, end) = doc.event_bounds(lr.line as usize);
        (start..end)
            .map(|line| doc.line_text(line).to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn event_len(&self, lr: LineRef) -> usize {
        self.doc(lr.doc)
            .map(|doc| {
                let (start, end) = doc.event_bounds(lr.line as usize);
                end.saturating_sub(start)
            })
            .unwrap_or(0)
    }

    pub fn line_time(&self, lr: LineRef) -> Option<i64> {
        self.doc(lr.doc).and_then(|d| d.time_at(lr.line as usize))
    }

    pub fn time_range(&self, view: ViewId) -> Option<(i64, i64)> {
        let node = self.view(view)?;
        let len = node.rows.len(&self.docs);
        if len == 0 {
            return None;
        }
        let first = node.rows.get(0, &self.docs);
        let last = node.rows.get(len - 1, &self.docs);
        Some((self.line_time(first)?, self.line_time(last)?))
    }

    fn normalize_marks(&mut self, doc: DocId) {
        let Some(lines) = std::sync::Arc::make_mut(&mut self.bookmarks).remove(&doc) else {
            return;
        };
        let mut normalized = crate::RowSet::default();
        for line in lines.iter().map(|i| i as u32) {
            let lr = LineRef { doc, line };
            let head = self.event_head(lr);
            normalized.insert(head.line);
            if lr != head {
                if let Some(note) = std::sync::Arc::make_mut(&mut self.notes).remove(&lr) {
                    std::sync::Arc::make_mut(&mut self.notes)
                        .entry(head)
                        .or_insert(note);
                }
            }
        }
        std::sync::Arc::make_mut(&mut self.bookmarks).insert(doc, normalized);
    }

    pub fn toggle_bookmark(&mut self, lr: LineRef) -> bool {
        let Some(doc) = self.docs.get(lr.doc as usize) else {
            return false;
        };
        if doc.is_empty() || lr.line as usize >= doc.len() {
            return false;
        }
        let head = self.event_head(lr);
        let set = std::sync::Arc::make_mut(&mut self.bookmarks)
            .entry(lr.doc)
            .or_default();
        let on = !set.insert(head.line);
        if on {
            set.remove(&head.line);
            std::sync::Arc::make_mut(&mut self.notes).remove(&head);
            if set.is_empty() {
                std::sync::Arc::make_mut(&mut self.bookmarks).remove(&lr.doc);
            }
        }
        self.recompute_bookmark_views();
        self.touch();
        !on
    }

    pub fn is_bookmarked(&self, lr: LineRef) -> bool {
        self.bookmarks
            .get(&lr.doc)
            .is_some_and(|set| set.contains(&self.event_head(lr).line))
    }

    pub fn bookmark_count(&self, doc: DocId) -> usize {
        self.bookmarks.get(&doc).map_or(0, |set| {
            if !self.doc(doc).is_some_and(LogDoc::has_continuations) {
                return set.len();
            }
            set.iter()
                .map(|line| {
                    self.event_len(LineRef {
                        doc,
                        line: line as u32,
                    })
                })
                .sum()
        })
    }

    pub fn bookmark_list(&self, doc: DocId) -> Vec<u32> {
        self.bookmarks
            .get(&doc)
            .map(|set| set.iter().map(|i| i as u32).collect())
            .unwrap_or_default()
    }

    pub fn event_head(&self, lr: LineRef) -> LineRef {
        self.doc(lr.doc).map_or(lr, |doc| {
            LineRef::new(lr.doc, doc.event_bounds(lr.line as usize).0)
        })
    }
    pub fn note(&self, lr: LineRef) -> Option<&crate::persist::BookmarkNote> {
        if self.notes.is_empty() {
            return None;
        }
        self.notes.get(&self.event_head(lr))
    }
    pub fn set_note(&mut self, lr: LineRef, note: crate::persist::BookmarkNote) {
        let lr = self.event_head(lr);
        if !self.is_bookmarked(lr) && !self.toggle_bookmark(lr) {
            return;
        }
        std::sync::Arc::make_mut(&mut self.notes).insert(lr, note);
        self.marks_rev = self.revision + 1;
        self.touch();
    }
    pub fn mark_many(&mut self, view: ViewId, rows: &[usize]) -> usize {
        self.mark_iter(view, rows.iter().copied())
    }
    pub fn mark_iter(&mut self, view: ViewId, rows: impl IntoIterator<Item = usize>) -> usize {
        let mut count = 0;
        for i in rows {
            let Some(lr) = self.line_ref(view, i) else {
                continue;
            };
            let head = self.event_head(lr);
            if Arc::make_mut(&mut self.bookmarks)
                .entry(lr.doc)
                .or_default()
                .insert(head.line)
            {
                count += 1
            }
        }
        if count > 0 {
            self.recompute_bookmark_views();
            self.touch();
        }
        count
    }

    pub fn bookmarked_rows(&self, view: ViewId) -> Vec<usize> {
        self.bookmarked_positions(view).iter().collect()
    }
    pub fn bookmarked_positions(&self, view: ViewId) -> crate::RowSet {
        let Some(node) = self.view(view) else {
            return crate::RowSet::default();
        };
        if self.bookmarks.is_empty() {
            return crate::RowSet::default();
        }
        if let Rows::Bits(BitRows {
            source: BitsSource::Doc(doc),
            ref bits,
        }) = node.rows
        {
            return self
                .bookmarks
                .get(&doc)
                .into_iter()
                .flat_map(|s| s.iter())
                .filter(|&row| bits.get(row))
                .map(|row| bits.count_before(row))
                .collect();
        }
        if let Rows::Doc(doc) = node.rows {
            let mut rows = self.bookmarks.get(&doc).cloned().unwrap_or_default();
            rows.truncate_rows(self.docs[doc as usize].len());
            return rows;
        }
        let mut rows = crate::RowSet::default();
        for idx in 0..node.rows.len(&self.docs) {
            let lr = node.rows.get(idx, &self.docs);
            if self
                .bookmarks
                .get(&lr.doc)
                .is_some_and(|set| set.contains(&lr.line))
            {
                rows.push(idx);
            }
        }
        rows
    }

    pub fn row_index_of(&self, view: ViewId, lr: LineRef) -> Option<usize> {
        let node = self.view(view)?;
        let len = node.rows.len(&self.docs);
        match &node.rows {
            Rows::Doc(doc) if *doc == lr.doc => {
                let idx = lr.line as usize;
                (idx < len).then_some(idx)
            }
            Rows::Doc(_) => None,
            Rows::List(list) => list.iter().position(|r| *r == lr),
            Rows::Bits(rows) => match &rows.source {
                BitsSource::Doc(d) if *d == lr.doc && rows.bits.get(lr.line as usize) => {
                    Some(rows.bits.count_before(lr.line as usize))
                }
                BitsSource::Doc(_) => None,
                _ => (0..len).find(|idx| rows.get(*idx) == Some(lr)),
            },
        }
    }

    pub fn add_rule(&mut self, mut rule: HighlightRule) -> u64 {
        self.next_rule += 1;
        rule.id = self.next_rule;
        let id = rule.id;
        self.rules.push(rule);
        self.rules_changed();
        id
    }

    pub fn remove_rule(&mut self, id: u64) {
        self.rules.retain(|rule| rule.id != id);
        self.rules_changed();
    }
    pub fn set_rule_enabled(&mut self, id: u64, on: bool) {
        if let Some(r) = self.rules.iter_mut().find(|r| r.id == id) {
            r.disabled = !on;
            self.rules_changed();
        }
    }
    pub fn replace_rules(&mut self, mut rules: Vec<HighlightRule>) {
        for rule in &mut rules {
            self.next_rule += 1;
            rule.id = self.next_rule;
        }
        self.rules = rules;
        self.rules_changed();
    }
    fn rules_changed(&mut self) {
        self.rules_rev = self.revision + 1;
        let ids: Vec<_> = self
            .views
            .iter()
            .flatten()
            .filter(|v| v.filters.uses_highlights())
            .map(|v| v.id)
            .collect();
        for id in ids {
            self.recompute_subtree(id);
        }
        self.touch();
    }

    pub fn rules(&self) -> &[HighlightRule] {
        &self.rules
    }

    pub fn rules_for<'a>(&'a self, lr: LineRef) -> impl Iterator<Item = &'a HighlightRule> + 'a {
        let plugin_id = self.plugin_id_of(lr.doc);
        self.rules
            .iter()
            .filter(move |rule| !rule.disabled && rule.applies_to(lr.doc, plugin_id))
    }

    pub fn plugin_row_style(&self, lr: LineRef) -> RowStyle {
        let Some(doc) = self.doc(lr.doc) else {
            return RowStyle::default();
        };
        let plugin = self.plugins.by_id(&doc.plugin_id);
        plugin.row_style(&doc.line_text(lr.line as usize))
    }

    fn push_view(&mut self, node: ViewNode) {
        debug_assert_eq!(node.id as usize, self.views.len());
        self.views.push(Some(node));
        self.next_view = self.views.len() as ViewId;
    }

    fn recompute_subtree(&mut self, id: ViewId) {
        let Some(node) = self.view(id) else { return };
        let base = node.base.clone();
        let filters = node.filters.clone();
        let children = node.children.clone();
        let rows = self.compute_rows(&base, &filters);
        self.appends.remove(&id);
        self.row_epochs.insert(id, self.revision + 1);
        if let Some(node) = self.views[id as usize].as_mut() {
            node.rows = rows;
        }
        for child in children {
            self.recompute_subtree(child);
        }
    }

    pub(crate) fn recompute_bookmark_views(&mut self) {
        self.marks_rev = self.revision + 1;
        let ids: Vec<ViewId> = self.views.iter().flatten().map(|view| view.id).collect();
        for id in ids {
            let Some(node) = self.view(id) else {
                continue;
            };
            if !node.filters.uses_bookmarks() {
                continue;
            }
            let parent_uses = node.parent.is_some_and(|parent| {
                self.view(parent)
                    .is_some_and(|parent| parent.filters.uses_bookmarks())
            });
            if !parent_uses {
                self.recompute_subtree(id);
            }
        }
    }

    fn plugin_table(&self) -> Vec<Arc<dyn LogPlugin>> {
        self.docs
            .iter()
            .map(|doc| self.plugins.by_id(&doc.plugin_id))
            .collect()
    }
}

// Built only for stateful predicates, shared by all candidates in a scan.
// The predecessor belongs to the entire stream even in a filtered child view.
#[derive(Default)]
struct Predecessors {
    lines: Vec<u32>,
    times: Vec<i64>,
}
impl Predecessors {
    fn build(b: &crate::mcap::McapBag, clock: crate::McapClock, ctl: Option<&ScanControl>) -> Self {
        let (times, _) = b.synchronized_times(clock, ctl);
        if ctl.is_some_and(ScanControl::cancelled) {
            return Self::default();
        }
        let mut order = Vec::new();
        if !times.is_empty() {
            order.extend(0..b.len() as u32);
            order.sort_unstable_by_key(|&i| (times[i as usize], i));
        }
        let mut last = std::collections::HashMap::new();
        let mut lines = vec![u32::MAX; b.len()];
        for j in 0..b.len() {
            if j % 1024 == 0 && ctl.is_some_and(ScanControl::cancelled) {
                return Self::default();
            }
            let i = order.get(j).map_or_else(|| b.log_line(j), |&i| i as usize);
            if b.payload_kind(i) != Some(crate::McapPayloadKind::Message) {
                continue;
            }
            let topic = b.topic(i);
            let node = match b.node(i) {
                "" | "-" => topic,
                n => n,
            };
            if let Some(old) = last.insert((node, topic), i as u32) {
                lines[i] = old;
            }
        }
        Self { lines, times }
    }
}
type PreviousCache =
    std::cell::RefCell<std::collections::HashMap<(DocId, crate::McapClock), Predecessors>>;
struct BagRow<'a> {
    previous: &'a PreviousCache,
    ctl: Option<&'a ScanControl>,
    id: DocId,
    doc: &'a LogDoc,
    line: usize,
}

impl IndexedLine for BagRow<'_> {
    fn attribute_test(&self, a: &crate::filter::Attribute) -> bool {
        let Some(b) = self.doc.bag() else {
            return false;
        };
        a.matches(b, self.line, || {
            let mut cache = self.previous.borrow_mut();
            let index = cache
                .entry((self.id, a.clock))
                .or_insert_with(|| Predecessors::build(b, a.clock, self.ctl));
            let prev = *index.lines.get(self.line)?;
            if prev == u32::MAX {
                return None;
            }
            let time = |i: usize| index.times.get(i).copied().unwrap_or_else(|| b.clock(i));
            Some((
                prev as usize,
                time(self.line).saturating_sub(time(prev as usize)),
            ))
        })
    }
    fn matches_attribute(&self, key: &str, json: &str) -> bool {
        self.doc
            .bag()
            .and_then(|b| b.selected_attributes(self.line, &[key]).ok())
            .and_then(|mut m| m.remove(key))
            .is_some_and(|v| {
                serde_json::from_str::<serde_json::Value>(json).is_ok_and(|expected| expected == v)
            })
    }
    fn severity(&self) -> Option<Severity> {
        self.doc.bag().map(|bag| bag.severity(self.line))
    }

    fn topic(&self) -> &str {
        self.doc.bag().map(|bag| bag.topic(self.line)).unwrap_or("")
    }

    fn node(&self) -> &str {
        self.doc.bag().map(|bag| bag.node(self.line)).unwrap_or("")
    }

    fn schema(&self) -> &str {
        self.doc
            .bag()
            .map(|bag| bag.schema_name(self.line))
            .unwrap_or("")
    }

    fn log_like(&self) -> bool {
        self.doc.bag().is_some_and(|bag| bag.log_like(self.line))
    }

    fn time(&self) -> i64 {
        self.doc.time_at(self.line).unwrap_or(0)
    }

    fn mcap_time(&self, clock: crate::McapClock) -> Option<i64> {
        let b = self.doc.bag()?;
        if clock == crate::McapClock::HeaderStamp {
            let t = b.header_ns(self.line);
            return Some(if t > 0 { t } else { b.clock(self.line) });
        }
        Some(b.clock_time(self.line, clock))
    }

    fn number(&self, key: &str) -> Option<f64> {
        self.doc.bag().and_then(|bag| bag.number(self.line, key))
    }
}

fn history_doc(id: DocId, marker: String, text: String) -> LogDoc {
    let mut doc = LogDoc::from_string(id, marker, text);
    doc.ephemeral = true;
    doc.unmapped = true;
    doc
}

fn apply_plugin(doc: &mut LogDoc, plugin: &dyn LogPlugin) {
    doc.plugin_id = plugin.id().to_string();
    if doc.bag().is_some() {
        return;
    }
    doc.index_times(plugin, |_, _| true);
}

fn split_series(key: &str) -> Option<(String, String, bool)> {
    let raw = key.ends_with("#raw");
    let key = key.strip_suffix("#raw").unwrap_or(key);
    let (topic, field) = key.split_once('#')?;
    if topic.is_empty() || field.is_empty() {
        return None;
    }
    Some((topic.to_string(), field.to_string(), raw))
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginRegistry;

    fn session() -> Session {
        Session::new(PluginRegistry::new(vec![]))
    }

    const LOG_A: &str = "\
2026-10-31 10:00:00.000 INFO boot node_a
2026-10-31 10:00:02.000 ERROR camera timeout
2026-10-31 10:00:04.000 INFO ready
";

    const LOG_B: &str = "\
2026-10-31 10:00:01.000 INFO boot node_b
2026-10-31 10:00:03.000 WARN battery low
2026-10-31 10:00:05.000 ERROR lidar lost
";

    #[test]
    fn merged_view_is_time_ordered() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let b = s.open_text("b.log", LOG_B);
        let view = s.create_merged_view(&[a, b], "merged").unwrap();
        let lines: Vec<String> = (0..s.visible_len(view))
            .map(|i| s.line_text(s.line_ref(view, i).unwrap()).to_string())
            .collect();
        assert_eq!(lines.len(), 6);
        assert!(lines[0].contains("10:00:00"));
        assert!(lines[1].contains("10:00:01"));
        assert!(lines[5].contains("10:00:05"));
    }

    #[test]
    fn all_open_files_range_keeps_nanoseconds_and_parent_filters() {
        let mut s = session();
        for path in ["a", "b"] {
            let d = s.open_text(path, if path == "a" { LOG_A } else { LOG_B });
            s.create_doc_view(d).unwrap();
        }
        s.open_text("closed", LOG_A);
        let root = s.all_files_root().unwrap();
        assert_eq!(s.visible_len(root), 6);
        assert_eq!(s.all_files_root().unwrap(), root);
        let t = crate::time::parse_instant("2026-10-31 10:00:02").unwrap();
        let clock = crate::McapClock::LogTime;
        let exact = s.derive_range(root, t, t + 1, &[], clock, None).unwrap();
        assert_eq!(s.visible_len(exact), 1);
        let sub = s
            .derive_range(exact, t - 1_000_000_000, t + 1, &[], clock, None)
            .unwrap();
        assert_eq!(s.visible_len(sub), 1);
        let all = s
            .derive_range(root, t - 1_000_000_000, t + 1, &[], clock, None)
            .unwrap();
        assert_eq!(s.visible_len(all), 2);
    }

    #[test]
    fn open_time_range_derives_reusable_absolute_window() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let start = crate::time::parse_instant("2026-10-31 10:00:01").unwrap();
        let end = crate::time::parse_instant("2026-10-31 10:00:04").unwrap();
        let clock = crate::mcap_analysis::McapClock::LogTime;
        let child = s.open_time_range(a, start, end, &[], clock).unwrap();
        assert_eq!(s.visible_len(child), 1);
        assert_eq!(s.view(child).unwrap().parent, Some(root));
        assert_eq!(s.open_time_range(a, start, end, &[], clock).unwrap(), child);
        assert!(s.open_time_range(a, end, start, &[], clock).is_err());
    }

    #[test]
    fn analysis_range_ignores_merged_root_and_creates_single_doc_root() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let b = s.open_text("b.log", LOG_B);
        let merged = s.create_merged_view(&[a, b], "merged").unwrap();
        let start = crate::time::parse_instant("2026-10-31 10:00:01").unwrap();
        let end = crate::time::parse_instant("2026-10-31 10:00:04").unwrap();
        let child = s
            .open_time_range(a, start, end, &[], crate::mcap_analysis::McapClock::LogTime)
            .unwrap();
        assert_eq!(s.view_docs(child), vec![a]);
        assert_eq!(s.visible_len(child), 1);
        let root = s.view(child).unwrap().parent.unwrap();
        assert_ne!(root, merged);
        assert!(s.roots().contains(&root));
        let b_child = s
            .open_time_range(b, start, end, &[], crate::mcap_analysis::McapClock::LogTime)
            .unwrap();
        assert_eq!(s.view_docs(b_child), vec![b]);
        assert_eq!(
            s.open_time_range(b, start, end, &[], crate::mcap_analysis::McapClock::LogTime)
                .unwrap(),
            b_child
        );
    }

    #[test]
    fn fork_filters_parent_rows() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let child = s.fork_view(root, "level>=error").unwrap();
        assert_eq!(s.visible_len(child), 1);
        assert_eq!(s.visible_len(root), 3);
        let child_rows = s.view(child).unwrap().rows.clone();
        assert!(matches!(child_rows, Rows::Bits(_)));
        let grandchild = s.fork_view(child, "camera").unwrap();
        assert_eq!(s.visible_len(grandchild), 1);
        let empty = s.fork_view(grandchild, "lidar").unwrap();
        assert_eq!(s.visible_len(empty), 0);
        assert_eq!(s.view_path(empty), vec![root, child, grandchild, empty]);
    }

    #[test]
    fn inverted_filter_shows_the_rows_the_child_excluded() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let child = s.fork_view(root, "level>=error").unwrap();
        let inverse = s.fork_inverted(child, "level>=error").unwrap();
        assert_eq!(s.view(inverse).unwrap().parent, Some(root));
        assert_eq!(s.visible_len(inverse), 2);
        assert!(s
            .line_text(s.line_ref(inverse, 0).unwrap())
            .contains("boot"));
        let from_root = s.fork_inverted(root, "level>=error").unwrap();
        assert_eq!(s.visible_len(from_root), 2);
    }

    #[test]
    fn bookmarks_are_stable_across_views() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let lr = s.line_ref(root, 1).unwrap();
        assert!(s.toggle_bookmark(lr));
        let child = s.fork_view(root, "level=error").unwrap();
        assert_eq!(s.visible_len(child), 1);
        assert!(s.is_bookmarked(s.line_ref(child, 0).unwrap()));
        assert_eq!(s.bookmarked_rows(child), vec![0]);
        assert_eq!(s.bookmark_count(a), 1);
    }

    #[test]
    fn reload_keeps_or_drops_bookmarks_by_mode() {
        use std::io::Write;
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "neolog-reload-{}-{}.log",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, "a\nb\nc\n").unwrap();
        let mut s = session();
        let doc = s.open_path(&path).unwrap();
        let view = s.create_doc_view(doc).unwrap();
        assert!(s.toggle_bookmark(s.line_ref(view, 1).unwrap()));

        // Windows refuses to truncate a mapped file, so tail-like growth is
        // simulated with a real append.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"d\n").unwrap();
        drop(file);
        let report = s.reload_doc(doc, ReloadMode::Append).unwrap();
        assert_eq!(report.lines, 4);
        assert_eq!(report.dropped_bookmarks, 0);
        assert_eq!(s.bookmark_count(doc), 1);

        // Rename-style rotation keeps the old mapping writable on Windows.
        let backup = path.with_extension("old");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::write(&path, "only one line\n").unwrap();
        let report = s.reload_doc(doc, ReloadMode::Rewrite).unwrap();
        assert_eq!(report.lines, 1);
        assert_eq!(report.dropped_bookmarks, 1);
        assert_eq!(s.bookmark_count(doc), 0);
        assert_eq!(s.visible_len(view), 1);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);
    }

    #[test]
    fn updating_a_filter_recomputes_descendants() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let child = s.fork_view(root, "level>=error").unwrap();
        let grandchild = s.fork_view(child, "camera").unwrap();
        assert_eq!(s.visible_len(grandchild), 1);
        s.update_view(child, "ready").unwrap();
        assert_eq!(s.visible_len(child), 1);
        assert_eq!(s.visible_len(grandchild), 0);
    }

    #[test]
    fn removing_view_removes_subtree() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let child = s.fork_view(root, "error").unwrap();
        s.remove_view(child);
        assert!(s.view(child).is_none());
        assert_eq!(s.view(root).unwrap().children.len(), 0);
        assert_eq!(s.roots().len(), 1);
    }

    #[test]
    fn view_title_and_note_can_be_edited_or_reset() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let child = s.fork_view(root, "level>=warn").unwrap();
        assert!(s.set_view_meta(child, " 告警与错误 ", " 排查 08:12 启动 "));
        assert_eq!(s.view(child).unwrap().title, "告警与错误");
        assert_eq!(s.view(child).unwrap().note, "排查 08:12 启动");

        assert!(s.set_view_meta(child, "   ", "  "));
        assert_eq!(s.view(child).unwrap().title, "level>=warn");
        assert_eq!(s.view(child).unwrap().note, "");

        assert!(s.set_view_meta(root, "", ""));
        assert_eq!(s.view(root).unwrap().title, "a.log");
        assert!(!s.set_view_meta(999, "x", "y"));
    }

    #[test]
    fn removing_a_filter_level_reparents_and_recomputes_children() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let root = s.create_doc_view(a).unwrap();
        let error_only = s.fork_view(root, "level=error").unwrap();
        let ready = s.fork_view(error_only, "ready").unwrap();
        let info = s.fork_view(ready, "info").unwrap();
        assert_eq!(s.visible_len(ready), 0);
        assert_eq!(s.visible_len(info), 0);

        assert!(s.remove_view_level(error_only));
        assert!(s.view(error_only).is_none());
        assert_eq!(s.view(ready).unwrap().parent, Some(root));
        assert_eq!(s.view(root).unwrap().children, vec![ready]);
        assert_eq!(s.view_path(info), vec![root, ready, info]);
        assert_eq!(s.visible_len(ready), 1);
        assert_eq!(s.visible_len(info), 1);

        assert!(!s.remove_view_level(root));
    }

    #[test]
    fn rules_respect_doc_scope() {
        let mut s = session();
        let a = s.open_text("a.log", LOG_A);
        let b = s.open_text("b.log", LOG_B);
        let rule = HighlightRule::plain(
            "timeout",
            crate::style::RuleScope::Doc(a),
            "timeout",
            true,
            crate::style::TextStyle::default(),
            Some(crate::style::Rgb::new(30, 30, 0)),
        );
        s.add_rule(rule);
        assert_eq!(s.rules_for(LineRef::new(a, 0)).count(), 1);
        assert_eq!(s.rules_for(LineRef::new(b, 0)).count(), 0);
    }

    const STACK: &str = "\
2026-10-31 10:00:00.000 INFO boot
2026-10-31 10:00:02.000 ERROR camera timeout
Traceback (most recent call last):
  File \"camera.py\", line 1
2026-10-31 10:00:04.000 INFO ready
";

    #[test]
    fn continuation_lines_stay_with_their_event() {
        let mut s = session();
        let doc = s.open_text("stack.log", STACK);
        let root = s.create_doc_view(doc).unwrap();
        assert_eq!(s.visible_len(root), 5);
        let hit = s.fork_view(root, "timeout").unwrap();
        assert_eq!(s.visible_len(hit), 3);
        let file_hit = s.fork_view(root, "File").unwrap();
        assert_eq!(s.visible_len(file_hit), 3);
        let around = s.fork_view(root, "timeout around:1").unwrap();
        assert_eq!(s.visible_len(around), 4);
        assert!(s.line_text(s.line_ref(around, 0).unwrap()).contains("boot"));

        let traceback = s.line_ref(root, 2).unwrap();
        assert!(s.toggle_bookmark(traceback));
        assert_eq!(s.bookmark_count(doc), 3);
        assert!(s.event_text(traceback).contains("Traceback"));
        let bookmarked = s.fork_view(root, "bm:").unwrap();
        assert_eq!(s.visible_len(bookmarked), 3);
        assert!(!s.toggle_bookmark(traceback));
        assert_eq!(s.bookmark_count(doc), 0);
        assert_eq!(s.visible_len(bookmarked), 0);

        let plain = s.open_text("plain.log", "no stamp\nstill none\n");
        let plain_view = s.create_doc_view(plain).unwrap();
        let one = s.fork_view(plain_view, "stamp").unwrap();
        assert_eq!(s.visible_len(one), 1);
    }

    #[test]
    fn correlation_view_is_a_time_ordered_timeline() {
        let mut s = session();
        let a = s.open_text(
            "a.log",
            "\
2026-10-31 10:00:00.000 INFO trace_id=abc-123 boot
2026-10-31 10:00:04.000 INFO other
",
        );
        let b = s.open_text(
            "b.log",
            "\
2026-10-31 10:00:01.000 ERROR trace_id=abc-123 camera timeout
Traceback (most recent call last):
  File \"camera.py\", line 1
2026-10-31 10:00:05.000 INFO trace_id=zzz done
",
        );
        let merged = s.create_merged_view(&[a, b], "abc-123").unwrap();
        s.update_view(merged, "id:abc-123").unwrap();
        assert_eq!(s.visible_len(merged), 4);
        let first = s.line_text(s.line_ref(merged, 0).unwrap());
        assert!(first.contains("boot"));
        assert!(s
            .line_text(s.line_ref(merged, 1).unwrap())
            .contains("timeout"));
        assert!(s
            .line_text(s.line_ref(merged, 2).unwrap())
            .contains("Traceback"));
    }
}
