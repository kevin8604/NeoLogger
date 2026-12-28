use crate::theme;
use eframe::egui::{self, pos2, vec2, Rect, Ui};
use neolog_core::{matcher::SearchMatcher, BitsSource, LineRef, Rows, Session, Severity, ViewId};
use std::collections::{BTreeSet, HashMap};

#[derive(Default, Clone)]
pub struct ContextRows {
    windows: HashMap<ViewId, HashMap<LineRef, (usize, usize)>>,
    key: Option<(ViewId, u64)>,
    // Insertion position in filtered rows, then physical line. No text copies.
    extra: Vec<(usize, LineRef)>,
    pub generation: u64,
    pub filtered: bool,
}
impl ContextRows {
    pub fn request(&mut self, v: ViewId, line: LineRef, before: usize, after: usize) {
        let windows = self.windows.entry(v).or_default();
        if (before == 0 && after == 0) || windows.get(&line) == Some(&(before, after)) {
            windows.remove(&line);
        } else {
            windows.insert(line, (before, after));
        }
        self.key = None;
    }
    pub fn clear(&mut self, v: ViewId) {
        self.windows.remove(&v);
        self.key = None;
    }
    pub fn expanded(&self, v: ViewId, line: LineRef) -> bool {
        self.windows.get(&v).is_some_and(|w| w.contains_key(&line))
    }
    pub fn invalidate(&mut self, doc: u32) {
        for w in self.windows.values_mut() {
            w.retain(|lr, _| lr.doc != doc);
        }
        self.key = None;
    }
    pub fn ensure(&mut self, s: &Session, v: ViewId) {
        let key = (v, s.rows_rev(v));
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.generation = self.generation.wrapping_add(1);
        self.extra.clear();
        self.windows
            .retain(|id, w| s.view(*id).is_some() && !w.is_empty());
        let Some(view) = s.view(v) else { return };
        self.filtered = matches!(view.rows, Rows::Bits(_))
            && s.view_docs(v)
                .iter()
                .any(|&id| s.doc(id).is_some_and(|d| d.bag().is_none()));
        let Some(windows) = self.windows.get_mut(&v).filter(|_| self.filtered) else {
            return;
        };
        let mut rows = &view.rows;
        let mut layers = vec![];
        let (single, list) = loop {
            match rows {
                Rows::Doc(id) => break (Some(*id), None),
                Rows::List(list) => break (None, Some(list)),
                Rows::Bits(bits) => {
                    layers.push(&bits.bits);
                    match &bits.source {
                        BitsSource::Doc(id) => break (Some(*id), None),
                        BitsSource::List(list) => break (None, Some(list)),
                        BitsSource::Parent(parent) => rows = parent,
                    }
                }
            }
        };
        let rank = |mut i: usize| {
            let mut hit = true;
            for bits in layers.iter().rev() {
                hit &= i < bits.len() && bits.get(i);
                i = bits.count_before(i);
            }
            (i, hit)
        };
        let mut wanted = BTreeSet::new();
        for (&lr, &(before, after)) in windows.iter() {
            let Some(d) = s.doc(lr.doc) else { continue };
            let line = lr.line as usize;
            for i in line.saturating_sub(before)..(line + after + 1).min(d.len()) {
                wanted.insert(LineRef::new(lr.doc, i));
            }
        }
        // A merged list already contains the stable time order, including ties.
        let positions: HashMap<_, _> = list
            .into_iter()
            .flat_map(|list| list.iter().enumerate())
            .filter(|(_, lr)| wanted.contains(lr))
            .map(|(i, &lr)| (lr, i))
            .collect();
        let source = |lr: LineRef| {
            if single == Some(lr.doc) {
                Some(lr.line as usize)
            } else {
                positions.get(&lr).copied()
            }
        };
        windows.retain(|&lr, _| source(lr).is_some_and(|i| rank(i).1));
        let mut indices = BTreeSet::new();
        for (&lr, &(before, after)) in windows.iter() {
            let line = lr.line as usize;
            for i in
                line.saturating_sub(before)..(line + after + 1).min(s.doc(lr.doc).unwrap().len())
            {
                let l = LineRef::new(lr.doc, i);
                if let Some(pos) = source(l) {
                    indices.insert((pos, l));
                }
            }
        }
        for (i, l) in indices {
            let (at, hit) = rank(i);
            if !hit {
                self.extra.push((at, l));
            }
        }
    }
    pub fn len(&self, s: &Session, v: ViewId) -> usize {
        s.visible_len(v) + self.extra.len()
    }
    pub fn display(&self, row: usize) -> usize {
        row + self.extra.partition_point(|e| e.0 <= row)
    }
    pub fn resolve(&self, row: usize) -> (usize, Option<LineRef>) {
        let mut lo = 0;
        let mut hi = self.extra.len();
        while lo < hi {
            let m = (lo + hi) / 2;
            match (self.extra[m].0 + m).cmp(&row) {
                std::cmp::Ordering::Equal => return (self.extra[m].0, Some(self.extra[m].1)),
                std::cmp::Ordering::Less => lo = m + 1,
                std::cmp::Ordering::Greater => hi = m,
            }
        }
        (row - lo, None)
    }
    pub fn line(&self, s: &Session, v: ViewId, row: usize) -> Option<LineRef> {
        if self.key != Some((v, s.rows_rev(v))) {
            return s.line_ref(v, row);
        }
        let (base, lr) = self.resolve(row);
        lr.or_else(|| s.line_ref(v, base))
    }
}

