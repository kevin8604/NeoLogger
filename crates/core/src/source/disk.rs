//! Rebuildable local accelerator. An invalid, stale or inaccessible cache is a miss.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    hash::{Hash, Hasher},
    io::{BufWriter, Write},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

const MAGIC: &[u8; 8] = b"NEOIDX01";
const RECORD: usize = 14;
const MAX_HEADER: usize = 8 * 1024 * 1024;
const MIN_FILE: u64 = 1024 * 1024;
static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(super) struct Identity {
    path: PathBuf,
    limit: u64,
    created: Option<SystemTime>,
    modified: SystemTime,
    crc: u32,
}
#[derive(Serialize, Deserialize)]
struct Header {
    created: Option<SystemTime>,
    modified: SystemTime,
    bytes: u64,
    crc: u32,
    codec: String,
    le: Option<bool>,
    plugin: String,
    version: u64,
    day: i64,
    modules: Vec<String>,
}
#[cfg(test)]
fn root() -> Option<PathBuf> {
    Some(std::env::temp_dir().join(format!("neo-cache-test-{}", std::process::id())))
}
#[cfg(not(test))]
fn root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("NEOLOG_TEXT_CACHE") {
        return (!dir.is_empty() && dir != "off").then(|| PathBuf::from(dir));
    }
    let dir = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(dir.join("NeoLogger").join("text-index"))
}
impl Identity {
    pub fn with_crc(mut self, crc: u32) -> Self {
        self.crc = crc;
        self
    }
    pub fn new(doc: &LogDoc, f: &File) -> Option<Self> {
        if doc.raw_len < MIN_FILE {
            return None;
        }
        let limit = std::env::var("NEOLOG_TEXT_CACHE_MB")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(512)
            .saturating_mul(1024 * 1024);
        if limit == 0 {
            return None;
        }
        let meta = f.metadata().ok()?;
        if meta.len() != doc.raw_len {
            return None;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        doc.path.canonicalize().ok()?.hash(&mut h);
        let path = root()?.join(format!("{:016x}.nli", h.finish()));
        Some(Self {
            path,
            limit,
            created: meta.created().ok(),
            modified: meta.modified().ok()?,
            crc: 0,
        })
    }
}

pub(super) fn restore(doc: &mut LogDoc, skip: usize) -> bool {
    load(doc, skip).is_some()
}
fn load(doc: &mut LogDoc, skip: usize) -> Option<()> {
    let key = doc.disk.as_ref()?;
    let f = File::open(&key.path).ok()?;
    let size = f.metadata().ok()?.len();
    if size > key.limit || size < 16 {
        return None;
    }
    // SAFETY: writers publish by rename only, never modify a mapped index.
    let map = unsafe { Mmap::map(&f).ok()? };
    let (body, footer) = map.split_at(map.len().checked_sub(4)?);
    if body.get(..8)? != MAGIC || crc32fast::hash(body).to_le_bytes() != footer {
        return None;
    }
    let len = u32::from_le_bytes(body.get(8..12)?.try_into().ok()?) as usize;
    if len > MAX_HEADER {
        return None;
    }
    let h: Header = serde_json::from_slice(body.get(12..12 + len)?).ok()?;
    let live = matches!(doc.text, Text::File(_));
    if h.bytes < MIN_FILE
        || h.bytes > doc.raw_len
        || h.created != key.created
        || h.codec != doc.encoding.id()
        || h.le != doc.utf16
        || h.modules.len() > 8190
        || h.modules.iter().any(|m| m.len() > 256)
    {
        return None;
    }
    let grow = h.bytes < doc.raw_len;
    let prefix_len = h.bytes as usize;
    let from = if grow {
        if let Text::File(file) = &doc.text {
            let mut f = file.lock().ok()?;
            f.rewind().ok()?;
            let mut reader = (&mut *f).take(h.bytes);
            let mut crc = crc32fast::Hasher::new();
            let mut tail = 0;
            let mut buf = vec![0; 1 << 20];
            let mut at = 0;
            while at < prefix_len {
                let len = buf.len().min(prefix_len - at);
                reader.read_exact(&mut buf[..len]).ok()?;
                crc.update(&buf[..len]);
                let off = tail_offset(&buf[..len], h.le);
                if off > 0 {
                    tail = at + off
                }
                at += len;
            }
            if crc.finalize() != h.crc {
                return None;
            }
            tail
        } else {
            let prefix = &doc.text.bytes()[..prefix_len];
            if crc32fast::hash(prefix) != h.crc {
                return None;
            }
            tail_offset(prefix, h.le)
        }
    } else {
        if h.modified != key.modified || h.crc != key.crc {
            return None;
        }
        prefix_len
    };
    let records = &body[12 + len..];
    let n = records.len() / RECORD;
    if n == 0 || n > prefix_len || records.len() % RECORD != 0 {
        return None;
    }
    let mut starts = Offsets::default();
    let mut events = Bitmap::new(n);
    let mut times = Times::default();
    let mut first = None;
    let mut fields = Fields::with_modules(h.modules);
    fields.reserve(n);
    let mut pos = 0usize;
    for (i, r) in records.as_chunks::<RECORD>().0.iter().enumerate() {
        let word = u32::from_le_bytes(r[..4].try_into().ok()?);
        let delta = (word & 0x7fffffff) as usize;
        pos = pos.checked_add(delta)?;
        if (i == 0 && pos != skip)
            || (i != 0 && delta == 0)
            || pos >= prefix_len
            || h.le.is_some() && !pos.is_multiple_of(2)
        {
            return None;
        }
        if pos >= from {
            break;
        }
        if live {
            if doc.starts.get(i) != Some(pos) {
                return None;
            }
        } else {
            starts.push(pos);
        }
        let stamp = (word >> 31 != 0).then(|| i64::from_le_bytes(r[4..12].try_into().unwrap()));
        record(&mut times, &mut events, &mut first, i, stamp);
        fields.push_code(u16::from_le_bytes([r[12], r[13]]));
    }
    let kept = fields.len();
    if grow && !live {
        scan(
            &doc.text.bytes()[from..],
            h.le,
            if from == 0 { skip } else { 0 },
            from,
            |x| starts.push(x),
        );
    }
    events.finish();
    if !live {
        doc.starts = Arc::new(starts);
    }
    doc.events = Arc::new(events);
    doc.times = Arc::new(times);
    doc.first_owned = first;
    doc.fields = Arc::new(fields);
    doc.indexed = Some((h.plugin, h.version, h.day, kept));
    drop(map);
    drop(f);
    if let Ok(file) = File::options().write(true).open(&key.path) {
        let _ = file.set_modified(SystemTime::now());
    }
    Some(())
}

pub(super) fn save(doc: &LogDoc) {
    let _ = write_cache(doc);
}
fn write_cache(doc: &LogDoc) -> io::Result<()> {
    let (Some(key), Some((plugin, version, day, n))) = (&doc.disk, &doc.indexed) else {
        return Ok(());
    };
    let meta = fs::metadata(&doc.path)?;
    if meta.len() != doc.raw_len
        || meta.modified()? != key.modified
        || meta.created().ok() != key.created
    {
        return Ok(());
    }
    let header = serde_json::to_vec(&Header {
        created: key.created,
        modified: key.modified,
        bytes: doc.raw_len,
        crc: key.crc,
        codec: doc.encoding.id().into(),
        le: doc.utf16,
        plugin: plugin.clone(),
        version: *version,
        day: *day,
        modules: doc.fields.modules.clone(),
    })?;
    if header.len() > MAX_HEADER
        || (*n as u64) * RECORD as u64 + 16 + header.len() as u64 > key.limit
    {
        return Ok(());
    }
    let root = key.path.parent().unwrap();
    fs::create_dir_all(root)?;
    let temp = key.path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let file = File::options().create_new(true).write(true).open(&temp)?;
    let result = (|| -> io::Result<()> {
        let mut out = BufWriter::with_capacity(128 * 1024, file);
        let mut crc = crc32fast::Hasher::new();
        let mut buf = Vec::with_capacity(65536);
        buf.extend(MAGIC);
        buf.extend((header.len() as u32).to_le_bytes());
        buf.extend(header);
        let mut last = 0;
        for (i, start) in doc.starts.iter().enumerate() {
            let diff = start - last;
            if diff > 0x7fffffff {
                return Err(io::ErrorKind::InvalidData.into());
            }
            last = start;
            let event = doc.events.get(i);
            buf.extend((diff as u32 | ((event as u32) << 31)).to_le_bytes());
            buf.extend(doc.times.get(i).unwrap_or(0).to_le_bytes());
            buf.extend(doc.fields.code(i).unwrap().to_le_bytes());
            if buf.len() >= 64000 {
                crc.update(&buf);
                out.write_all(&buf)?;
                buf.clear();
            }
        }
        crc.update(&buf);
        out.write_all(&buf)?;
        out.write_all(&crc.finalize().to_le_bytes())?;
        out.flush()?;
        drop(out);
        fs::rename(&temp, &key.path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    } else {
        prune(root, key.limit)
    }
    result
}
fn prune(root: &std::path::Path, limit: u64) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "nli")
            || !path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        total = total.saturating_add(meta.len());
        files.push((meta.modified().ok(), path, meta.len()));
    }
    files.sort_unstable();
    for (_, path, len) in files {
        if total <= limit {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plugin::LogPlugin, Severity};
    struct Parser(AtomicU64, u64);
    impl LogPlugin for Parser {
        fn id(&self) -> &str {
            "count"
        }
        fn name(&self) -> &str {
            "count"
        }
        fn sniff(&self, _: &std::path::Path, _: &[&str]) -> f32 {
            1.
        }
        fn index_version(&self) -> Option<u64> {
            Some(self.1)
        }
        fn timestamp(&self, line: &str, day: i64) -> Option<i64> {
            self.0.fetch_add(1, Ordering::Relaxed);
            line.starts_with("ERROR").then_some(day + line.len() as i64)
        }
        fn module<'a>(&self, line: &'a str) -> Option<&'a str> {
            line.split_whitespace().nth(1)
        }
    }
    #[test]
    fn reuse_resume_and_reject_stale_or_corrupt() {
        let root = root().unwrap();
        fs::create_dir_all(&root).unwrap();
        let path = root.join("cached.log");
        let mut content = "ERROR unit message\n    frame\n".repeat(40000);
        content.push_str("ERR");
        fs::write(&path, &content).unwrap();
        let mut p = Parser(AtomicU64::new(0), 1);
        let open = |p: &Parser, live: bool, day| {
            p.0.store(0, Ordering::Relaxed);
            let mut doc = if live {
                LogDoc::open_owned(0, &path, None)
            } else {
                LogDoc::open(0, &path)
            }
            .unwrap();
            doc.day_base = day;
            assert!(doc.index_times(p, |_, _| true));
            doc
        };
        let a = open(&p, false, 100);
        assert_eq!(p.0.load(Ordering::Relaxed), 80001);
        let cache = a.disk.as_ref().unwrap().path.clone();
        assert!(cache.exists());
        drop(a);
        let b = open(&p, false, 100);
        assert_eq!(p.0.load(Ordering::Relaxed), 0);
        assert_eq!(
            b.indexed_fields(0),
            Some((Some(Severity::Error), Some("unit")))
        );
        assert_eq!(b.time_at(1), Some(118));
        assert_eq!(b.event_bounds(1), (0, 2));
        drop(b);
        for (live, suffix, parsed) in [(true, "OR one\n", 1), (false, "ERROR two\n  frame\n", 2)] {
            File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(suffix.as_bytes())
                .unwrap();
            let doc = open(&p, live, 100);
            assert_eq!(p.0.load(Ordering::Relaxed), parsed);
            assert_eq!(&*doc.line_text(80000), "ERROR one");
            assert_eq!(doc.time_at(80000), Some(109));
            assert_eq!(doc.event_bounds(80000), (80000, 80001));
        }
        drop(open(&p, true, 101));
        assert_eq!(p.0.load(Ordering::Relaxed), 80003);
        p.1 = 2;
        drop(open(&p, false, 101));
        assert_eq!(p.0.load(Ordering::Relaxed), 80003);
        let mut f = File::options().write(true).open(&path).unwrap();
        let modified = f.metadata().unwrap().modified().unwrap();
        f.seek(SeekFrom::Start(29 * 10000)).unwrap();
        f.write_all(b"OTHER").unwrap();
        f.set_modified(modified).unwrap();
        drop(f);
        let d = open(&p, false, 101);
        assert_eq!(p.0.load(Ordering::Relaxed), 80003);
        assert_eq!(d.event_bounds(20000), (19998, 20002));
        drop(d);
        fs::write(&cache, b"NEOIDX01broken-cache").unwrap();
        drop(open(&p, false, 101));
        assert_eq!(p.0.load(Ordering::Relaxed), 80003);
        fs::remove_file(path).unwrap();
        fs::remove_file(cache).unwrap();
    }

    #[test]
    fn lru_only_prunes_index_names() {
        let dir = root().unwrap().join("evict");
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("aaaaaaaaaaaaaaaa.nli");
        let new = dir.join("bbbbbbbbbbbbbbbb.nli");
        let other = dir.join("mylog.nli");
        for p in [&old, &new, &other] {
            fs::write(p, b"x").unwrap()
        }
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100))
            .unwrap();
        prune(&dir, 1);
        assert!(!old.exists() && new.exists() && other.exists());
        fs::remove_file(new).unwrap();
        fs::remove_file(other).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
