use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

use crate::bits::Bitmap;
use memmap2::Mmap;
use std::sync::Arc;

use crate::mcap::{self, McapCatalog};

/// A plain log borrows its buffer. An MCAP line can outlive cache eviction.
pub enum LineText<'a> {
    Plain(&'a str),
    Cached(std::sync::Arc<str>),
}
impl std::ops::Deref for LineText<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        match self {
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
    Mapped(Arc<Mmap>),
    Owned(Arc<String>),
}

impl Text {
    fn bytes(&self) -> &[u8] {
        match self {
            Text::Mapped(m) => m,
            Text::Owned(s) => s.as_bytes(),
        }
    }
}

#[derive(Clone)]
pub struct LogDoc {
    pub id: DocId,
    pub path: PathBuf,
    text: Text,
    starts: Arc<Vec<usize>>,
    times: Arc<Vec<i64>>,
    events: Arc<Bitmap>,
    // Byte positions in the original encoding, independent of decoded text offsets.
    raw_len: u64,
    tail_start: u64,
    utf16: Option<bool>,
    first_owned: Option<usize>,
    pub plugin_id: String,
    pub day_base: i64,
    pub encoding: TextEncoding,
    pub missing: bool,
    /// When set, reloads read into memory and drop the file so another process
    /// can truncate or replace it. A live mapping blocks copytruncate on Windows.
    pub unmapped: bool,
    /// Chunk index for an MCAP bag. Lines are formatted on demand.
    bag: Option<Arc<mcap::McapBag>>,
    /// History projections and other synthetic documents. They are not files
    /// and are left out of the saved session.
    pub ephemeral: bool,
    pub retired: bool,
}