pub const MARKS: [&str; 5] = ["错误", "警告", "书签", "查找", "自定义高亮"];
const BINS: usize = 2048;
#[derive(Default)]
pub struct Ruler {
    key: Option<(ViewId, u64, u64, u64, Option<u64>, [bool; 5])>,
    cursor: usize,
    marks: Vec<[Option<usize>; 5]>,
}
impl Ruler {
    fn scan(
        &mut self,
        s: &Session,
        v: ViewId,
        find: Option<&SearchMatcher>,
        enabled: [bool; 5],
    ) -> bool {
        let key = (
            v,
            s.rows_rev(v),
            s.bookmark_rev(),
            s.highlight_rev(),
            find.map(SearchMatcher::key),
            enabled,
        );
        let len = s.visible_len(v);
        if self.key != Some(key)
            && self.key.is_some_and(|mut k| {
                k.2 = key.2;
                k == key
            })
            && s.view_docs(v).len() == 1
        {
            self.key = Some(key);
            let bins = self.marks.len();
            for bin in &mut self.marks {
                bin[2] = None;
            }
            if enabled[2] {
                for row in s.bookmarked_positions(v).iter() {
                    self.marks[row * bins / len][2].get_or_insert(row);
                }
            }
        }
        if self.key != Some(key) {
            self.key = Some(key);
            self.cursor = 0;
            self.marks = vec![[None; 5]; len.min(BINS)];
        }
        let start = std::time::Instant::now();
        let bins = self.marks.len();
        while self.cursor < len {
            let i = self.cursor;
            self.cursor += 1;
            if i % 256 == 255 && start.elapsed().as_millis() >= 3 {
                self.cursor = i;
                return false;
            }
            let Some(lr) = s.line_ref(v, i) else { continue };
            let bin = &mut self.marks[i * bins / len];
            if enabled[2] && bin[2].is_none() && s.is_bookmarked(lr) {
                bin[2] = Some(i);
            }
            let level = (enabled[0] && bin[0].is_none()) || (enabled[1] && bin[1].is_none());
            let query = find.filter(|_| enabled[3] && bin[3].is_none());
            let rules = enabled[4] && bin[4].is_none() && !s.rules().is_empty();
            if !level && query.is_none() && !rules {
                continue;
            }
            if s.doc(lr.doc).is_some_and(|d| d.bag().is_some()) {
                continue;
            }
            let text = s.line_text(lr);
            if level {
                let k = match s.plugin_for(lr.doc).severity(&text) {
                    Some(Severity::Error | Severity::Fatal) => Some(0),
                    Some(Severity::Warn) => Some(1),
                    _ => None,
                };
                if let Some(k) = k.filter(|&k| enabled[k]) {
                    bin[k].get_or_insert(i);
                }
            }
            if query.is_some_and(|m| m.is_match(&text)) {
                bin[3] = Some(i);
            }
            if rules && s.rules_for(lr).any(|r| r.is_match(&text)) {
                bin[4] = Some(i);
            }
        }
        true
    }
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        s: &Session,
        v: ViewId,
        find: Option<&SearchMatcher>,
        prefs: &mut Preferences,
        range: (usize, usize),
    ) -> Option<usize> {
        if !self.scan(s, v, find, prefs.marks) {
            ui.ctx().request_repaint();
        }
        let response = ui
            .interact(rect, ui.id().with("overview"), egui::Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let p = ui.painter_at(rect);
        let pal = theme::p();
        let colors = [
            theme::ink(Severity::Error.color()),
            theme::ink(Severity::Warn.color()),
            egui::Color32::from_rgb(65, 150, 245),
            pal.ok,
            egui::Color32::from_rgb(185, 114, 245),
        ];
        p.rect_filled(rect, 0., pal.chrome);
        let len = s.visible_len(v).max(1);
        let y = |i: usize| rect.top() + rect.height() * i as f32 / len as f32;
        p.rect_filled(
            Rect::from_min_max(
                pos2(rect.left(), y(range.0)),
                pos2(rect.right(), y(range.1 + 1).max(y(range.0) + 3.)),
            ),
            0.,
            pal.text.gamma_multiply(0.25),
        );
        let mut closest = None;
        for (k, &color) in colors.iter().enumerate().rev() {
            for i in self.marks.iter().filter_map(|b| b[k]) {
                let x = match k {
                    0 | 1 => 0.,
                    2 => 3.,
                    _ => 6.,
                };
                let r = Rect::from_min_size(
                    pos2(rect.left() + x, y(i).min(rect.bottom() - 2.)),
                    vec2(3., 2.),
                );
                p.rect_filled(r, 0., color);
                if let Some(pos) = response.hover_pos() {
                    let d = r.center().distance(pos);
                    if d <= 6. && closest.is_none_or(|(best, _, _)| d < best) {
                        closest = Some((d, i, k));
                    }
                }
            }
        }
        response.context_menu(|ui| {
            for (k, name) in MARKS.iter().enumerate() {
                ui.checkbox(&mut prefs.marks[k], *name);
            }
            ui.separator();
            ui.checkbox(&mut prefs.ruler, "显示行概览");
        });
        let pos = response.hover_pos()?;
        let target = ((pos.y - rect.top()) / rect.height().max(1.) * len as f32) as usize;
        let (_, i, k) = closest.unwrap_or((0., target.min(len - 1), 5));
        if let Some(lr) = s.line_ref(v, i) {
            let brief: String = s.line_text(lr).chars().take(160).collect();
            response.clone().on_hover_text(format!(
                "{} · 第 {} 行\n{brief}",
                MARKS.get(k).unwrap_or(&"原文"),
                lr.line as usize + 1
            ));
        }
        response.clicked().then_some(i)
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct Preferences {
    pub density: i8,
    pub dock_details: bool,
    pub line_numbers: bool,
    pub delta: bool,
    pub quick_actions: bool,
    pub ruler: bool,
    pub marks: [bool; 5],
    pub stacks: bool,
    pub repeats: bool,
    pub templates: bool,
    pub columns: HashMap<String, crate::columns::Profile>,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            density: 0,
            dock_details: false,
            line_numbers: true,
            delta: false,
            quick_actions: true,
            ruler: true,
            marks: [true; 5],
            stacks: true,
            repeats: true,
            templates: true,
            columns: Default::default(),
        }
    }
}

