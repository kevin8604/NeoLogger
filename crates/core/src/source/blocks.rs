use super::*;
use std::collections::HashMap;
use std::sync::Mutex;

const BLOCK: usize = 64 * 1024;
pub struct Decoded {
    pub(super) text: String,
    starts: Vec<usize>,
    first: usize,
}
impl Decoded {
    fn cost(&self) -> usize {
        self.text.capacity() + self.starts.capacity() * size_of::<usize>() + size_of::<Self>()
    }
    fn line<'a>(self: Arc<Self>, i: usize) -> LineText<'a> {
        let j = i - self.first;
        let Some(&a) = self.starts.get(j) else {
            return LineText::Plain("");
        };
        let b = self.starts.get(j + 1).copied().unwrap_or(self.text.len());
        LineText::Block(self, a..b)
    }
}

#[derive(Default)]
struct Lru {
    entries: HashMap<(usize, bool), (u64, Arc<Decoded>)>,
    used: usize,
    clock: u64,
}
pub(super) struct Blocks {
    state: Mutex<Lru>,
    budget: usize,
}
impl Default for Blocks {
    fn default() -> Self {
        let mb = std::env::var("NEOLOG_DECODE_MB")
            .ok()
            .and_then(|x| x.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 512);
        Self {
            state: Mutex::default(),
            budget: mb * 1024 * 1024,
        }
    }
}

