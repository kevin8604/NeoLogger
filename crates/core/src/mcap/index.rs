//! Per-user, replaceable MCAP index. The cache never owns the recording.
//! Small dictionaries use JSON. Slot blocks use little-endian values and
//! independent Zstd compression so opening does not need a second full index.
use super::*;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

// Bump for changes in parsing semantics as well as layout.
const FORMAT: &[u8; 8] = b"NEOMCI02";
const BLOCK: usize = 4096;
const LIMIT: usize = 32 << 20;
const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

fn cache_path(path: &Path) -> Option<PathBuf> {
    let base = if let Some(dir) = std::env::var_os("NEOLOG_MCAP_CACHE") {
        if dir.is_empty() || dir == "off" {
            return None;
        }
        PathBuf::from(dir)
    } else {
        let dir = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))?;
        dir.join("NeoLogger").join("mcap")
    };
    let mut key = DefaultHasher::new();
    fs::canonicalize(path).ok()?.hash(&mut key);
    Some(base.join(format!("{:016x}.mci", key.finish())))
}

impl McapBag {
    // Sample at bounded cost, including the footer. Check the same handle
    // again before publishing so a rotation cannot mix two generations.
    fn fingerprint(&self) -> Option<u64> {
        let Storage::File { reader, len } = &self.storage else {
            return None;
        };
        let stat = reader.lock().unwrap().0.get_ref().metadata().ok()?;
        if stat.len() != *len {
            return None;
        }
        let mut key = DefaultHasher::new();
        len.hash(&mut key);
        stat.modified().ok()?.hash(&mut key);
        stat.created().ok().hash(&mut key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (stat.dev(), stat.ino(), stat.ctime(), stat.ctime_nsec()).hash(&mut key);
        }
        let mut buf = [0; 4096];
        let width = (*len).min(buf.len() as u64);
        let span = len - width;
        for i in 0..=8 {
            let at = if i == 8 { span } else { span / 8 * i };
            self.storage.read(at, &mut buf[..width as usize]).ok()?;
            key.write(&buf[..width as usize]);
            if span == 0 {
                break;
            }
        }
        Some(key.finish())
    }

    pub(super) fn open_indexed(
        self,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        self.open_cached(cache_path(path).as_deref(), progress)
    }