#[derive(Default)]
pub struct Follow {
    pub paused: bool,
    pub added: usize,
    pub errors: usize,
    pub rotated: bool,
}
impl Follow {
    pub fn observe(
        &mut self,
        previous: f32,
        offset: f32,
        bottom: bool,
        selecting: bool,
        user_scroll: bool,
    ) {
        let moved = (previous - offset).abs() > 0.5;
        if selecting || (moved && !bottom) {
            self.paused = true;
        } else if bottom && (moved || user_scroll) {
            *self = Self::default();
        }
    }

    // On a merged timeline late messages can be inserted before the old tail.
    // Count by file and physical line in that case, never by their time rank.
    pub fn update(
        &mut self,
        s: &Session,
        v: ViewId,
        previous: usize,
        rewrite: bool,
        starts: &HashMap<u32, usize>,
    ) {
        let docs = s.view_docs(v);
        if !docs.iter().any(|id| starts.contains_key(id)) {
            return;
        }
        let reordered = docs.len() > 1
            || docs.iter().any(|&id| {
                s.doc(id)
                    .and_then(|d| d.bag())
                    .is_some_and(|b| b.has_log_permutation())
            });
        let len = s.visible_len(v);
        self.rotated |= rewrite;
        let from = if rewrite || reordered {
            0
        } else {
            previous.min(len)
        };
        for i in from..len {
            let Some(lr) = s.line_ref(v, i) else { continue };
            if reordered
                && !starts
                    .get(&lr.doc)
                    .is_some_and(|&start| lr.line as usize >= start)
            {
                continue;
            }
            self.added += 1;
            let level = if let Some(b) = s.doc(lr.doc).and_then(|d| d.bag()) {
                Some(b.severity(lr.line as usize))
            } else {
                s.plugin_for(lr.doc).severity(&s.line_text(lr))
            };
            if matches!(level, Some(Severity::Error | Severity::Fatal)) {
                self.errors += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn session() -> Session {
        Session::new(neolog_core::PluginRegistry::new(
            neolog_plugins::builtin_plugins(),
        ))
    }
    #[test]
    fn nested_context_merges_overlap_and_keeps_parent_counts() {
        let mut s = session();
        let doc = s.open_text("ctx.log", "top\nkeep hit1\nkeep other\nkeep hit2\nbottom\n");
        let root = s.create_doc_view(doc).unwrap();
        let a = s.fork_view(root, "keep").unwrap();
        let b = s.fork_view(a, "hit").unwrap();
        let mut c = ContextRows::default();
        for line in [1, 3] {
            c.request(b, LineRef::new(doc, line), 2, 2);
        }
        c.ensure(&s, b);
        assert_eq!(s.visible_len(b), 2);
        assert_eq!(c.len(&s, b), 5);
        for i in 0..5 {
            assert_eq!(c.line(&s, b, i), Some(LineRef::new(doc, i)));
        }
        assert_eq!(c.display(1), 3);
        assert_eq!(c.resolve(3), (1, None));
        c.request(b, LineRef::new(doc, 1), 0, 0);
        c.ensure(&s, b);
        assert_eq!(c.len(&s, b), 4);
        c.invalidate(doc);
        c.ensure(&s, b);
        assert_eq!(c.len(&s, b), 2);
    }
    #[test]
    fn merged_context_expands_only_origin_in_time_order() {
        let mut s = session();
        let a = s.open_text(
            "a.log",
            "2026-10-01 10:00:00 A\n2026-10-01 10:00:02 HIT\n2026-10-01 10:00:04 C\n",
        );
        let b = s.open_text("b.log", "2026-10-01 10:00:01 HIT\n2026-10-01 10:00:03 X\n");
        let r = s.create_merged_view(&[a, b], "m").unwrap();
        let v = s.fork_view(r, "hit").unwrap();
        let mut c = ContextRows::default();
        c.request(v, LineRef::new(a, 1), 10, 10);
        c.ensure(&s, v);
        let lines: Vec<_> = (0..c.len(&s, v))
            .map(|i| c.line(&s, v, i).unwrap().doc)
            .collect();
        assert_eq!(lines, [a, b, a, a]);
    }
    #[test]
    fn imported_older_messages_do_not_count_the_previous_tail() {
        let mut s = session();
        let a = s.open_text("a.log", "2026-10-01 10:00:00 ERROR late\n");
        let b = s.open_text("b.log", "2026-10-01 10:00:01 INFO ok\n");
        let v = s.create_merged_view(&[a, b], "test").unwrap();
        let mut f = Follow::default();
        f.update(&s, v, 1, false, &HashMap::from([(a, 0)]));
        assert_eq!((f.added, f.errors), (1, 1));
    }
    #[test]
    fn scroll_and_selection_pause_until_bottom() {
        let mut t = Follow::default();
        t.observe(230., 200., false, false, false);
        assert!(t.paused);
        t.added = 5;
        t.observe(200., 200., false, false, false);
        assert_eq!(t.added, 5);
        t.observe(200., 260., true, false, true);
        assert!(!t.paused);
        assert_eq!(t.added, 0);
        t.observe(260., 260., true, true, false);
        assert!(t.paused);
    }
    #[test]
    fn overview_refreshes_search_bookmarks_and_tail_counts() {
        let mut s = session();
        let d = s.open_text("a.log", "WARN first\nERROR last\nFATAL end\n");
        let v = s.create_doc_view(d).unwrap();
        let m = SearchMatcher::build("last", Default::default()).unwrap();
        let mut r = Ruler::default();
        assert!(r.scan(&s, v, m.as_ref(), [true; 5]));
        assert_eq!(r.marks[0][1], Some(0));
        assert_eq!(r.marks[1][3], Some(1));
        s.toggle_bookmark(LineRef::new(d, 2));
        r.scan(&s, v, None, [true; 5]);
        assert_eq!(r.marks[2][2], Some(2));
        assert_eq!(r.marks[1][3], None);
        let mut follow = Follow::default();
        follow.update(&s, v, 1, false, &HashMap::from([(d, 1)]));
        assert_eq!((follow.added, follow.errors), (2, 2));
        follow.update(&s, v, 4, true, &HashMap::from([(d, 0)]));
        assert!(follow.rotated);
    }
}