pub(super) fn codec(
    bytes: &[u8],
    forced: Option<TextEncoding>,
) -> (TextEncoding, Option<bool>, usize) {
    if forced == Some(TextEncoding::Gb18030) {
        return (TextEncoding::Gb18030, None, 0);
    }
    for (bom, le) in [([255, 254], true), ([254, 255], false)] {
        if bytes.starts_with(&bom) {
            return (TextEncoding::Utf8, Some(le), 2);
        }
    }
    let skip = if bytes.starts_with(&[239, 187, 191]) {
        3
    } else {
        0
    };
    let encoding = if forced.is_some() || skip != 0 || std::str::from_utf8(bytes).is_ok() {
        TextEncoding::Utf8
    } else {
        TextEncoding::Gb18030
    };
    (encoding, None, skip)
}
pub(super) fn decode(bytes: &[u8], enc: TextEncoding, le: Option<bool>) -> String {
    if let Some(le) = le {
        let codec = if le {
            encoding_rs::UTF_16LE
        } else {
            encoding_rs::UTF_16BE
        };
        return codec
            .decode_without_bom_handling(&bytes[..bytes.len() & !1])
            .0
            .into_owned();
    }
    if enc == TextEncoding::Gb18030 {
        encoding_rs::GB18030
            .decode_without_bom_handling(bytes)
            .0
            .into_owned()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

// A line belongs to the block containing its first raw byte. Long lines
// extend past the boundary, so no multibyte code point is split.
impl LogDoc {
    pub(super) fn block_line(&self, i: usize, start: usize) -> io::Result<LineText<'_>> {
        // Keep a very long line separate. Otherwise every short line before it
        // could trigger another oversized decode that exceeds the LRU budget.
        let end_at = |row| self.starts.get(row).unwrap_or(self.raw_len as usize);
        let long = end_at(i + 1) - start > BLOCK;
        let key = (start / BLOCK, long);
        {
            let mut lru = self.blocks.state.lock().unwrap();
            lru.clock += 1;
            let now = lru.clock;
            if let Some((age, data)) = lru.entries.get_mut(&key) {
                *age = now;
                return Ok(data.clone().line(i));
            }
        }
        let mut first = i;
        let mut last = i + 1;
        if !long {
            while first > 0 && end_at(first - 1) / BLOCK == key.0 {
                first -= 1
            }
            while last < self.len()
                && end_at(last) / BLOCK == key.0
                && end_at(last + 1) - end_at(last) <= BLOCK
            {
                last += 1
            }
        }
        let a = self.starts.get(first).unwrap();
        let b = self.starts.get(last).unwrap_or(self.raw_len as usize);
        let text = match &self.text {
            Text::File(f) => {
                let mut raw = vec![0; b - a];
                let mut file = f.lock().unwrap();
                file.seek(SeekFrom::Start(a as u64))?;
                file.read_exact(&mut raw)?;
                drop(file);
                decode(&raw, self.encoding, self.utf16)
            }
            _ => decode(&self.text.bytes()[a..b], self.encoding, self.utf16),
        };
        // A terminated block also stores the end offset after the final LF.
        // Reserve the sentinel so the final push cannot double the allocation.
        let mut starts = Vec::with_capacity(last - first + 1);
        starts.push(0);
        starts.extend(memchr::memchr_iter(b'\n', text.as_bytes()).map(|x| x + 1));
        let data = Arc::new(Decoded {
            text,
            starts,
            first,
        });
        let cost = data.cost();
        if cost <= self.blocks.budget {
            let mut lru = self.blocks.state.lock().unwrap();
            let now = lru.clock;
            if !lru.entries.contains_key(&key) {
                while lru.used + cost > self.blocks.budget {
                    let oldest = *lru.entries.iter().min_by_key(|(_, x)| x.0).unwrap().0;
                    lru.used -= lru.entries.remove(&oldest).unwrap().1.cost();
                }
                lru.entries.insert(key, (now, data.clone()));
                lru.used += cost;
            }
        }
        Ok(data.line(i))
    }
}
pub(super) fn scan(
    bytes: &[u8],
    le: Option<bool>,
    skip: usize,
    base: usize,
    mut add: impl FnMut(usize),
) {
    let end = if le.is_some() {
        bytes.len() & !1
    } else {
        bytes.len()
    };
    if end <= skip {
        return;
    }
    add(base + skip);
    for i in memchr::memchr_iter(b'\n', &bytes[..end]) {
        let next = match le {
            None => i + 1,
            Some(true) if i % 2 == 0 && bytes[i + 1] == 0 => i + 2,
            Some(false) if i % 2 == 1 && bytes[i - 1] == 0 => i + 1,
            _ => continue,
        };
        if next < end {
            add(base + next)
        }
    }
}

/// Scan a live file with bounded reads. Even the initial scan must not pin a
/// Windows file mapping while the writer is trying to truncate it.
impl LogDoc {
    pub fn open_follow_progress(
        id: DocId,
        path: impl Into<PathBuf>,
        forced: Option<TextEncoding>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        let path = path.into();
        if Self::compressed(&path) {
            return Self::open_member(id, &path, None, forced, progress);
        }
        let mut file = File::open(&path)?;
        let size =
            usize::try_from(file.metadata()?.len()).map_err(|_| io::ErrorKind::InvalidData)?;
        let mut head = [0u8; 8];
        let head = &mut head[..size.min(8)];
        file.read_exact(head)?;
        file.rewind()?;
        if mcap::is_mcap(head) {
            return doc_from_mcap(id, path, file, progress);
        }
        let (mut enc, le, skip) = codec(head, Some(forced.unwrap_or(TextEncoding::Utf8)));
        let mut doc = Self::from_text(id, path, Text::Owned(Arc::default()), enc, false);
        doc.raw_len = size as u64;
        let key = disk::Identity::new(&doc, &file);
        let mut check = forced.is_none() && le.is_none() && skip == 0;
        let mut starts = Offsets::default();
        let end = if le.is_some() { size & !1 } else { size };
        if end > skip {
            starts.push(skip)
        }
        let mut buf = vec![0u8; size.min(1 << 20) + 4];
        let mut carry = 0;
        let mut crc = crc32fast::Hasher::new();
        let mut tail = 0;
        for at in (0..size).step_by(1 << 20) {
            if !progress(at as u64, size as u64) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = (size - at).min(1 << 20);
            let chunk = &mut buf[carry..carry + n];
            file.read_exact(chunk)?;
            if key.is_some() {
                crc.update(chunk)
            }
            let len = if le.is_some() { n & !1 } else { n };
            for j in memchr::memchr_iter(b'\n', &chunk[..len]) {
                let next = match le {
                    None => j + 1,
                    Some(true) if j % 2 == 0 && chunk[j + 1] == 0 => j + 2,
                    Some(false) if j % 2 == 1 && chunk[j - 1] == 0 => j + 1,
                    _ => continue,
                };
                tail = at + next;
                if tail < end {
                    starts.push(tail)
                }
            }
            if check {
                let total = n + carry;
                match std::str::from_utf8(&buf[..total]) {
                    Ok(_) => carry = 0,
                    Err(e) if e.error_len().is_none() && at + n < size => {
                        carry = total - e.valid_up_to();
                        buf.copy_within(e.valid_up_to()..total, 0);
                    }
                    Err(_) => {
                        enc = TextEncoding::Gb18030;
                        check = false;
                        carry = 0;
                    }
                }
            }
        }
        doc.text = Text::File(Arc::new(Mutex::new(file)));
        doc.unmapped = true;
        doc.utf16 = le;
        doc.tail_start = tail as u64;
        doc.encoding = enc;
        doc.starts = Arc::new(starts);
        doc.disk = key.map(|k| k.with_crc(crc.finalize()));
        disk::restore(&mut doc, skip);
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eviction_keeps_borrowed_rows_and_isolates_oversized_lines() {
        let path = std::env::temp_dir().join(format!("neolog-blocks-{}.log", std::process::id()));
        let body = format!(
            "first\n{}\n{}",
            "a".repeat(BLOCK * 4),
            "tail\n".repeat(60000)
        );
        let mut out = File::create_new(&path).unwrap();
        std::io::Write::write_all(&mut out, body.as_bytes()).unwrap();
        drop(out);
        let mut doc = LogDoc::open_owned(0, &path, None).unwrap();
        let budget = BLOCK * 3;
        Arc::get_mut(&mut doc.blocks).unwrap().budget = budget;
        let held = doc.line_text(0);
        assert_eq!(doc.line_text(1).len(), BLOCK * 4);
        for i in (2..doc.len()).step_by(512) {
            assert_eq!(&*doc.line_text(i), "tail")
        }
        let lru = doc.blocks.state.lock().unwrap();
        assert!(lru.used <= budget && !lru.entries.contains_key(&(0, false)));
        assert_eq!(&*held, "first");
        drop(lru);
        drop(held);
        drop(doc);
        std::fs::remove_file(path).unwrap();
    }
}