/// Fully decoded tail, produced off the display thread. Byte offsets remain
/// in the file encoding, line offsets in the UTF-8 display buffer.
pub struct AppendPatch {
    pub(crate) doc: DocId,
    pub(crate) old_len: u64,
    pub(crate) path: PathBuf,
    pub(crate) plugin: String,
    len: u64,
    tail: u64,
    utf16: Option<bool>,
    text: String,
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
        let mut file = File::open(&path)?;
        if file.metadata()?.len() >= 8 {
            let mut magic = [0u8; 8];
            file.read_exact(&mut magic)?;
            file.seek(SeekFrom::Start(0))?;
            if mcap::is_mcap(&magic) {
                return doc_from_mcap(id, path, file, progress);
            }
        }
        if file.metadata()?.len() == 0 {
            return Ok(Self::from_text(
                id,
                path,
                Text::Owned(Arc::default()),
                forced.unwrap_or(TextEncoding::Utf8),
                false,
            ));
        }
        // SAFETY: the mapping is read-only. It is kept only when the bytes are
        // already valid UTF-8; otherwise they are decoded into an owned string.
        let map = unsafe { Mmap::map(&file)? };
        if keep_mapped(&map, forced) {
            return Ok(Self::from_text(
                id,
                path,
                Text::Mapped(Arc::new(map)),
                TextEncoding::Utf8,
                false,
            ));
        }
        let (text, encoding) = decode_bytes(&map, forced);
        let mut doc = Self::from_text(id, path, text, encoding, false);
        doc.set_raw(&map);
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
        Self::from_text(
            id,
            name.into(),
            Text::Owned(Arc::new(content.into())),
            TextEncoding::Utf8,
            false,
        )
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
            text,
            starts,
            times: Arc::default(),
            events: Arc::default(),
            raw_len,
            tail_start,
            utf16: None,
            first_owned: None,
            plugin_id: "plain".to_string(),
            day_base: crate::time::local_day_base(),
            encoding,
            missing,
            unmapped: false,
            bag: None,
            ephemeral: false,
            retired: false,
        }
    }

    pub(crate) fn bag_shared(&self) -> bool {
        self.bag.as_ref().is_some_and(|b| Arc::strong_count(b) > 1)
    }

    fn set_raw(&mut self, bytes: &[u8]) {
        self.utf16 = if self.encoding == TextEncoding::Gb18030 {
            None
        } else if bytes.starts_with(&[255, 254]) {
            Some(true)
        } else if bytes.starts_with(&[254, 255]) {
            Some(false)
        } else {
            None
        };
        self.raw_len = bytes.len() as u64;
        self.tail_start = tail_offset(bytes, self.utf16) as u64;
    }

    pub fn indexed_bytes(&self) -> u64 {
        self.raw_len
    }

    /// Detach the mapping without re-reading the file or re-parsing unchanged lines.
    pub fn unpin(&mut self) {
        if let Text::Mapped(bytes) = &self.text {
            let mut buf = String::with_capacity(bytes.len() + 65536);
            buf.push_str(std::str::from_utf8(bytes).expect("validated mapping"));
            self.text = Text::Owned(Arc::new(buf));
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
        f.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        f.take(len - start).read_to_end(&mut raw)?;
        if raw.len() as u64 != len - start {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut utf16 = self.utf16;
        if start == 0 && self.encoding != TextEncoding::Gb18030 {
            if raw.starts_with(&[255, 254]) {
                utf16 = Some(true);
            }
            if raw.starts_with(&[254, 255]) {
                utf16 = Some(false);
            }
        }
        let decoded = if let Some(le) = utf16 {
            let body = if start == 0 { &raw[2..] } else { &raw };
            let units = body
                .chunks_exact(2)
                .map(|u| {
                    if le {
                        u16::from_le_bytes([u[0], u[1]])
                    } else {
                        u16::from_be_bytes([u[0], u[1]])
                    }
                })
                .collect::<Vec<_>>();
            std::borrow::Cow::Owned(String::from_utf16_lossy(&units))
        } else if self.encoding == TextEncoding::Gb18030 {
            encoding_rs::GB18030.decode_without_bom_handling(&raw).0
        } else {
            let bytes = if start == 0 {
                raw.strip_prefix(&[239, 187, 191]).unwrap_or(&raw)
            } else {
                &raw
            };
            String::from_utf8_lossy(bytes)
        };
        let stamps = decoded
            .split_terminator('\n')
            .map(|line| plugin.timestamp(line.trim_end_matches('\r'), self.day_base))
            .collect();
        Ok(Some(AppendPatch {
            doc: self.id,
            path: self.path.clone(),
            plugin: self.plugin_id.clone(),
            old_len: self.raw_len,
            len,
            utf16,
            tail: start + tail_offset(&raw, utf16) as u64,
            text: decoded.into_owned(),
            stamps,
        }))
    }
    // Lower bound for the first physical row whose event membership may change.
    pub(crate) fn append_from(&self, patch: &AppendPatch) -> usize {
        let changed = self
            .len()
            .saturating_sub(usize::from(self.tail_start < self.raw_len));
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
                .is_some_and(|ts| ts.unwrap_or(0) > last)
            && patch.stamps.iter().flatten().is_sorted()
    }

    pub fn has_readers(&self) -> bool {
        Arc::strong_count(&self.starts) > 1
    }
    pub(crate) fn install_append(&mut self, patch: AppendPatch) -> usize {
        let dirty = self.append_from(&patch);
        let start = self.tail_start;
        self.utf16 = patch.utf16;
        let decoded = patch.text;
        self.unpin();
        let Text::Owned(text) = &mut self.text else {
            unreachable!()
        };
        let text = Arc::make_mut(text);
        let starts = Arc::make_mut(&mut self.starts);
        if start < self.raw_len && !text.ends_with('\n') {
            if let Some(last) = starts.pop() {
                text.truncate(last);
            }
        }
        let changed = starts.len();
        let offset = text.len();
        if text.capacity() - offset < decoded.len() {
            text.reserve_exact(decoded.len() + (offset / 16).clamp(65536, 8 * 1024 * 1024));
        }
        text.push_str(&decoded);
        if !decoded.is_empty() {
            starts.push(offset);
            starts.extend(
                memchr::memchr_iter(b'\n', decoded.as_bytes())
                    .map(|i| offset + i + 1)
                    .filter(|&i| i < text.len()),
            );
        }
        self.tail_start = patch.tail;
        self.raw_len = patch.len;
        let parsed = patch.stamps;
        let n = self.len();
        let times = Arc::make_mut(&mut self.times);
        times.truncate(changed);
        if times.capacity() < n {
            times.reserve_exact(n - changed + 4096);
        }
        let events = Arc::make_mut(&mut self.events);
        events.reset_tail(changed, n);
        let previous_first = self.first_owned;
        self.first_owned = self.first_owned.filter(|&i| i < changed);
        let mut last = times.last().copied().unwrap_or(0);
        for (j, stamp) in parsed.into_iter().enumerate() {
            if let Some(ts) = stamp {
                let i = changed + j;
                events.set(i);
                if self.first_owned.is_none() {
                    self.first_owned = Some(i);
                    times.fill(ts);
                }
                last = ts;
            }
            times.push(last);
        }
        events.finish_from(changed);
        if self.first_owned.is_none() && previous_first.is_some() {
            times.fill(0);
        }
        dirty.min(changed)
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
    pub(crate) fn merge_order(&self) -> Option<Vec<u32>> {
        if self.bag.is_some() || self.times.windows(2).all(|w| w[0] <= w[1]) {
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
            Text::Mapped(map) => String::from_utf8_lossy(map).into_owned(),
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
    }

    /// Following text uses owned bytes. MCAP always uses a seekable, unmapped handle.
    pub fn open_owned(
        id: DocId,
        path: impl Into<PathBuf>,
        forced: Option<TextEncoding>,
    ) -> io::Result<Self> {
        let path = path.into();
        let mut file = File::open(&path)?;
        if file.metadata()?.len() >= 8 {
            let mut magic = [0; 8];
            file.read_exact(&mut magic)?;
            file.rewind()?;
            if mcap::is_mcap(&magic) {
                return doc_from_mcap(id, path, file, &mut |_, _| true);
            }
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let (text, encoding) = if bytes.is_empty() {
            (
                Text::Owned(Arc::default()),
                forced.unwrap_or(TextEncoding::Utf8),
            )
        } else {
            decode_bytes(&bytes, forced)
        };
        let mut doc = Self::from_text(id, path, text, encoding, false);
        doc.set_raw(&bytes);
        doc.unmapped = true;
        Ok(doc)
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
        if let Some(bag) = &self.bag {
            return LineText::Cached(bag.line(line));
        }
        LineText::Plain(self.plain_line(line))
    }
    fn plain_line(&self, line: usize) -> &str {
        let bytes = self.text.bytes();
        let start = self.starts[line];
        let mut end = self.starts.get(line + 1).copied().unwrap_or(bytes.len());
        while end > start && matches!(bytes[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        // SAFETY: the buffer was validated or lossily transcoded as UTF-8, and both
        // ends of the range sit on newline boundaries.
        unsafe { std::str::from_utf8_unchecked(&bytes[start..end]) }
    }

    /// Samples the plain-text buffer only. Binary formats are detected before sniffing.
    pub fn sample_lines(&self, max: usize) -> Vec<&str> {
        (0..self.starts.len().min(max))
            .map(|i| self.plain_line(i))
            .collect()
    }

    pub fn short_name(&self) -> String {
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
        let mut times = Vec::with_capacity(n + 4096.min(n / 64));
        let mut events = Bitmap::new(n);
        let mut first = None;
        let mut last = 0;
        for i in 0..n {
            if i % 2048 == 0 && !progress(i, n) {
                return false;
            }
            if let Some(stamp) = p.timestamp(self.plain_line(i), self.day_base) {
                if first.is_none() {
                    first = Some(i);
                    times.fill(stamp);
                }
                events.set(i);
                last = stamp;
            }
            times.push(last);
        }
        events.finish();
        self.events = Arc::new(events);
        self.first_owned = first;
        self.times = Arc::new(times);
        self.plugin_id = p.id().into();
        true
    }

    pub fn set_times(&mut self, times: Vec<i64>) {
        debug_assert_eq!(times.len(), self.len());
        self.times = Arc::new(times);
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
        if let Some(bag) = &self.bag {
            return (line < bag.len()).then(|| bag.clock(line));
        }
        // An entirely untimed text file has zero-filled sort keys, not Unix epoch timestamps.
        if self.first_owned.is_none() && !self.events.is_empty() {
            return None;
        }
        self.times
            .get(line)
            .copied()
            .filter(|t| *t != crate::time::UNKNOWN)
    }

    pub fn has_times(&self) -> bool {
        self.bag.is_some()
            || self.first_owned.is_some()
            || (self.events.is_empty() && self.times.iter().any(|t| *t != crate::time::UNKNOWN))
    }
}

fn tail_offset(bytes: &[u8], utf16: Option<bool>) -> usize {
    if let Some(le) = utf16 {
        let nl = if le { [10, 0] } else { [0, 10] };
        bytes
            .chunks_exact(2)
            .rposition(|b| b == nl)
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

fn keep_mapped(bytes: &[u8], forced: Option<TextEncoding>) -> bool {
    match forced {
        Some(TextEncoding::Gb18030) => false,
        Some(TextEncoding::Utf8) | None => {
            !bytes.starts_with(&[0xEF, 0xBB, 0xBF])
                && !bytes.starts_with(&[0xFF, 0xFE])
                && !bytes.starts_with(&[0xFE, 0xFF])
                && std::str::from_utf8(bytes).is_ok()
        }
    }
}

fn decode_bytes(bytes: &[u8], forced: Option<TextEncoding>) -> (Text, TextEncoding) {
    let mut bytes = bytes;
    if forced != Some(TextEncoding::Gb18030) {
        if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            bytes = rest;
        } else if let Some(units) = decode_utf16_bom(bytes) {
            return (
                Text::Owned(Arc::new(String::from_utf16_lossy(&units))),
                TextEncoding::Utf8,
            );
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            return (Text::Owned(Arc::new(text.to_owned())), TextEncoding::Utf8);
        }
        if forced == Some(TextEncoding::Utf8) {
            return (
                Text::Owned(Arc::new(String::from_utf8_lossy(bytes).into_owned())),
                TextEncoding::Utf8,
            );
        }
    }
    decode_gb18030(bytes)
}

fn decode_gb18030(bytes: &[u8]) -> (Text, TextEncoding) {
    let encoding = encoding_rs::Encoding::for_label(b"gb18030").unwrap_or(encoding_rs::GBK);
    let (cow, _, _) = encoding.decode(bytes);
    (
        Text::Owned(Arc::new(cow.into_owned())),
        TextEncoding::Gb18030,
    )
}

fn decode_utf16_bom(bytes: &[u8]) -> Option<Vec<u16>> {
    let (rest, le) = if bytes.starts_with(&[0xFF, 0xFE]) {
        (&bytes[2..], true)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        (&bytes[2..], false)
    } else {
        return None;
    };
    let mut units = Vec::with_capacity(rest.len() / 2);
    let mut idx = 0;
    while idx + 1 < rest.len() {
        let unit = if le {
            u16::from_le_bytes([rest[idx], rest[idx + 1]])
        } else {
            u16::from_be_bytes([rest[idx], rest[idx + 1]])
        };
        units.push(unit);
        idx += 2;
    }
    Some(units)
}

fn line_starts(bytes: &[u8]) -> Vec<usize> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut starts = vec![0];
    for i in memchr::memchr_iter(b'\n', bytes) {
        if i + 1 < bytes.len() {
            starts.push(i + 1);
        }
    }
    starts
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
