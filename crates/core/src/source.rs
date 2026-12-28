mod archive;
mod blocks;
mod compact;
mod disk;
use blocks::{codec, scan, Blocks};
use compact::{Fields, Offsets, Times};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::bits::Bitmap;
use memmap2::Mmap;
use std::sync::Arc;

use crate::mcap::{self, McapCatalog};

/// Direct UTF-8 borrows the buffer. Other lines pin just their decoded block or MCAP row.
pub enum LineText<'a> {
    Block(Arc<blocks::Decoded>, std::ops::Range<usize>),
    Plain(&'a str),
    Cached(std::sync::Arc<str>),
}
impl std::ops::Deref for LineText<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
            Self::Block(block, r) => block.text[r.clone()].trim_end_matches(['\r', '\n']),
            Self::Plain(text) => text,
            Self::Cached(text) => text,
        }
    }
}
impl std::fmt::Display for LineText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

pub type DocId = u32;
pub type LineNo = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Gb18030,
}

impl TextEncoding {
    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Gb18030 => "GB18030",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Gb18030 => "gb18030",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Some(Self::Utf8),
            "gb18030" | "gbk" | "cp936" => Some(Self::Gb18030),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LineRef {
    pub doc: DocId,
    pub line: LineNo,
}

impl LineRef {
    pub fn new(doc: DocId, line: usize) -> Self {
        Self {
            doc,
            line: line as LineNo,
        }
    }
}

#[derive(Clone)]
enum Text {
    Mapped(Arc<Mmap>, Arc<Mutex<File>>, bool),
    File(Arc<Mutex<File>>),
    Owned(Arc<String>),
}

impl Text {
    fn bytes(&self) -> &[u8] {
        match self {
            Text::Mapped(m, _, _) => m,
            Text::File(_) => unreachable!("unmapped reads use blocks"),
            Text::Owned(s) => s.as_bytes(),
        }
    }
}

#[derive(Clone)]
pub struct LogDoc {
    pub id: DocId,
    pub path: PathBuf,
    pub archive_member: Option<String>,
    text: Text,
    starts: Arc<Offsets>,
    times: Arc<Times>,
    sorted: std::sync::OnceLock<bool>,
    fields: Arc<Fields>,
    blocks: Arc<Blocks>,
    disk: Option<disk::Identity>,
    indexed: Option<(String, u64, i64, usize)>,
    events: Arc<Bitmap>,
    // Byte positions in the original encoding, independent of decoded text offsets.
    raw_len: u64,
    tail_start: u64,
    utf16: Option<bool>,
    first_owned: Option<usize>,
    pub plugin_id: String,
    pub day_base: i64,
    pub offset_ns: i64,
    pub zone_minutes: i32,
    pub encoding: TextEncoding,
    pub missing: bool,
    /// When set, reloads use buffered reads without a mapping so another process
    /// can truncate or replace it. A live mapping blocks copytruncate on Windows.
    pub unmapped: bool,
    /// Chunk index for an MCAP bag. Lines are formatted on demand.
    bag: Option<Arc<mcap::McapBag>>,
    /// History projections and other synthetic documents. They are not files
    /// and are left out of the saved session.
    pub ephemeral: bool,
    pub retired: bool,
    pub(crate) memory_only: bool,
}

/// Only the unterminated line and the newly added bytes are parsed.
pub struct AppendPatch {
    pub(crate) doc: DocId,
    pub(crate) old_len: u64,
    pub(crate) path: PathBuf,
    pub(crate) plugin: String,
    len: u64,
    tail: u64,
    utf16: Option<bool>,
    file: File,
    offsets: Vec<usize>,
    fields: Vec<(Option<crate::Severity>, Option<String>)>,
    stamps: Vec<Option<i64>>,
}
impl LogDoc {
    pub fn open(id: DocId, path: impl Into<PathBuf>) -> io::Result<Self> {
        Self::open_with(id, path, None)
    }

