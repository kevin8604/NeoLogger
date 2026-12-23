use super::*;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

fn session() -> Session {
    Session::new(PluginRegistry::new(Vec::new()))
}
struct Input(PathBuf);
impl Input {
    fn new(bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "neolog-append-{}-{}.log",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        Self(path)
    }
    fn append(&self, s: &mut Session, d: DocId, bytes: &[u8]) {
        fs::OpenOptions::new()
            .append(true)
            .open(&self.0)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        s.reload_doc(d, ReloadMode::Append).unwrap();
    }
}
impl Drop for Input {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn rows(s: &Session, v: ViewId) -> Vec<LineRef> {
    (0..s.visible_len(v))
        .map(|i| s.line_ref(v, i).unwrap())
        .collect()
}
fn assert_rebuilt(s: &Session) {
    let mut rebuilt = s.clone();
    for v in s.roots() {
        rebuilt.recompute_subtree(*v);
    }
    for v in s.views() {
        assert_eq!(rows(s, v.id), rows(&rebuilt, v.id), "{}", v.query);
    }
}
#[test]
fn incremental_suffix_matches_reopen_for_unicode_context_and_events() {
    let file = Input::new(b"2026-01-01 10:00:00 ERROR initial\n");
    let mut s = session();
    let d = s.open_path(&file.0).unwrap();
    s.unpin_doc(d).unwrap();
    let root = s.create_doc_view(d).unwrap();
    let child = s.fork_view(root, "error").unwrap();
    let grand = s.fork_view(child, "stack").unwrap();
    s.fork_view(root, "WARN around:2").unwrap();
    s.fork_view(grand, "frame around:1").unwrap();
    s.fork_view(root, "bm:").unwrap();
    s.toggle_bookmark(LineRef::new(d, 0));
    for part in [
        b"  st".as_slice(),
        b"ack frame \xe4",
        b"\xb8\xad\r",
        b"\n2026-01-01 10:00:02 WARN second\n",
        b"  frame\n",
        b"2026-01-01 10:00:03 ERROR late\n  stack\n",
    ] {
        file.append(&mut s, d, part);
        assert_rebuilt(&s);
        let mut disk = session();
        let id = disk
            .open_path_with(&file.0, Some(TextEncoding::Utf8))
            .unwrap();
        let a = s.doc(d).unwrap();
        let b = disk.doc(id).unwrap();
        assert_eq!(a.len(), b.len());
        for i in 0..a.len() {
            assert_eq!(&*a.line_text(i), &*b.line_text(i));
            assert_eq!(a.event_bounds(i), b.event_bounds(i));
            assert_eq!(a.time_at(i), b.time_at(i));
        }
    }
    assert_eq!(s.visible_len(grand), 4);
    assert!(s.is_bookmarked(LineRef::new(d, 1)));
    assert_eq!(s.bookmark_list(d), [0]);
    assert_eq!(s.bookmark_count(d), 2);
}

#[test]
fn split_gb18030_codepoint_and_utf16_unit() {
    for (head, extra, tail, enc) in [
        (
            b"start\n".as_slice(),
            b"\xd6".as_slice(),
            b"\xd0\r\n".as_slice(),
            TextEncoding::Gb18030,
        ),
        (
            b"\xff\xfea\0\n\0",
            b"\x2d",
            b"\x4e\r\0\n\0",
            TextEncoding::Utf8,
        ),
    ] {
        let file = Input::new(head);
        let mut s = session();
        let d = s.open_path_with(&file.0, Some(enc)).unwrap();
        s.unpin_doc(d).unwrap();
        file.append(&mut s, d, extra);
        file.append(&mut s, d, tail);
        assert_eq!(&*s.line_text(LineRef::new(d, 1)), "中");
    }
}

#[test]
fn merged_and_late_append_match_full_sort_without_touching_other_views() {
    let file = Input::new(b"2026-01-01 10:00:00 INFO boot\n");
    let mut s = session();
    let d = s.open_path(&file.0).unwrap();
    let other = s.open_text("other", "2026-01-01 10:00:02 ERROR remote\n");
    let untouched = s.create_doc_view(other).unwrap();
    let rev = s.rows_rev(untouched);
    let merged = s.create_merged_view(&[d, other], "timeline").unwrap();
    let child = s.fork_view(merged, "error").unwrap();
    s.fork_view(child, "a around:1").unwrap();
    for text in [
        "2026-01-01 10:00:01 ERROR late\n",
        "2026-01-01 10:00:03 ERROR normal\n",
        "   stack\n",
    ] {
        file.append(&mut s, d, text.as_bytes());
        assert_rebuilt(&s);
        assert_eq!(s.rows_rev(untouched), rev);
    }
    assert_eq!(s.line_ref(merged, 1), Some(LineRef::new(d, 1)));
    file.append(&mut s, d, b"2026-01-01 09:59:59 WARN earlier\n");
    assert_eq!(s.line_ref(merged, 0), Some(LineRef::new(d, 4)));
    assert_rebuilt(&s);
}

#[test]
fn last_view_releases_only_unreferenced_docs() {
    let file = Input::new(b"example\n");
    let mut s = session();
    let d = s.open_path(&file.0).unwrap();
    assert_eq!(s.open_path(&file.0).unwrap(), d);
    let root = s.create_doc_view(d).unwrap();
    let other = s.open_text("other", "still here");
    let keep = s.create_doc_view(other).unwrap();
    let merged = s.create_merged_view(&[d, other], "timeline").unwrap();
    s.remove_view(root);
    assert!(s.doc(d).is_some());
    s.remove_view(merged);
    assert!(s.doc(d).is_none());
    assert_eq!(s.snapshot().docs.len(), 1);
    assert_eq!(s.line_ref(keep, 0), Some(LineRef::new(other, 0)));
    fs::write(&file.0, "truncated").unwrap();
    let new = s.open_path(&file.0).unwrap();
    assert_ne!(d, new);
}

#[test]
fn bookmarks_and_styles_only_invalidate_dependent_views() {
    let mut s = session();
    let d = s.open_text("a", "error\ninfo");
    let v = s.create_doc_view(d).unwrap();
    let child = s.fork_view(v, "error").unwrap();
    let marks = s.fork_view(v, "bm:").unwrap();
    let hl = s.fork_view(v, "hl:").unwrap();
    let before = [v, child, marks, hl].map(|id| s.rows_rev(id));
    s.toggle_bookmark(LineRef::new(d, 0));
    assert_eq!(s.rows_rev(v), before[0]);
    assert_eq!(s.rows_rev(child), before[1]);
    assert_ne!(s.rows_rev(marks), before[2]);
    assert_eq!(s.rows_rev(hl), before[3]);
    let rev = s.rows_rev(marks);
    s.add_rule(HighlightRule::plain(
        "e",
        crate::RuleScope::Global,
        "error",
        false,
        Default::default(),
        None,
    ));
    assert_eq!(s.rows_rev(marks), rev);
    assert_ne!(s.rows_rev(hl), before[3]);
    assert_eq!(s.rows_rev(v), before[0]);
    assert_eq!(s.rows_rev(child), before[1]);
}

#[test]
fn sparse_dense_transitions_and_rank_at_word_boundaries() {
    let mut b = Bitmap::new(4096);
    for i in [0, 63, 64, 65, 2048] {
        b.set(i);
    }
    b.finish();
    assert_eq!(b.positions(64).collect::<Vec<_>>(), [64, 65, 2048]);
    b.reset_tail(64, 8192);
    for i in 64..4096 {
        b.set(i);
    }
    b.finish_from(64);
    assert_eq!(b.count_before(65), 3);
    assert_eq!(b.select(2), Some(64));
    b.reset_tail(65, 4096);
    b.finish_from(65);
    assert_eq!(b.count_ones(), 3);
    assert_eq!(b.select(2), Some(64));
}

#[test]
fn completing_a_timestamp_detaches_a_previously_matching_continuation() {
    let file = Input::new(b"2026-01-01 10:00:00 first\n2026-02");
    let mut s = session();
    let d = s.open_path(&file.0).unwrap();
    s.unpin_doc(d).unwrap();
    let root = s.create_doc_view(d).unwrap();
    let v = s.fork_view(root, "2026-02").unwrap();
    assert_eq!(s.visible_len(v), 2);
    file.append(&mut s, d, b"-01 10:00:01 second\n");
    assert_rebuilt(&s);
    assert_eq!(s.visible_len(v), 1);
}