    pub(super) fn open_cached(
        mut self,
        cache: Option<&Path>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        let size = self.storage.len();
        if !progress(0, size) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let target = cache.and_then(|path| self.fingerprint().map(|key| (path, key)));
        if let Some((path, key)) = target {
            if let Ok(file) = File::open(path) {
                match self.restore(file, key, progress) {
                    Ok(()) if self.fingerprint() == Some(key) => {
                        self.index_status = "已复用本地索引";
                        return Ok(self);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                    _ => self = Self::empty(self.storage),
                }
            }
        }
        self.index_more(MAGIC.len() as u64, progress)?;
        self.index_status = "内存索引";
        if self.catalog.error.is_none() && self.consumed == size && !self.is_empty() {
            if let Some((path, key)) = target {
                match self.persist(path, key, progress) {
                    Ok(()) => self.index_status = "已新建本地索引",
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
                    Err(_) => self.index_status = "内存索引 · 未写入缓存",
                }
            }
        }
        Ok(self)
    }

    fn persist(
        &self,
        path: &Path,
        key: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        fs::create_dir_all(path.parent().ok_or(INVALID)?)?;
        let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), self.generation));
        let file = File::create_new(&tmp)?;
        let result = (|| {
            let mut out = BufWriter::new(file);
            out.write_all(FORMAT)?;
            out.write_all(&key.to_le_bytes())?;
            let tables = serde_json::to_vec(&(
                &self.channels,
                &self.channel_ids,
                &self.schemas,
                &self.schema_channels,
                &self.chunks,
                &self.field_names,
                &self.nodes,
                &self.catalog,
                self.deferred_chunks,
            ))?;
            write_block(&mut out, &tables)?;
            let mut buf = Vec::with_capacity(BLOCK * 64);
            for slots in self.slots.chunks(BLOCK) {
                if !progress(self.consumed, self.consumed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                buf.clear();
                for slot in slots {
                    slot.encode(&mut buf)?;
                }
                write_block(&mut out, &buf)?;
            }
            out.flush()?;
            drop(out);
            if self.fingerprint() != Some(key) {
                return Err(INVALID.into());
            }
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    fn restore(
        &mut self,
        file: File,
        key: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut input = BufReader::new(file);
        let mut header = [0; 16];
        input.read_exact(&mut header)?;
        if &header[..8] != FORMAT || header[8..] != key.to_le_bytes() {
            return Err(INVALID.into());
        }
        (
            self.channels,
            self.channel_ids,
            self.schemas,
            self.schema_channels,
            self.chunks,
            self.field_names,
            self.nodes,
            self.catalog,
            self.deferred_chunks,
        ) = serde_json::from_slice(&read_block(&mut input)?)?;
        let count = self.catalog.message_lines;
        let size = self.storage.len();
        if count == 0
            || count > u32::MAX as usize
            || self.catalog.consumed != size
            || self.catalog.error.is_some()
            || self.nodes.is_empty()
            || self
                .channel_ids
                .values()
                .any(|&id| id as usize >= self.channels.len())
            || self.chunks.iter().any(|c| !in_file(size, c.at, c.len))
            || self.deferred_chunks > self.chunks.len()
        {
            return Err(INVALID.into());
        }
        for start in (0..count).step_by(BLOCK) {
            if !progress(start as u64, count as u64) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let data = read_block(&mut input)?;
            let mut buf = data.as_slice();
            for id in start..(start + BLOCK).min(count) {
                let slot = self.decode_slot(&mut buf).ok_or(INVALID)?;
                let topic = &self.channels[slot.channel as usize].topic;
                if let Some(ids) = self.topic_lines.get_mut(topic) {
                    ids.push(id as u32);
                } else {
                    self.topic_lines.insert(topic.clone(), vec![id as u32]);
                }
                self.slots.push(slot);
            }
            if !buf.is_empty() {
                return Err(INVALID.into());
            }
        }
        if input.read(&mut [0])? != 0 {
            return Err(INVALID.into());
        }
        self.finish_stats();
        self.consumed = size;
        Ok(())
    }

    fn decode_slot(&self, buf: &mut &[u8]) -> Option<Slot> {
        let log_ns = take_u64(buf)?.try_into().ok()?;
        let stamp_ns = take_u64(buf)?.try_into().ok()?;
        let publish_ns = take_u64(buf)?.try_into().ok()?;
        let channel = take_u32(buf)?;
        let node = take_u16(buf)?;
        self.channels.get(channel as usize)?;
        self.nodes.get(node as usize)?;
        let level = buf.first()? & 127;
        let log_like = buf[0] & 128 != 0;
        let tag = *buf.get(1)?;
        *buf = &buf[2..];
        let loc = match tag {
            0..=2 => {
                let at = take_u64(buf)?;
                let len = take_u32(buf)?;
                if !in_file(self.storage.len(), at, len) {
                    return None;
                }
                match tag {
                    0 => Loc::MessageFile { at, len },
                    1 => Loc::Attachment { at, len },
                    _ => Loc::Metadata { at, len },
                }
            }
            3 | 4 => {
                let chunk = take_u32(buf)?;
                self.chunks.get(chunk as usize)?;
                let at = take_u32(buf)?;
                if at as usize >= MAX_RECORD {
                    return None;
                }
                if tag == 3 {
                    let len = take_u32(buf)?;
                    if len as usize > MAX_RECORD - at as usize {
                        return None;
                    }
                    Loc::MessageChunk { chunk, at, len }
                } else {
                    let channel_id = take_u16(buf)?;
                    self.schema_channels.get(&channel_id)?;
                    Loc::Indexed {
                        chunk,
                        at,
                        channel_id,
                    }
                }
            }
            _ => return None,
        };
        let count = take_u16(buf)? as usize;
        if count > buf.len() / 10 {
            return None;
        }
        let mut nums = Vec::with_capacity(count);
        for _ in 0..count {
            let id = take_u16(buf)?;
            self.field_names.get(id as usize)?;
            let value = f64::from_bits(take_u64(buf)?);
            if !value.is_finite() {
                return None;
            }
            nums.push((id, value));
        }
        Some(Slot {
            log_ns,
            stamp_ns,
            publish_ns,
            channel,
            node,
            level,
            log_like,
            loc,
            nums: nums.into_boxed_slice(),
        })
    }
}

fn in_file(size: u64, at: u64, len: u32) -> bool {
    at >= 8
        && len as usize <= MAX_RECORD
        && at.checked_add(len as u64).is_some_and(|end| end <= size)
}

impl Slot {
    fn encode(&self, out: &mut Vec<u8>) -> io::Result<()> {
        for ns in [self.log_ns, self.stamp_ns, self.publish_ns] {
            out.extend(ns.to_le_bytes());
        }
        out.extend(self.channel.to_le_bytes());
        out.extend(self.node.to_le_bytes());
        out.push(self.level | (u8::from(self.log_like) << 7));
        match self.loc {
            Loc::MessageFile { at, len }
            | Loc::Attachment { at, len }
            | Loc::Metadata { at, len } => {
                out.push(match self.loc {
                    Loc::MessageFile { .. } => 0,
                    Loc::Attachment { .. } => 1,
                    _ => 2,
                });
                out.extend(at.to_le_bytes());
                out.extend(len.to_le_bytes());
            }
            Loc::MessageChunk { chunk, at, len } => {
                out.push(3);
                out.extend(chunk.to_le_bytes());
                out.extend(at.to_le_bytes());
                out.extend(len.to_le_bytes());
            }
            Loc::Indexed {
                chunk,
                at,
                channel_id,
            } => {
                out.push(4);
                out.extend(chunk.to_le_bytes());
                out.extend(at.to_le_bytes());
                out.extend(channel_id.to_le_bytes());
            }
            Loc::Note(_) => return Err(INVALID.into()),
        }
        let n = u16::try_from(self.nums.len()).map_err(|_| INVALID)?;
        out.extend(n.to_le_bytes());
        for &(id, v) in &self.nums {
            out.extend(id.to_le_bytes());
            out.extend(v.to_le_bytes());
        }
        if out.len() > LIMIT {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

fn write_block(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > LIMIT {
        return Err(INVALID.into());
    }
    let compressed = zstd::bulk::compress(data, 1)?;
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(&(compressed.len() as u32).to_le_bytes())?;
    out.write_all(&crc32fast::hash(data).to_le_bytes())?;
    out.write_all(&compressed)
}

fn read_block(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 12];
    input.read_exact(&mut header)?;
    let mut bytes = &header[..];
    let size = take_u32(&mut bytes).unwrap() as usize;
    let stored = take_u32(&mut bytes).unwrap() as usize;
    let crc = take_u32(&mut bytes).unwrap();
    if size > LIMIT || stored > LIMIT + (1 << 20) {
        return Err(INVALID.into());
    }
    let mut data = vec![0; stored];
    input.read_exact(&mut data)?;
    let raw = zstd::bulk::decompress(&data, size)?;
    if raw.len() != size || crc32fast::hash(&raw) != crc {
        return Err(INVALID.into());
    }
    Ok(raw)
}