    /// `forced` skips detection. UTF-8 that is not valid is lossily decoded only
    /// when the user explicitly picks UTF-8.
    pub fn open_with(
        id: DocId,
        path: impl Into<PathBuf>,
        forced: Option<TextEncoding>,
    ) -> io::Result<Self> {
        Self::open_progress(id, path, forced, &mut |_, _| true)
    }

    /// The callback runs at MCAP record or index block boundaries. False cancels before publishing.
    pub fn open_progress(
        id: DocId,
        path: impl Into<PathBuf>,
        forced: Option<TextEncoding>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        let path = path.into();
        if Self::compressed(&path) {
            return Self::open_member(id, &path, None, forced, progress);
        }
        let file = File::open(&path)?;
        Self::from_file(id, path, file, forced, progress, false)
    }
    fn from_file(
        id: DocId,
        path: PathBuf,
        mut file: File,
        forced: Option<TextEncoding>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
        archive: bool,
    ) -> io::Result<Self> {
        if file.metadata()?.len() >= 8 {
            let mut magic = [0u8; 8];
            file.read_exact(&mut magic)?;
            file.seek(SeekFrom::Start(0))?;
            if mcap::is_mcap(&magic) {
                if archive {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "压缩归档仅支持文本日志",
                    ));
                }
                return doc_from_mcap(id, path, file, progress);
            }
        }
        if file.metadata()?.len() == 0 {
            let mut doc = Self::from_text(
                id,
                path,
                Text::Owned(Arc::default()),
                forced.unwrap_or(TextEncoding::Utf8),
                false,
            );
            doc.text = Text::File(Arc::new(Mutex::new(file)));
            return Ok(doc);
        }
        // SAFETY: read-only mapping, released when switching to follow mode.
        let map = unsafe { Mmap::map(&file)? };
        let (encoding, utf16, skip) = codec(&map, forced);
        let mut doc = Self::from_text(id, path, Text::Owned(Arc::default()), encoding, false);
        doc.utf16 = utf16;
        doc.raw_len = map.len() as u64;
        doc.tail_start = tail_offset(&map, utf16) as u64;
        if !archive {
            doc.disk = disk::Identity::new(&doc, &file).map(|k| k.with_crc(crc32fast::hash(&map)));
        }
        let direct = encoding == TextEncoding::Utf8
            && utf16.is_none()
            && ((forced.is_none() && skip == 0) || std::str::from_utf8(&map).is_ok());
        doc.text = Text::Mapped(Arc::new(map), Arc::new(Mutex::new(file)), direct);
        if !disk::restore(&mut doc, skip) {
            let mut starts = Offsets::default();
            scan(doc.text.bytes(), utf16, skip, 0, |pos| starts.push(pos));
            doc.starts = Arc::new(starts);
        }
        Ok(doc)
    }

    /// Placeholder kept in the session when the path cannot be opened.
    pub fn missing(id: DocId, path: impl Into<PathBuf>) -> Self {
        Self::from_text(
            id,
            path.into(),
            Text::Owned(Arc::default()),
            TextEncoding::Utf8,
            true,
        )
    }

    pub fn from_string(id: DocId, name: impl Into<PathBuf>, content: impl Into<String>) -> Self {
        let mut doc = Self::from_text(
            id,
            name.into(),
            Text::Owned(Arc::new(content.into())),
            TextEncoding::Utf8,
            false,
        );
        doc.memory_only = true;
        doc
    }

    fn from_text(
        id: DocId,
        path: PathBuf,
        text: Text,
        encoding: TextEncoding,
        missing: bool,
    ) -> Self {
        let starts = Arc::new(line_starts(text.bytes()));
        let raw_len = text.bytes().len() as u64;
        let tail_start = tail_offset(text.bytes(), None) as u64;
        Self {
            id,
            path,
            archive_member: None,
            text,
            starts,
            times: Arc::default(),
            sorted: Default::default(),
            fields: Arc::default(),
            blocks: Arc::default(),
            disk: None,
            indexed: None,
            events: Arc::default(),
            raw_len,
            tail_start,
            utf16: None,
            first_owned: None,
            plugin_id: "plain".to_string(),
            day_base: crate::time::local_day_base(),
            offset_ns: 0,
            zone_minutes: 0,
            encoding,
            missing,
            unmapped: false,
            bag: None,
            ephemeral: false,
            retired: false,
            memory_only: false,
        }
    }

    pub(crate) fn bag_shared(&self) -> bool {
        self.bag.as_ref().is_some_and(|b| Arc::strong_count(b) > 1)
    }

    pub fn indexed_bytes(&self) -> u64 {
        self.raw_len
    }

    /// Detach the mapping without re-reading the file or re-parsing unchanged lines.
    pub fn unpin(&mut self) {
        if let Text::Mapped(_, file, _) = &self.text {
            self.text = Text::File(file.clone());
        }
        self.unmapped = true;
    }

    /// Re-read the unterminated final line in the source encoding. This also
    /// repairs a split code point, CRLF or UTF-16 surrogate pair on the next write.
    pub fn read_append(
        &self,
        plugin: &dyn crate::plugin::LogPlugin,
    ) -> io::Result<Option<AppendPatch>> {
        let mut f = File::open(&self.path)?;
        let len = f.metadata()?.len();
        if len < self.raw_len || self.missing {
            return Ok(None);
        }
        if self.bag.is_some() {
            return Ok(None);
        }
        let start = self.tail_start;
        if len - start > 1024 * 1024 {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        (&mut f).take(len - start).read_to_end(&mut raw)?;
        if raw.len() as u64 != len - start {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let (_, utf16, skip) = if start == 0 {
            codec(&raw, Some(self.encoding))
        } else {
            (self.encoding, self.utf16, 0)
        };
        let mut offsets = Vec::new();
        scan(&raw, utf16, skip, start as usize, |p| offsets.push(p));
        let decoded = blocks::decode(&raw[skip..], self.encoding, utf16);
        let mut fields = Vec::new();
        let mut stamps = Vec::new();
        let mut previous = self
            .completed()
            .checked_sub(1)
            .and_then(|i| self.raw_time_at(i));
        for line in decoded.split_terminator('\n') {
            let (stamp, level, module) = plugin.index_at(
                line.trim_end_matches('\r'),
                self.day_base,
                previous,
                self.zone_minutes,
            );
            previous = stamp.or(previous);
            stamps.push(stamp);
            fields.push((level, module.map(str::to_owned)));
        }
        debug_assert_eq!(stamps.len(), offsets.len());
        Ok(Some(AppendPatch {
            file: f,
            doc: self.id,
            path: self.path.clone(),
            plugin: self.plugin_id.clone(),
            old_len: self.raw_len,
            len,
            utf16,
            tail: start + tail_offset(&raw, utf16) as u64,
            offsets,
            fields,
            stamps,
        }))
    }
    // Lower bound for the first physical row whose event membership may change.
    pub(crate) fn append_from(&self, patch: &AppendPatch) -> usize {
        let changed = self.completed();
        if self.first_owned.is_none() {
            return if patch.stamps.iter().any(Option::is_some) {
                0
            } else {
                changed
            };
        }
        if self.first_owned == Some(changed) {
            return 0;
        }
        if changed > 0
            && (patch.stamps.first() == Some(&None)
                || changed < self.len() && !self.events.get(changed))
        {
            return self.event_bounds(changed - 1).0;
        }
        changed
    }

    pub(crate) fn strictly_after(&self, patch: &AppendPatch, last: i64) -> bool {
        self.append_from(patch) == self.len()
            && patch
                .stamps
                .first()
                .is_some_and(|ts| ts.map(|t| t.saturating_add(self.offset_ns)).unwrap_or(0) > last)
            && patch.stamps.iter().flatten().is_sorted()
    }

    pub fn has_readers(&self) -> bool {
        Arc::strong_count(&self.starts) > 1
    }
    pub(crate) fn install_append(&mut self, patch: AppendPatch) -> usize {
        let dirty = self.append_from(&patch);
        let changed = self.completed();
        self.utf16 = patch.utf16;
        self.text = Text::File(Arc::new(Mutex::new(patch.file)));
        self.unmapped = true;
        self.disk = None;
        self.indexed = None;
        self.blocks = Arc::default();
        let starts = Arc::make_mut(&mut self.starts);
        if changed < starts.len() {
            starts.pop();
        }
        for x in patch.offsets {
            starts.push(x)
        }
        self.tail_start = patch.tail;
        self.raw_len = patch.len;
        let n = self.len();
        let fields = Arc::make_mut(&mut self.fields);
        fields.truncate(changed);
        for (level, module) in patch.fields {
            fields.push(level, module.as_deref())
        }
        let events = Arc::make_mut(&mut self.events);
        events.reset_tail(changed, n);
        self.sorted.take();
        let times = Arc::make_mut(&mut self.times);
        times.truncate(changed);
        self.first_owned = self.first_owned.filter(|&i| i < changed);
        if self.first_owned.is_none() {
            *times = Times::default();
        }
        for (j, stamp) in patch.stamps.into_iter().enumerate() {
            record(times, events, &mut self.first_owned, changed + j, stamp);
        }
        events.finish_from(changed);
        dirty.min(changed)
    }

    fn completed(&self) -> usize {
        let n = self.len();
        if n > 0
            && self
                .starts
                .get(n - 1)
                .is_some_and(|pos| pos >= self.tail_start as usize)
        {
            n - 1
        } else {
            n
        }
    }
    pub fn mcap(&self) -> Option<&McapCatalog> {
        self.bag.as_ref().map(|bag| bag.catalog())
    }

    pub fn bag(&self) -> Option<&mcap::McapBag> {
        self.bag.as_deref()
    }

    pub fn mcap_log_ns(&self, line: usize) -> i64 {
        self.bag.as_ref().map(|bag| bag.clock(line)).unwrap_or(0)
    }

    pub(crate) fn extend_mcap(&mut self, file: File, len: u64) {
        if let Some(bag) = self.bag.as_mut().and_then(Arc::get_mut) {
            bag.extend_file(file, len);
        }
    }

    /// Physical order stays unchanged in a single-file view. Only an
    /// out-of-order source needs a permutation during timeline construction.
    pub fn time_sorted(&self) -> bool {
        self.bag.is_some() || *self.sorted.get_or_init(|| self.times.iter().is_sorted())
    }
    pub(crate) fn merge_order(&self) -> Option<Vec<u32>> {
        if self.time_sorted() {
            return None;
        }
        let mut lines = (0..self.len() as u32).collect::<Vec<_>>();
        lines.sort_unstable_by_key(|&line| (self.time_at(line as usize).unwrap_or(0), line));
        Some(lines)
    }

    pub fn ordered_line(&self, row: usize) -> usize {
        self.bag.as_ref().map_or(row, |bag| bag.log_line(row))
    }

    pub fn retain_message_prefix(&mut self) {
        let Some(count) = self.mcap().map(|catalog| catalog.message_lines) else {
            return;
        };
        if count >= self.len() {
            return;
        }
        let lines: Vec<String> = (0..count)
            .map(|idx| self.line_text(idx).to_string())
            .collect();
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        self.text = Text::Owned(Arc::new(text));
        self.starts = Arc::new(line_starts(self.text.bytes()));
    }

    pub fn append_owned(&mut self, extra: &str) {
        if extra.is_empty() {
            return;
        }
        let mut text = match &self.text {
            Text::Owned(text) => text.to_string(),
            _ => {
                let mut buf = String::new();
                for i in 0..self.len() {
                    buf.push_str(&self.line_text(i));
                    buf.push('\n');
                }
                buf
            }
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(extra);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.text = Text::Owned(Arc::new(text));
        self.starts = Arc::new(line_starts(self.text.bytes()));
        self.unmapped = true;
        self.disk = None;
        self.indexed = None;
        self.fields = Arc::default();
    }

    /// Following text holds a seekable file and bounded decoded blocks. MCAP always uses a seekable, unmapped handle.
    pub fn open_owned(
        id: DocId,
        path: impl Into<PathBuf>,
        forced: Option<TextEncoding>,
    ) -> io::Result<Self> {
        Self::open_follow_progress(id, path, forced, &mut |_, _| true)
    }

    pub fn len(&self) -> usize {
        if let Some(bag) = &self.bag {
            bag.len()
        } else {
            self.starts.len()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn line_text(&self, line: usize) -> LineText<'_> {
        self.try_line_text(line).unwrap_or(LineText::Plain(""))
    }

    /// A follow reader may race a truncate. Exports must propagate short reads.
    pub fn try_line_text(&self, line: usize) -> io::Result<LineText<'_>> {
        if let Some(bag) = &self.bag {
            return Ok(LineText::Cached(bag.line(line)));
        }
        let Some(start) = self.starts.get(line) else {
            return Err(io::ErrorKind::UnexpectedEof.into());
        };
        let Some(text) = self.direct_text() else {
            return self.block_line(line, start);
        };
        let end = self.starts.get(line + 1).unwrap_or(text.len());
        Ok(LineText::Plain(
            text.get(start..end)
                .ok_or(io::ErrorKind::InvalidData)?
                .trim_end_matches(['\n', '\r']),
        ))
    }

    #[inline]
    fn direct_text(&self) -> Option<&str> {
        Some(match &self.text {
            Text::Owned(text) => text.as_str(),
            // SAFETY: direct is set only after validation of the entire UTF-8
            // mapping. Range checks below also guard cached character boundaries.
            Text::Mapped(raw, _, true) => unsafe { std::str::from_utf8_unchecked(raw) },
            _ => return None,
        })
    }
    // A sequential search reads each offset once, with no per-row Arc or
    // dynamic view lookup. Avoiding a second newline pass matters for long lines.
    #[inline]
    pub(crate) fn direct_lines(&self) -> Option<impl Iterator<Item = &str>> {
        if self.bag.is_some() {
            return None;
        }
        let text = self.direct_text()?;
        let mut offsets = self.starts.iter();
        let mut start = offsets.next().unwrap_or(text.len());
        Some(
            offsets
                .chain(std::iter::once(text.len()).take(usize::from(!self.is_empty())))
                .map(move |end| {
                    let row = text
                        .get(start..end)
                        .unwrap_or_default()
                        .trim_end_matches(['\n', '\r']);
                    start = end;
                    row
                }),
        )
    }

    pub fn sample_lines(&self, max: usize) -> Vec<LineText<'_>> {
        (0..self.starts.len().min(max))
            .map(|i| self.line_text(i))
            .collect()
    }
    pub fn indexed_fields(&self, i: usize) -> Option<(Option<crate::Severity>, Option<&str>)> {
        self.fields.get(i)
    }

    pub fn short_name(&self) -> String {
        if let Some(name) = self.archive_member.as_ref().filter(|_| {
            self.path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        }) {
            return format!(
                "{} · {}",
                self.path.file_name().unwrap_or_default().to_string_lossy(),
                name.replace(['\r', '\n'], " ")
            );
        }
        self.path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }

    pub(crate) fn index_times(
        &mut self,
        p: &dyn crate::plugin::LogPlugin,
        mut progress: impl FnMut(usize, usize) -> bool,
    ) -> bool {
        let n = self.len();
        // Raw timestamps depend on the zone of wall-clock inputs. A manual
        // calibration is applied on read and does not invalidate this cache.
        let version = p
            .index_version()
            .map(|v| v ^ (u64::from(self.zone_minutes as u32) << 32));
        let start = self
            .indexed
            .as_ref()
            .filter(|(id, v, day, _)| p.id() == id && Some(*v) == version && self.day_base == *day)
            .map(|x| x.3);
        if start == Some(n) {
            self.plugin_id = p.id().into();
            return progress(n, n);
        }
        let begin = start.unwrap_or(0);
        let (mut times, mut fields, mut events, mut first) = if begin == 0 {
            (Times::default(), Fields::default(), Bitmap::new(n), None)
        } else {
            (
                Arc::unwrap_or_clone(std::mem::take(&mut self.times)),
                Arc::unwrap_or_clone(std::mem::take(&mut self.fields)),
                Arc::unwrap_or_clone(std::mem::take(&mut self.events)),
                self.first_owned,
            )
        };
        fields.reserve(n - begin);
        if begin > 0 {
            events.reset_tail(begin, n);
            self.indexed = None;
        }
        let mut previous = begin
            .checked_sub(1)
            .and_then(|i| times.get(i))
            .filter(|&t| t != crate::time::UNKNOWN);
        let mut index = |i: usize, line: &str| {
            if (i - begin).is_multiple_of(2048) && !progress(i, n) {
                return false;
            }
            let (stamp, level, module) =
                p.index_at(line, self.day_base, previous, self.zone_minutes);
            previous = stamp.or(previous);
            fields.push(level, module);
            record(&mut times, &mut events, &mut first, i, stamp);
            true
        };
        if let Some(lines) = self.direct_lines().filter(|_| begin == 0) {
            for (i, line) in lines.enumerate() {
                if !index(i, line) {
                    return false;
                }
            }
        } else {
            for i in begin..n {
                if !index(i, &self.line_text(i)) {
                    return false;
                }
            }
        }
        events.finish_from(begin);
        self.events = Arc::new(events);
        self.first_owned = first;
        self.sorted.take();
        self.times = Arc::new(times);
        self.fields = Arc::new(fields);
        self.plugin_id = p.id().into();
        self.indexed = version.map(|v| (self.plugin_id.clone(), v, self.day_base, n));
        if self.indexed.is_some() && self.disk.is_some() {
            disk::save(self);
        }
        true
    }

    pub fn set_times(&mut self, times: Vec<i64>) {
        debug_assert_eq!(times.len(), self.len());
        let mut data = Times::default();
        for t in times {
            data.push(t)
        }
        self.sorted.take();
        self.times = Arc::new(data);
        self.indexed = None;
    }

    pub fn set_owned(&mut self, owned: Vec<bool>) {
        debug_assert!(owned.is_empty() || owned.len() == self.len());
        self.first_owned = owned.iter().position(|flag| *flag);
        let mut events = Bitmap::new(owned.len());
        for (i, on) in owned.into_iter().enumerate() {
            if on {
                events.set(i);
            }
        }
        events.finish();
        self.events = Arc::new(events);
    }

    pub fn has_continuations(&self) -> bool {
        self.first_owned.is_some() && self.events.count_ones() < self.len()
    }

    /// Inclusive start and exclusive end. Leading unparsed rows belong to the first event.
    pub fn event_bounds(&self, line: usize) -> (usize, usize) {
        let n = self.len();
        if line >= n {
            return (n, n);
        }
        if !self.has_continuations() {
            return (line, line + 1);
        }
        let rank = self.events.count_before(line + 1).max(1);
        let start = if rank == 1 {
            0
        } else {
            self.events.select(rank - 1).unwrap_or(0)
        };
        (start, self.events.select(rank).unwrap_or(n))
    }

    pub fn time_at(&self, line: usize) -> Option<i64> {
        self.raw_time_at(line)
            .map(|t| t.saturating_add(self.offset_ns))
    }
    pub fn raw_time_at(&self, line: usize) -> Option<i64> {
        if let Some(bag) = &self.bag {
            return (line < bag.len()).then(|| bag.clock(line));
        }
        // Untimed documents have no timestamp pages.
        if self.first_owned.is_none() && !self.events.is_empty() {
            return None;
        }
        self.times.get(line).filter(|t| *t != crate::time::UNKNOWN)
    }

    pub fn has_times(&self) -> bool {
        self.bag.is_some()
            || self.first_owned.is_some()
            || (self.events.is_empty() && self.times.iter().any(|t| t != crate::time::UNKNOWN))
    }
}

fn tail_offset(bytes: &[u8], utf16: Option<bool>) -> usize {
    if let Some(le) = utf16 {
        let nl = if le { [10, 0] } else { [0, 10] };
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .rposition(|b| *b == nl)
            .map_or(0, |i| 2 * (i + 1))
    } else {
        memchr::memrchr(b'\n', bytes).map_or(0, |i| i + 1)
    }
}

fn doc_from_mcap(
    id: DocId,
    path: PathBuf,
    file: File,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<LogDoc> {
    let mut doc = LogDoc::from_text(
        id,
        path,
        Text::Owned(Arc::default()),
        TextEncoding::Utf8,
        false,
    );
    doc.bag = Some(Arc::new(mcap::McapBag::from_file(
        &doc.path, file, progress,
    )?));
    doc.unmapped = true;
    Ok(doc)
}

fn line_starts(bytes: &[u8]) -> Offsets {
    let mut starts = Offsets::default();
    scan(bytes, None, 0, 0, |p| starts.push(p));
    starts
}

fn record(
    times: &mut Times,
    events: &mut Bitmap,
    first: &mut Option<usize>,
    i: usize,
    stamp: Option<i64>,
) {
    if let Some(t) = stamp {
        events.set(i);
        if first.is_none() {
            *first = Some(i);
            for _ in 0..i {
                times.push(t)
            }
        }
        times.push(t);
    } else if first.is_some() {
        times.push(times.get(i - 1).unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(content: &str) -> LogDoc {
        LogDoc::from_string(0, "test.log", content)
    }

    #[test]
    fn indexes_unix_and_crlf_lines() {
        let d = doc("alpha\r\nbeta\n\ngamma");
        assert_eq!(d.len(), 4);
        assert_eq!(&*d.line_text(0), "alpha");
        assert_eq!(&*d.line_text(1), "beta");
        assert_eq!(&*d.line_text(2), "");
        assert_eq!(&*d.line_text(3), "gamma");
    }

    #[test]
    fn trailing_newline_does_not_add_line() {
        let d = doc("a\nb\n");
        assert_eq!(d.len(), 2);
        assert_eq!(&*d.line_text(1), "b");
    }

    #[test]
    fn empty_file_has_no_lines() {
        let d = doc("");
        assert_eq!(d.len(), 0);
    }

    #[test]
    fn line_ref_conversion() {
        let lr = LineRef::new(3, 42);
        assert_eq!(lr.doc, 3);
        assert_eq!(lr.line, 42);
    }

    #[test]
    fn detects_gb18030_and_keeps_valid_utf8() {
        let dir = std::env::temp_dir().join(format!("neolog-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let gbk = dir.join("gbk.log");
        std::fs::write(&gbk, [0xD6, 0xD0, 0xCE, 0xC4, b'\n']).unwrap();
        let decoded = LogDoc::open(0, &gbk).unwrap();
        assert_eq!(decoded.encoding, TextEncoding::Gb18030);
        assert_eq!(&*decoded.line_text(0), "中文");

        let utf = dir.join("utf.log");
        std::fs::write(&utf, "中文\n").unwrap();
        let mapped = LogDoc::open(1, &utf).unwrap();
        assert_eq!(mapped.encoding, TextEncoding::Utf8);
        assert_eq!(&*mapped.line_text(0), "中文");

        let forced = LogDoc::open_with(2, &gbk, Some(TextEncoding::Utf8)).unwrap();
        assert_eq!(forced.encoding, TextEncoding::Utf8);
        assert_ne!(&*forced.line_text(0), "中文");

        let _ = std::fs::remove_file(&gbk);
        let _ = std::fs::remove_file(&utf);
    }

    #[test]
    fn event_bounds_share_one_start() {
        let mut sample = doc("head\n2026-10-31 10:00:00.000 ERROR boom\ntrace\nnext\n");
        sample.set_owned(vec![false, true, false, true]);
        assert_eq!(sample.event_bounds(0), (0, 3));
        assert_eq!(sample.event_bounds(1), (0, 3));
        assert_eq!(sample.event_bounds(2), (0, 3));
        assert_eq!(sample.event_bounds(3), (3, 4));
        let mut bare = doc("a\nb\n");
        bare.set_owned(vec![false, false]);
        assert_eq!(bare.event_bounds(0), (0, 1));
        assert_eq!(bare.event_bounds(1), (1, 2));
    }
}
