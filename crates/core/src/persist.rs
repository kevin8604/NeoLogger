use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::matcher::Needle;
use crate::session::{Base, Session, ViewId};
use crate::source::{DocId, TextEncoding};
use crate::style::{HighlightRule, Matcher, Rgb, RuleScope, TextStyle};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BookmarkNote {
    pub label: String,
    pub group: String,
    pub color: Option<Rgb>,
}

pub const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub docs: Vec<DocSnapshot>,
    #[serde(default)]
    pub views: Vec<ViewSnapshot>,
    #[serde(default)]
    pub roots: Vec<ViewId>,
    #[serde(default)]
    pub bookmarks: Vec<DocBookmarks>,
    #[serde(default)]
    pub rules: Vec<RuleSnapshot>,
    /// App-owned cursor, restored by the UI layer.
    #[serde(default)]
    pub active: Vec<ViewId>,
    #[serde(default)]
    pub positions: Vec<ViewPosition>,
    #[serde(default)]
    pub leaves: Vec<(ViewId, ViewId)>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub anomaly_rules: serde_json::Value,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mcap_panels: std::collections::BTreeMap<std::path::PathBuf, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewPosition {
    pub view: ViewId,
    pub offset: f32,
    pub top: Option<(usize, i64)>,
    pub selected: Option<(PathBuf, u32, Option<i64>)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DocSnapshot {
    #[serde(default)]
    pub archive_member: Option<String>,
    pub path: PathBuf,
    pub plugin_id: String,
    pub day_base: i64,
    #[serde(default)]
    pub offset_ns: i64,
    #[serde(default)]
    pub zone_minutes: i32,
    #[serde(default)]
    pub encoding: String,
    #[serde(default)]
    pub missing: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreReport {
    pub missing: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DocBookmarks {
    #[serde(default)]
    pub notes: Vec<(u32, BookmarkNote)>,
    pub doc: DocId,
    pub lines: crate::RowSet,
    #[serde(default)]
    pub physical_order: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewSnapshot {
    #[serde(default)]
    pub pinned: bool,
    pub id: ViewId,
    pub title: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub query: String,
    pub base: BaseSnapshot,
    #[serde(default)]
    pub parent: Option<ViewId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum BaseSnapshot {
    Doc(DocId),
    Merged(Vec<DocId>),
    View(ViewId),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleSnapshot {
    #[serde(default)]
    pub disabled: bool,
    pub id: u64,
    pub label: String,
    pub scope: RuleScope,
    pub matcher: MatcherSnapshot,
    pub style: TextStyle,
    #[serde(default)]
    pub row_bg: Option<Rgb>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum MatcherSnapshot {
    Plain { text: String, case_sensitive: bool },
    Regex { pattern: String },
}

impl SessionSnapshot {
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|error| error.to_string())
    }

    pub fn from_json(text: &str) -> Result<Self, String> {
        let snapshot: SessionSnapshot =
            serde_json::from_str(text).map_err(|error| format!("会话文件格式错误: {error}"))?;
        if snapshot.version > VERSION {
            return Err(format!(
                "会话版本 {} 高于当前支持的 {VERSION}",
                snapshot.version
            ));
        }
        Ok(snapshot)
    }
}

impl Session {
    pub fn snapshot(&self) -> SessionSnapshot {
        let mut doc_map = vec![None; self.docs().len()];
        let mut docs = Vec::new();
        for (index, doc) in self.docs().iter().enumerate() {
            if doc.ephemeral {
                continue;
            }
            doc_map[index] = Some(docs.len() as u32);
            docs.push(DocSnapshot {
                archive_member: doc.archive_member.clone(),
                path: doc.path.clone(),
                plugin_id: doc.plugin_id.clone(),
                day_base: doc.day_base,
                offset_ns: doc.offset_ns,
                zone_minutes: doc.zone_minutes,
                encoding: doc.encoding.id().to_string(),
                missing: doc.missing,
            });
        }
        // A frozen root and its entire branch are session-local. MCAP history
        // children of real roots are still restored via their query.
        let keep = |v: crate::ViewId| {
            self.view_path(v)
                .first()
                .and_then(|id| self.view(*id))
                .is_some_and(|n| match &n.base {
                    Base::Doc(id) => self.doc(*id).is_some_and(|d| !d.ephemeral),
                    Base::Merged(ids) => ids
                        .iter()
                        .all(|&id| self.doc(id).is_some_and(|d| !d.ephemeral)),
                    _ => true,
                })
        };
        let map_doc = |id: crate::DocId| doc_map.get(id as usize).copied().flatten().unwrap_or(id);
        SessionSnapshot {
            version: VERSION,
            docs,
            views: self
                .ordered_tabs()
                .filter(|v| keep(v.id))
                .map(|view| ViewSnapshot {
                    pinned: view.pinned,
                    id: view.id,
                    title: view.title.clone(),
                    note: view.note.clone(),
                    query: view.query.clone(),
                    base: match &view.base {
                        Base::Doc(doc) if self.doc(*doc).is_some_and(|doc| doc.ephemeral) => {
                            BaseSnapshot::View(view.parent.unwrap_or(view.id))
                        }
                        Base::Doc(doc) => BaseSnapshot::Doc(map_doc(*doc)),
                        Base::Merged(ids) => {
                            BaseSnapshot::Merged(ids.iter().copied().map(map_doc).collect())
                        }
                        Base::View(parent) => BaseSnapshot::View(*parent),
                    },
                    parent: view.parent,
                })
                .collect(),
            roots: self
                .roots()
                .iter()
                .copied()
                .filter(|&id| keep(id))
                .collect(),
            bookmarks: self
                .doc_ids()
                .filter_map(|doc| {
                    let mapped = doc_map.get(doc as usize).copied().flatten()?;
                    let lines = self.bookmarks.get(&doc)?.clone();
                    if lines.is_empty() {
                        None
                    } else {
                        Some(DocBookmarks {
                            doc: mapped,
                            notes: self
                                .notes
                                .range(
                                    crate::LineRef::new(doc, 0)..=crate::LineRef {
                                        doc,
                                        line: u32::MAX,
                                    },
                                )
                                .filter(|(lr, _)| self.is_bookmarked(**lr))
                                .map(|(lr, n)| (lr.line, n.clone()))
                                .collect(),
                            lines,
                            physical_order: true,
                        })
                    }
                })
                .collect(),
            rules: self
                .rules()
                .iter()
                .filter_map(|rule| {
                    let mut value = RuleSnapshot::from(rule);
                    if let RuleScope::Doc(id) = value.scope {
                        value.scope = RuleScope::Doc(doc_map.get(id as usize).copied().flatten()?);
                    }
                    Some(value)
                })
                .collect(),
            active: Vec::new(),
            positions: Vec::new(),
            leaves: Vec::new(),
            anomaly_rules: Default::default(),
            mcap_panels: Default::default(),
        }
    }

    /// Replaces the session with the snapshot. A missing file becomes an
    /// unavailable document and the rest of the views are kept. Only a broken
    /// snapshot returns an error.
    pub fn restore(&mut self, snapshot: &SessionSnapshot) -> Result<RestoreReport, String> {
        let mut fresh = Session::new(self.plugins().clone());
        let missing = fresh.restore_docs(snapshot)?;
        fresh.restore_rules(snapshot)?;
        fresh.restore_views(snapshot)?;
        fresh.restore_bookmarks(snapshot);
        fresh.recompute_bookmark_views();
        fresh.rebuild_mcap_series();
        *self = fresh;
        Ok(RestoreReport { missing })
    }

    fn restore_docs(&mut self, snapshot: &SessionSnapshot) -> Result<usize, String> {
        let mut missing = 0usize;
        for saved in &snapshot.docs {
            let encoding = TextEncoding::parse(&saved.encoding);
            let id = self.docs.len() as DocId;
            match crate::LogDoc::open_member(
                id,
                &saved.path,
                saved.archive_member.as_deref(),
                encoding,
                &mut |_, _| true,
            ) {
                Ok(mut doc) => {
                    doc.day_base = saved.day_base;
                    doc.offset_ns = saved.offset_ns;
                    doc.zone_minutes = saved.zone_minutes.clamp(-840, 840);
                    if let Some(plugin) = self
                        .plugins
                        .all()
                        .find(|p| p.id() == saved.plugin_id && doc.bag().is_none())
                        .cloned()
                    {
                        doc.index_times(plugin.as_ref(), |_, _| true);
                    } else {
                        Self::prepare_document(&mut doc, &self.plugins, |_, _| true);
                    }
                    self.attach_prepared(doc);
                }
                Err(_) => {
                    self.push_unavailable(&saved.path, &saved.plugin_id, saved.day_base, encoding);
                    self.docs[id as usize].archive_member = saved.archive_member.clone();
                    self.docs[id as usize].offset_ns = saved.offset_ns;
                    self.docs[id as usize].zone_minutes = saved.zone_minutes.clamp(-840, 840);
                    missing += 1;
                }
            }
        }
        Ok(missing)
    }

    fn restore_views(&mut self, snapshot: &SessionSnapshot) -> Result<(), String> {
        let mut views = snapshot.views.clone();
        views.sort_by_key(|view| view.id);
        let max_id = views.iter().map(|view| view.id).max().unwrap_or(0);
        if max_id > 100_000 {
            return Err("会话中的视图编号异常".to_string());
        }
        self.views.resize_with(max_id as usize + 1, || None);

        for view in &views {
            if self.view(view.id).is_some()
                || view
                    .parent
                    .is_some_and(|p| p >= view.id || self.view(p).is_none())
            {
                return Err(format!("视图 {} 的层级无效", view.id));
            }
            let base = match &view.base {
                BaseSnapshot::Doc(doc) => {
                    if self.doc(*doc).is_none() {
                        return Err(format!("视图 {} 引用了不存在的文档 {doc}", view.id));
                    }
                    Base::Doc(*doc)
                }
                BaseSnapshot::Merged(docs) => {
                    if docs.iter().any(|doc| self.doc(*doc).is_none()) {
                        return Err(format!("合并视图 {} 引用了不存在的文档", view.id));
                    }
                    Base::Merged(docs.clone())
                }
                BaseSnapshot::View(parent) => {
                    if *parent >= view.id || self.view(*parent).is_none() {
                        return Err(format!("视图 {} 的父视图不存在", view.id));
                    }
                    Base::View(*parent)
                }
            };
            let filters = crate::filter::parse_query(&view.query)
                .map_err(|error| format!("视图 {} 的过滤条件无效: {error}", view.id))?;
            let rows = self.compute_rows(&base, &filters);
            let node = crate::session::ViewNode {
                pinned: view.pinned,
                id: view.id,
                title: view.title.clone(),
                note: view.note.clone(),
                query: view.query.clone(),
                base,
                filters,
                rows,
                parent: view.parent,
                children: Vec::new(),
            };
            self.views[view.id as usize] = Some(node);
        }

        for view in &snapshot.views {
            if let Some(parent) = view.parent {
                if let Some(node) = self.views.get_mut(parent as usize).and_then(Option::as_mut) {
                    node.children.push(view.id);
                }
            }
        }

        let mut roots: Vec<ViewId> = snapshot
            .roots
            .iter()
            .copied()
            .filter(|id| self.view(*id).is_some_and(|view| view.parent.is_none()))
            .collect();
        if roots.is_empty() {
            roots = views
                .iter()
                .filter(|view| view.parent.is_none() && self.view(view.id).is_some())
                .map(|view| view.id)
                .collect();
        }
        self.roots = roots;
        self.next_view = self.views.len() as ViewId;
        Ok(())
    }

    fn restore_bookmarks(&mut self, snapshot: &SessionSnapshot) {
        for entry in &snapshot.bookmarks {
            let Some(doc) = self.doc(entry.doc) else {
                continue;
            };
            let length = doc.len();
            let doc_missing = doc.missing;
            let legacy = if !entry.physical_order && !doc_missing {
                doc.bag().map(|bag| bag.legacy_order())
            } else {
                None
            };
            let mut set = crate::RowSet::default();
            for (line, note) in &entry.notes {
                if (*line as usize) < length || doc_missing {
                    std::sync::Arc::make_mut(&mut self.notes).insert(
                        crate::LineRef {
                            doc: entry.doc,
                            line: *line,
                        },
                        note.clone(),
                    );
                }
            }
            for line in entry.lines.iter().map(|i| i as u32) {
                if (line as usize) < length || doc_missing {
                    let line = legacy.as_ref().map_or(line, |order| order[line as usize]);
                    set.insert(if doc_missing {
                        line
                    } else {
                        self.event_head(crate::LineRef {
                            doc: entry.doc,
                            line,
                        })
                        .line
                    });
                }
            }
            std::sync::Arc::make_mut(&mut self.bookmarks).insert(entry.doc, set);
        }
    }

    fn restore_rules(&mut self, snapshot: &SessionSnapshot) -> Result<(), String> {
        for saved in &snapshot.rules {
            self.rules.push(saved.to_rule()?);
            self.next_rule = self.next_rule.max(saved.id);
        }
        Ok(())
    }
}

impl From<&HighlightRule> for RuleSnapshot {
    fn from(rule: &HighlightRule) -> Self {
        Self {
            id: rule.id,
            label: rule.label.clone(),
            scope: rule.scope.clone(),
            matcher: MatcherSnapshot::from(&rule.matcher),
            style: rule.style,
            row_bg: rule.row_bg,
            disabled: rule.disabled,
        }
    }
}
impl RuleSnapshot {
    pub fn to_rule(&self) -> Result<HighlightRule, String> {
        let matcher = match &self.matcher {
            MatcherSnapshot::Plain {
                text,
                case_sensitive,
            } => Matcher::Plain(Needle::new(text.clone(), *case_sensitive)),
            MatcherSnapshot::Regex { pattern } => Matcher::Regex(
                regex::RegexBuilder::new(pattern)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("规则 {} 的正则无效: {e}", self.id))?,
            ),
        };
        Ok(HighlightRule {
            id: self.id,
            label: self.label.clone(),
            scope: self.scope.clone(),
            matcher,
            style: self.style,
            row_bg: self.row_bg,
            disabled: self.disabled,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::plugin::PluginRegistry;

    const LOG_A: &str = "\
2026-10-31 10:00:00.000 INFO boot
2026-10-31 10:00:02.000 ERROR camera timeout
2026-10-31 10:00:04.000 INFO ready
";
    const LOG_B: &str = "\
2026-10-31 10:00:01.000 WARN battery low
2026-10-31 10:00:03.000 ERROR lidar lost
";

    fn temp_file(name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("neolog-persist-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn registry() -> PluginRegistry {
        PluginRegistry::new(vec![])
    }

    #[test]
    fn roundtrip_keeps_views_bookmarks_and_rules() {
        let a = temp_file("a.log", LOG_A);
        let b = temp_file("b.log", LOG_B);
        let mut session = Session::new(registry());
        let da = session.open_path(&a).unwrap();
        let db = session.open_path(&b).unwrap();
        let doc_view = session.create_doc_view(da).unwrap();
        let merged = session.create_merged_view(&[da, db], "merged").unwrap();
        let child = session.fork_view(merged, "level>=warn").unwrap();
        assert!(session.set_view_meta(child, "告警与错误", "排查 08:12 启动"));
        let lr = session.line_ref(doc_view, 1).unwrap();
        let note = BookmarkNote {
            label: "camera timeout".into(),
            group: "startup".into(),
            color: Some(Rgb(123, 45, 67)),
        };
        session.set_note(lr, note.clone());
        let rid = session.add_rule(HighlightRule::plain(
            "camera",
            RuleScope::Doc(da),
            "camera",
            false,
            TextStyle::default(),
            Some(Rgb(60, 40, 0)),
        ));

        let highlights = session.fork_view(doc_view, "hl:").unwrap();
        let hits = session.visible_len(highlights);
        assert!(hits > 0);
        session.set_rule_enabled(rid, false);
        assert_eq!(session.visible_len(highlights), 0);
        let json = session.snapshot().to_json().unwrap();
        let snapshot = SessionSnapshot::from_json(&json).unwrap();
        let mut restored = Session::new(registry());
        restored.restore(&snapshot).unwrap();

        assert_eq!(restored.roots(), &[doc_view, merged]);
        assert_eq!(restored.visible_len(doc_view), 3);
        assert_eq!(restored.visible_len(merged), 5);
        assert_eq!(restored.visible_len(child), 3);
        assert_eq!(restored.view_path(child), vec![merged, child]);
        assert_eq!(restored.view(child).unwrap().title, "告警与错误");
        assert_eq!(restored.view(child).unwrap().note, "排查 08:12 启动");
        assert!(restored.is_bookmarked(lr));
        assert_eq!(restored.note(lr), Some(&note));
        assert!(restored.rules()[0].disabled);
        assert_eq!(restored.visible_len(highlights), 0);
        restored.set_rule_enabled(rid, true);
        assert_eq!(restored.visible_len(highlights), hits);
        assert_eq!(restored.bookmarked_rows(doc_view), vec![1]);
        assert_eq!(restored.rules().len(), 1);
        assert_eq!(restored.rules()[0].scope, RuleScope::Doc(da));
        assert!(restored.rules()[0].is_match("camera timeout"));

        let _ = fs::remove_file(&a);
        let _ = fs::remove_file(&b);
    }

    #[test]
    fn tab_order_and_pinning_survive_a_roundtrip_without_copying_files() {
        let path = temp_file("tabs.log", LOG_A);
        let mut s = Session::new(registry());
        let doc = s.open_path(&path).unwrap();
        let root = s.create_doc_view(doc).unwrap();
        let error = s.fork_view(root, "ERROR").unwrap();
        let info = s.fork_view(root, "INFO").unwrap();
        let leaf = s.fork_view(error, "camera").unwrap();
        let copy = s.duplicate_view(error).unwrap();
        assert!(s.view(copy).unwrap().children.is_empty());
        assert_eq!(s.visible_len(copy), 1);
        assert!(
            matches!((&s.view(error).unwrap().rows,&s.view(copy).unwrap().rows),
            (crate::Rows::Bits(a),crate::Rows::Bits(b)) if std::sync::Arc::ptr_eq(&a.bits,&b.bits))
        );
        s.update_view(copy, "INFO").unwrap();
        assert_eq!(s.visible_len(copy), 2);
        assert_eq!(s.visible_len(error), 1);
        assert_eq!(s.visible_len(leaf), 1);
        let rows = s.rows_rev(error);
        assert!(s.pin_view(leaf, true));
        assert!(s.branch_pinned(root));
        assert!(s.pin_view(info, true));
        assert!(!s.move_tab(info, copy));
        assert!(!s.move_tab(leaf, info));
        assert!(s.move_tab(copy, error));
        assert_eq!(s.rows_rev(error), rows);
        assert_eq!(s.siblings(error), [info, copy, error]);
        let file_copy = s.duplicate_view(root).unwrap();
        assert!(s.move_tab(file_copy, root));
        assert_eq!(s.roots(), [file_copy, root]);
        let snapshot = SessionSnapshot::from_json(&s.snapshot().to_json().unwrap()).unwrap();
        assert_eq!(snapshot.docs.len(), 1);
        let mut restored = Session::new(registry());
        restored.restore(&snapshot).unwrap();
        assert_eq!(restored.roots(), [file_copy, root]);
        assert_eq!(restored.siblings(copy), [info, copy, error]);
        assert!(restored.view(info).unwrap().pinned);
        assert_eq!(restored.view_path(leaf), [root, error, leaf]);
        assert!(restored.pin_view(info, false));
        assert!(restored.move_tab(info, error));
        assert_eq!(restored.siblings(info), [copy, error, info]);
        restored.remove_view(file_copy);
        assert!(restored.doc(doc).is_some());
        assert_eq!(restored.visible_len(leaf), 1);
        drop(s);
        drop(restored);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_file_keeps_the_rest_of_the_session() {
        let a = temp_file("kept.log", LOG_A);
        let mut session = Session::new(registry());
        let snapshot = SessionSnapshot {
            version: VERSION,
            docs: vec![
                DocSnapshot {
                    archive_member: None,
                    path: a.clone(),
                    plugin_id: "plain".to_string(),
                    day_base: 0,
                    offset_ns: 0,
                    zone_minutes: 0,
                    encoding: "utf-8".to_string(),
                    missing: false,
                },
                DocSnapshot {
                    archive_member: None,
                    path: PathBuf::from("definitely-missing-neolog.log"),
                    plugin_id: "plain".to_string(),
                    day_base: 0,
                    offset_ns: 0,
                    zone_minutes: 0,
                    encoding: String::new(),
                    missing: false,
                },
            ],
            views: vec![ViewSnapshot {
                pinned: false,
                id: 0,
                title: "kept.log".to_string(),
                note: String::new(),
                query: String::new(),
                base: BaseSnapshot::Doc(0),
                parent: None,
            }],
            roots: vec![0],
            ..Default::default()
        };
        let report = session.restore(&snapshot).unwrap();
        assert_eq!(report.missing, 1);
        assert_eq!(session.docs().len(), 2);
        assert!(!session.docs()[0].missing);
        assert!(session.docs()[1].missing);
        assert_eq!(session.visible_len(0), 3);
        let _ = fs::remove_file(&a);
    }

    #[test]
    fn missing_file_keeps_an_unavailable_document() {
        let mut session = Session::new(registry());
        let snapshot = SessionSnapshot {
            version: VERSION,
            docs: vec![DocSnapshot {
                archive_member: None,
                path: PathBuf::from("definitely-missing-neolog.log"),
                plugin_id: "plain".to_string(),
                day_base: 0,
                offset_ns: 0,
                zone_minutes: 0,
                encoding: String::new(),
                missing: false,
            }],
            ..Default::default()
        };
        let report = session.restore(&snapshot).unwrap();
        assert_eq!(report.missing, 1);
        assert!(session.docs()[0].missing);
        assert_eq!(session.docs().len(), 1);
    }

    #[test]
    fn rejects_newer_versions() {
        let json = r#"{"version":999}"#;
        assert!(SessionSnapshot::from_json(json).is_err());
    }
}

impl From<&Matcher> for MatcherSnapshot {
    fn from(matcher: &Matcher) -> Self {
        match matcher {
            Matcher::Plain(needle) => MatcherSnapshot::Plain {
                text: needle.raw().to_string(),
                case_sensitive: needle.case_sensitive(),
            },
            Matcher::Regex(regex) => MatcherSnapshot::Regex {
                pattern: regex.as_str().to_string(),
            },
        }
    }
}
