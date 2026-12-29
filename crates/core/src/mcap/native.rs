//! Fast cold open for opaque binary channels. MCAP Message Index contains
//! log_time and offset, but not publish_time, level, or payload fields.
//! Never defer a chunk when doing so could omit an indexed field.
use super::*;

const MAX_INDEX: usize = 32 << 20;

#[derive(Default)]
pub(super) struct Summary {
    chunks: HashMap<u64, Hint>,
    pub(super) messages: Option<u64>,
}

struct Hint {
    length: u64,
    index_len: usize,
    offsets: BTreeMap<u16, u64>,
    compression: String,
    raw: u64,
    compressed: u64,
    first: u64,
    last: u64,
}

fn record<'a>(bytes: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let op = *bytes.first()?;
    *bytes = &bytes[1..];
    Some((op, take_bytes_u64(bytes)?))
}

pub(super) fn message_at(raw: &[u8], at: u32, id: u16, ns: i64) -> Option<&[u8]> {
    let (op, body) = record(&mut raw.get(at as usize..)?)?;
    let mut head = body;
    if op != 5 || take_u16(&mut head)? != id {
        return None;
    }
    take_u32(&mut head)?;
    if u64_ns(take_u64(&mut head)?) != ns {
        return None;
    }
    take_u64(&mut head)?;
    Some(body)
}

impl Summary {
    pub(super) fn load(bag: &mut McapBag) -> Option<Self> {
        let footer_at = bag.storage.len().checked_sub(37)?;
        let mut footer = [0; 37];
        bag.storage.read(footer_at, &mut footer).ok()?;
        let mut tail = &footer[..];
        let (op, mut fields) = record(&mut tail)?;
        if op != 2 || tail != MAGIC {
            return None;
        }
        let start = take_u64(&mut fields)?;
        let offsets = take_u64(&mut fields)?;
        let crc = take_u32(&mut fields)?;
        let size = usize::try_from(footer_at.checked_sub(start)?).ok()?;
        if start < 8
            || size > MAX_INDEX
            || (offsets != 0 && !(start..=footer_at).contains(&offsets))
        {
            return None;
        }
        let mut data = vec![0; size];
        bag.storage.read(start, &mut data).ok()?;
        if crc != 0 {
            let mut check = crc32fast::Hasher::new();
            check.update(&data);
            check.update(&footer[..25]);
            if check.finalize() != crc {
                return None;
            }
        }
        let mut schemas = BTreeMap::new();
        let mut channels = BTreeMap::new();
        let mut summary = Self::default();
        let mut bytes = &data[..];
        while !bytes.is_empty() {
            let (op, body) = record(&mut bytes)?;
            match op {
                3 => {
                    let (id, schema) = parse_schema(body)?;
                    schemas.insert(id, schema);
                }
                4 => {
                    let (id, channel) = parse_channel(body)?;
                    channels.insert(id, channel);
                }
                8 => {
                    if let Some((at, hint)) = Hint::parse(body) {
                        summary.chunks.insert(at, hint);
                    }
                }
                0x0b => summary.messages = Some(take_u64(&mut &body[..])?),
                _ => {}
            }
        }
        if summary.chunks.is_empty() || channels.is_empty() {
            return None;
        }
        bag.schemas = schemas;
        for (id, channel) in channels {
            bag.remember_channel(id, channel);
        }
        Some(summary)
    }

    pub(super) fn defer(&self, bag: &mut McapBag, start: u64, end: u64) -> Option<u64> {
        let hint = self.chunks.get(&start.checked_sub(9)?)?;
        if hint.length != end - start + 9 || hint.index_len == 0 {
            return None;
        }
        let next = end.checked_add(hint.index_len as u64)?;
        if next > bag.storage.len() {
            return None;
        }
        let mut head = [0; 44]; // longest supported compression name is "zstd"
        bag.storage.read(start, &mut head).ok()?;
        let mut fields = &head[..];
        if take_u64(&mut fields)? != hint.first
            || take_u64(&mut fields)? != hint.last
            || take_u64(&mut fields)? != hint.raw
        {
            return None;
        }
        take_u32(&mut fields)?;
        if take_string(&mut fields)? != hint.compression
            || take_u64(&mut fields)? != hint.compressed
            || hint.compressed != (end - start).checked_sub((head.len() - fields.len()) as u64)?
        {
            return None;
        }
        for id in hint.offsets.keys() {
            let rec = bag.schema_channels.get(id)?;
            if !matches!(
                rec.encoding.as_str(),
                "cdr" | "cdr2" | "xcdr2" | "protobuf" | "ros1"
            ) {
                return None;
            }
            if rec.schema_id != 0 {
                let schema = bag.schemas.get(&rec.schema_id)?;
                let name = schema.name.to_ascii_lowercase();
                if name.contains("log")
                    || name.contains("image")
                    || schema.encoding.eq_ignore_ascii_case("jsonschema")
                {
                    return None;
                }
            }
        }
        let mut data = vec![0; hint.index_len];
        bag.storage.read(end, &mut data).ok()?;
        let mut bytes = &data[..];
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut first = u64::MAX;
        let mut last = 0;
        while !bytes.is_empty() {
            let pos = next - bytes.len() as u64;
            let (op, mut index) = record(&mut bytes)?;
            let id = take_u16(&mut index)?;
            if op != 7 || hint.offsets.get(&id) != Some(&pos) || !seen.insert(id) {
                return None;
            }
            let len = take_u32(&mut index)? as usize;
            if len != index.len() || len == 0 || !len.is_multiple_of(16) {
                return None;
            }
            while !index.is_empty() {
                let ns = take_u64(&mut index)?;
                let at = take_u64(&mut index)?;
                if at.checked_add(31)? > hint.raw {
                    return None;
                }
                first = first.min(ns);
                last = last.max(ns);
                entries.push((at as u32, id, u64_ns(ns)));
            }
        }
        if seen.len() != hint.offsets.len() || first != hint.first || last != hint.last {
            return None;
        }
        entries.sort_unstable_by_key(|entry| entry.0);
        if entries.windows(2).any(|pair| pair[1].0 - pair[0].0 < 31) {
            return None;
        }

        // All fallible checks precede publication. A bad hint leaves the normal
        // parser positioned at this chunk, with no partial slots to duplicate.
        let chunk = bag.chunks.len() as u32;
        bag.chunks.push(ChunkMeta {
            at: start,
            len: (end - start) as u32,
            compression: hint.compression.clone(),
        });
        bag.deferred_chunks += 1;
        let mut templates = HashMap::new();
        for (at, channel_id, log_ns) in entries {
            let message = templates.entry(channel_id).or_insert_with(|| {
                let ch = &bag.channels[bag.channel_ids[&channel_id] as usize];
                Built {
                    channel_id: Some(channel_id),
                    order: 0,
                    log_ns: 0,
                    stamp_ns: 0,
                    level: "INFO".into(),
                    topic: ch.topic.clone(),
                    schema: ch.schema.clone(),
                    log_like: false,
                    node: ch.node.clone(),
                    publish_ns: 0,
                    fields: Vec::new(),
                    body: String::new(),
                }
            });
            message.log_ns = log_ns;
            message.order = log_ns;
            bag.push_built(
                message,
                Loc::Indexed {
                    chunk,
                    at,
                    channel_id,
                },
            );
        }
        Some(next)
    }
}

impl Hint {
    fn parse(mut body: &[u8]) -> Option<(u64, Self)> {
        let first = take_u64(&mut body)?;
        let last = take_u64(&mut body)?;
        let at = take_u64(&mut body)?;
        let length = take_u64(&mut body)?;
        let map = take_u32(&mut body)? as usize;
        if map == 0 || !map.is_multiple_of(10) || map > body.len() {
            return None;
        }
        let mut offsets = BTreeMap::new();
        for _ in 0..map / 10 {
            let id = take_u16(&mut body)?;
            if offsets.insert(id, take_u64(&mut body)?).is_some() {
                return None;
            }
        }
        let index_len = usize::try_from(take_u64(&mut body)?).ok()?;
        let compression = take_string(&mut body)?;
        let compressed = take_u64(&mut body)?;
        let raw = take_u64(&mut body)?;
        if index_len > MAX_INDEX
            || raw > MAX_RECORD as u64
            || !matches!(compression.as_str(), "lz4" | "zstd")
        {
            return None;
        }
        Some((
            at,
            Self {
                length,
                index_len,
                offsets,
                compression,
                raw,
                compressed,
                first,
                last,
            },
        ))
    }
}
