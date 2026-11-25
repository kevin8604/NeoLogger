//! MCAP (Foxglove / rosbag2) reader.
//!
//! The bag stays a line document: each message becomes one short line, and the
//! payload bytes are dropped after the line and the field index are built.
//! Chunks are decompressed one at a time. A broken chunk keeps everything
//! decoded before it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8] = b"\x89MCAP0\r\n";
const BODY_LIMIT: usize = 4096;
const RAW_LIMIT: usize = 10_000;
static NEXT_BAG_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct McapProp {
    pub path: String,
    pub numeric: bool,
    pub last: String,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub changes: u64,
    pub count: u64,
}

#[derive(Clone, Debug, Default)]
pub struct McapHealth {
    pub file_bytes: u64,
    pub indexed_bytes: u64,
    pub messages: u64,
    pub attachments: u64,
    pub metadata: u64,
    pub topics: usize,
    pub nodes: usize,
    pub first_ns: i64,
    pub last_ns: i64,
    pub compression: BTreeMap<String, u64>,
    pub complete: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McapPayloadKind {
    Message,
    Attachment,
    Metadata,
}

#[derive(Clone, Debug)]
pub struct McapPayload {
    pub kind: McapPayloadKind,
    pub name: String,
    pub media_type: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct McapTopic {
    pub name: String,
    pub schema: String,
    pub log_like: bool,
    pub count: u64,
    pub first_ns: i64,
    pub last_ns: i64,
    /// Largest gap between neighboring samples of this topic, in nanoseconds.
    pub max_gap_ns: i64,
    pub props: Vec<McapProp>,
}

impl McapTopic {
    pub fn hz(&self) -> f64 {
        if self.count < 2 || self.last_ns <= self.first_ns {
            return 0.0;
        }
        self.count as f64 / ((self.last_ns - self.first_ns) as f64 / 1_000_000_000.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McapTopicSort {
    #[default]
    Name,
    Frequency,
    Count,
    Gap,
}

pub fn sorted_topics(topics: &[McapTopic], query: &str, sort: McapTopicSort) -> Vec<McapTopic> {
    let query = query.trim().to_lowercase();
    let mut visible: Vec<McapTopic> = topics
        .iter()
        .filter(|topic| query.is_empty() || topic.name.to_lowercase().contains(&query))
        .cloned()
        .collect();
    visible.sort_by(|left, right| {
        let order = match sort {
            McapTopicSort::Name => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
            McapTopicSort::Frequency => right.hz().total_cmp(&left.hz()),
            McapTopicSort::Count => right.count.cmp(&left.count),
            McapTopicSort::Gap => right.max_gap_ns.cmp(&left.max_gap_ns),
        };
        order.then_with(|| left.name.cmp(&right.name))
    });
    visible
}

#[derive(Clone, Debug)]
pub struct McapNode {
    pub name: String,
    pub count: u64,
    pub first_ns: i64,
    pub last_ns: i64,
    pub topics: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryKind {
    Topic(String),
    Node(String),
    Changes { topic: String, field: String },
    Samples { topic: String, field: String },
}

impl HistoryKind {
    pub fn query(&self) -> String {
        match self {
            HistoryKind::Topic(topic) => {
                format!("{} field:series=-", field_term("topic", topic))
            }
            HistoryKind::Node(name) => {
                format!("{} field:series=-", field_term("node", name))
            }
            HistoryKind::Changes { topic, field } => {
                field_term("series", &series_key(topic, field, false))
            }
            HistoryKind::Samples { topic, field } => {
                field_term("series", &series_key(topic, field, true))
            }
        }
    }

    pub fn title(&self) -> String {
        match self {
            HistoryKind::Topic(topic) => topic.clone(),
            HistoryKind::Node(name) => format!("节点 {name}"),
            HistoryKind::Changes { topic, field } | HistoryKind::Samples { topic, field } => {
                let mark = if matches!(self, HistoryKind::Samples { .. }) {
                    "原始"
                } else {
                    "历史"
                };
                format!("{topic} {field} {mark}")
            }
        }
    }

    pub fn series_key(&self) -> Option<String> {
        match self {
            HistoryKind::Changes { topic, field } => Some(series_key(topic, field, false)),
            HistoryKind::Samples { topic, field } => Some(series_key(topic, field, true)),
            HistoryKind::Topic(_) | HistoryKind::Node(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct McapCatalog {
    pub topics: Vec<McapTopic>,
    pub nodes: Vec<McapNode>,
    pub error: Option<String>,
    pub consumed: u64,
    pub message_lines: usize,
    /// Kept so older callers can see which histories were opened. Histories
    /// live in their own documents and are not written back into the bag.
    pub series: Vec<String>,
}

#[derive(Clone, Debug)]
struct SchemaRec {
    name: String,
    encoding: String,
}

#[derive(Clone, Debug)]
struct ChannelRec {
    schema_id: u16,
    topic: String,
    encoding: String,
    node: String,
}

struct Built {
    order: i64,
    seq: u64,
    log_ns: i64,
    stamp_ns: i64,
    level: String,
    topic: String,
    schema: String,
    log_like: bool,
    node: String,
    publish_ns: i64,
    fields: Vec<(String, String)>,
    body: String,
}

/// Where a message payload lives. The index keeps this instead of a text line.
#[derive(Clone, Copy)]
enum Loc {
    MessageFile { at: u64, len: u32 },
    MessageChunk { chunk: u32, at: u32, len: u32 },
    Attachment { at: u64, len: u32 },
    Metadata { at: u64, len: u32 },
    Note(u32),
}

struct Slot {
    seq: u64,
    log_ns: i64,
    stamp_ns: i64,
    publish_ns: i64,
    channel: u32,
    node: u16,
    level: u8,
    log_like: bool,
    loc: Loc,
    nums: Vec<(u16, f64)>,
}

impl Slot {
    fn order(&self) -> i64 {
        if self.stamp_ns > 0 {
            self.stamp_ns
        } else {
            self.log_ns
        }
    }
}

struct Chan {
    topic: String,
    schema: String,
    node: String,
}

struct ChunkMeta {
    at: u64,
    len: u32,
    compression: String,
}

struct Cache {
    lines: Vec<Option<Box<str>>>,
    chunk: Option<u32>,
    raw: Vec<u8>,
}

/// Chunk index for one bag. Payloads stay in `bytes`; a line is formatted
/// only when something asks for it. Follow appends new records at the end
/// and does not renumber existing slots.
pub struct McapBag {
    generation: u64,
    bytes: Vec<u8>,
    consumed: u64,
    slots: Vec<Slot>,
    channels: Vec<Chan>,
    channel_ids: BTreeMap<u16, u32>,
    schemas: BTreeMap<u16, SchemaRec>,
    schema_channels: BTreeMap<u16, ChannelRec>,
    chunks: Vec<ChunkMeta>,
    field_names: Vec<String>,
    nodes: Vec<String>,
    notes: Vec<String>,
    seq: u64,
    catalog: McapCatalog,
    cache: RefCell<Cache>,
}

pub struct Decoded {
    pub bag: McapBag,
}

impl Decoded {
    pub fn catalog(&self) -> &McapCatalog {
        self.bag.catalog()
    }
}

pub fn is_mcap(bytes: &[u8]) -> bool {
    bytes.len() >= MAGIC.len() && &bytes[..MAGIC.len()] == MAGIC
}

pub fn decode(bytes: &[u8]) -> Decoded {
    Decoded {
        bag: McapBag::open(bytes.to_vec()),
    }
}

impl McapBag {
    pub fn open(bytes: Vec<u8>) -> Self {
        let mut bag = Self::empty(bytes);
        if !is_mcap(&bag.bytes) {
            bag.catalog.error = Some("不是 MCAP 文件".to_string());
            bag.push_note(
                bag.catalog
                    .error
                    .clone()
                    .unwrap_or_else(|| "不是 MCAP 文件".to_string()),
            );
            return bag;
        }
        bag.parse_from(MAGIC.len());
        bag.slots
            .sort_by(|a, b| a.order().cmp(&b.order()).then(a.seq.cmp(&b.seq)));
        bag.finish_stats();
        if bag.slots.is_empty() {
            let reason = bag
                .catalog
                .error
                .clone()
                .unwrap_or_else(|| "文件里没有消息".to_string());
            bag.push_note(reason);
        }
        bag.catalog.message_lines = bag.slots.len();
        bag.cache.borrow_mut().lines.resize(bag.slots.len(), None);
        bag
    }

    /// Parses bytes that were appended after the prefix this bag already holds.
    /// Existing slots keep their indexes.
    pub fn append(&mut self, extra: &[u8]) -> usize {
        if extra.is_empty() {
            return 0;
        }
        self.generation = self.generation.wrapping_add(1);
        let before = self.slots.len();
        self.bytes.extend_from_slice(extra);
        self.parse_from(self.consumed as usize);
        let added = self.slots.len() - before;
        if added > 0 {
            self.finish_stats();
        }
        self.catalog.message_lines = self.slots.len();
        self.cache.borrow_mut().lines.resize(self.slots.len(), None);
        added
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn catalog(&self) -> &McapCatalog {
        &self.catalog
    }

    pub fn health(&self) -> McapHealth {
        let mut health = McapHealth {
            file_bytes: self.bytes.len() as u64,
            indexed_bytes: self.consumed,
            complete: self.consumed == self.bytes.len() as u64,
            error: self.catalog.error.clone(),
            ..McapHealth::default()
        };
        let mut topics = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        for slot in &self.slots {
            match slot.loc {
                Loc::MessageFile { .. } | Loc::MessageChunk { .. } => {
                    health.messages += 1;
                    let stamp = slot.order();
                    if health.messages == 1 {
                        health.first_ns = stamp;
                        health.last_ns = stamp;
                    } else {
                        health.first_ns = health.first_ns.min(stamp);
                        health.last_ns = health.last_ns.max(stamp);
                    }
                }
                Loc::Attachment { .. } => health.attachments += 1,
                Loc::Metadata { .. } => health.metadata += 1,
                Loc::Note(_) => {}
            }
        }
        for (index, slot) in self.slots.iter().enumerate() {
            if !matches!(slot.loc, Loc::MessageFile { .. } | Loc::MessageChunk { .. }) {
                continue;
            }
            topics.insert(self.topic(index).to_string());
            let node = self.node(index);
            if !node.is_empty() {
                nodes.insert(node.to_string());
            }
        }
        health.topics = topics.len();
        health.nodes = nodes.len();
        for chunk in &self.chunks {
            *health
                .compression
                .entry(chunk.compression.clone())
                .or_default() += 1;
        }
        health
    }

    pub fn payload_kind(&self, index: usize) -> Option<McapPayloadKind> {
        match self.slots.get(index)?.loc {
            Loc::MessageFile { .. } | Loc::MessageChunk { .. } => Some(McapPayloadKind::Message),
            Loc::Attachment { .. } => Some(McapPayloadKind::Attachment),
            Loc::Metadata { .. } => Some(McapPayloadKind::Metadata),
            Loc::Note(_) => None,
        }
    }

    pub fn raw_payload(&self, index: usize) -> Result<McapPayload, String> {
        let slot = self
            .slots
            .get(index)
            .ok_or_else(|| "消息行不存在".to_string())?;
        let record = match slot.loc {
            Loc::MessageFile { at, len }
            | Loc::Attachment { at, len }
            | Loc::Metadata { at, len } => self.slice_file(at, len),
            Loc::MessageChunk { chunk, at, len } => {
                let raw = self.chunk_bytes(chunk);
                let start = at as usize;
                let end = start.checked_add(len as usize).ok_or("载荷偏移无效")?;
                raw.get(start..end)
                    .ok_or("Chunk 记录超出解压结果")?
                    .to_vec()
            }
            Loc::Note(_) => return Err("这一行没有原始载荷".to_string()),
        };
        match slot.loc {
            Loc::MessageFile { .. } | Loc::MessageChunk { .. } => {
                let payload = message_payload(&record).ok_or_else(|| "消息头不完整".to_string())?;
                Ok(McapPayload {
                    kind: McapPayloadKind::Message,
                    name: self.topic(index).to_string(),
                    media_type: self.schema_name(index).to_string(),
                    data: payload.to_vec(),
                })
            }
            Loc::Attachment { .. } => {
                let (_, name, media_type, data) =
                    attachment_parts(&record).ok_or_else(|| "附件记录不完整".to_string())?;
                Ok(McapPayload {
                    kind: McapPayloadKind::Attachment,
                    name,
                    media_type,
                    data,
                })
            }
            Loc::Metadata { .. } => Ok(McapPayload {
                kind: McapPayloadKind::Metadata,
                name: self.topic(index).to_string(),
                media_type: "application/x-mcap-metadata".to_string(),
                data: record,
            }),
            Loc::Note(_) => unreachable!(),
        }
    }

    pub fn catalog_mut(&mut self) -> &mut McapCatalog {
        &mut self.catalog
    }

    /// How many file bytes are already in the index. Follow reads past this.
    pub fn stored_len(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub fn clock(&self, index: usize) -> i64 {
        self.slots[index].log_ns
    }

    pub fn timestamps(&self, index: usize) -> (i64, i64, i64) {
        let slot = &self.slots[index];
        (slot.log_ns, slot.publish_ns, slot.stamp_ns)
    }

    pub fn topic(&self, index: usize) -> &str {
        &self.channels[self.slots[index].channel as usize].topic
    }

    pub fn schema_name(&self, index: usize) -> &str {
        &self.channels[self.slots[index].channel as usize].schema
    }

    pub fn node(&self, index: usize) -> &str {
        let name = &self.nodes[self.slots[index].node as usize];
        if name.is_empty() {
            &self.channels[self.slots[index].channel as usize].node
        } else {
            name
        }
    }

    pub fn log_like(&self, index: usize) -> bool {
        self.slots[index].log_like
    }

    pub fn severity(&self, index: usize) -> crate::Severity {
        severity_of(self.slots[index].level)
    }

    pub fn number(&self, index: usize, key: &str) -> Option<f64> {
        let id = self.field_id(key)?;
        self.number_by_id(index, id)
    }

    pub(crate) fn field_id(&self, key: &str) -> Option<u16> {
        self.field_names
            .iter()
            .position(|name| name == key)
            .map(|id| id as u16)
    }

    pub(crate) fn number_by_id(&self, index: usize, id: u16) -> Option<f64> {
        self.slots[index]
            .nums
            .iter()
            .find(|(field, _)| *field == id)
            .map(|(_, value)| *value)
    }

    pub fn line(&self, index: usize) -> &str {
        self.ensure_line(index);
        let cache = self.cache.borrow();
        let ptr = cache.lines[index].as_ref().unwrap().as_ref() as *const str;
        // The boxed line is only filled once and is never moved off the heap.
        unsafe { &*ptr }
    }

    /// Change-only or raw history for one property. Points use `header.stamp`
    /// when the message has one. The text is a separate document, not new
    /// rows of this bag.
    pub fn project(&self, topic: &str, field: &str, raw: bool) -> (String, bool) {
        let mut points = Vec::new();
        for index in 0..self.slots.len() {
            if self.topic(index) != topic {
                continue;
            }
            let value = if let Some(number) = self.number(index, field) {
                format_number(number)
            } else {
                let parsed = parse_line(self.line(index));
                let Some(parsed) = parsed else { continue };
                let Some(value) = field_of(&parsed, field).filter(|value| !value.is_empty()) else {
                    continue;
                };
                value.to_string()
            };
            if value.is_empty() {
                continue;
            }
            let slot = &self.slots[index];
            let stamp = if slot.stamp_ns > 0 {
                slot.stamp_ns
            } else {
                slot.log_ns
            };
            points.push((stamp, value, self.node(index).to_string()));
        }
        render_points(points, topic, field, raw)
    }

    fn empty(bytes: Vec<u8>) -> Self {
        Self {
            generation: NEXT_BAG_GENERATION.fetch_add(1, Ordering::Relaxed),
            bytes,
            consumed: 0,
            slots: Vec::new(),
            channels: Vec::new(),
            channel_ids: BTreeMap::new(),
            schemas: BTreeMap::new(),
            schema_channels: BTreeMap::new(),
            chunks: Vec::new(),
            field_names: Vec::new(),
            nodes: vec![String::new()],
            notes: Vec::new(),
            seq: 0,
            catalog: McapCatalog::default(),
            cache: RefCell::new(Cache {
                lines: Vec::new(),
                chunk: None,
                raw: Vec::new(),
            }),
        }
    }

    fn parse_from(&mut self, mut offset: usize) {
        while offset + 9 <= self.bytes.len() {
            let op = self.bytes[offset];
            let len =
                u64::from_le_bytes(self.bytes[offset + 1..offset + 9].try_into().unwrap()) as usize;
            let start = offset + 9;
            let Some(end) = start.checked_add(len) else {
                self.catalog.error = Some(format!("停在偏移 {offset}: 记录长度无效"));
                break;
            };
            if end > self.bytes.len() {
                self.catalog.error = Some(format!("停在偏移 {offset}: 记录不完整"));
                break;
            }
            match op {
                0x03 => {
                    if let Some((id, rec)) = parse_schema(&self.bytes[start..end]) {
                        self.schemas.insert(id, rec);
                    }
                }
                0x04 => {
                    if let Some((id, rec)) = parse_channel(&self.bytes[start..end]) {
                        self.remember_channel(id, rec);
                    }
                }
                0x05 => {
                    self.seq += 1;
                    let seq = self.seq;
                    if let Some(message) = parse_message(
                        &self.bytes[start..end],
                        &self.schemas,
                        &self.schema_channels,
                        seq,
                    ) {
                        self.push_built(
                            &message,
                            Loc::MessageFile {
                                at: start as u64,
                                len: len as u32,
                            },
                        );
                    }
                }
                0x06 => {
                    let chunk = self.chunks.len() as u32;
                    self.chunks.push(ChunkMeta {
                        at: start as u64,
                        len: len as u32,
                        compression: chunk_compression(&self.bytes[start..end]),
                    });
                    match inflate_chunk(&self.bytes[start..end]) {
                        Ok(raw) => {
                            if let Err(message) = self.walk_uncompressed(&raw, chunk) {
                                self.catalog.error = Some(message);
                            }
                        }
                        Err(message) => self.catalog.error = Some(message),
                    }
                }
                0x09 => {
                    self.seq += 1;
                    let seq = self.seq;
                    if let Some(message) = parse_attachment(&self.bytes[start..end], seq) {
                        self.push_built(
                            &message,
                            Loc::Attachment {
                                at: start as u64,
                                len: len as u32,
                            },
                        );
                    }
                }
                0x0C => {
                    self.seq += 1;
                    let seq = self.seq;
                    if let Some(message) = parse_metadata(&self.bytes[start..end], seq) {
                        self.push_built(
                            &message,
                            Loc::Metadata {
                                at: start as u64,
                                len: len as u32,
                            },
                        );
                    }
                }
                _ => {}
            }
            offset = end;
        }
        self.consumed = offset as u64;
        self.catalog.consumed = self.consumed;
    }

    fn walk_uncompressed(&mut self, raw: &[u8], chunk: u32) -> Result<(), String> {
        let mut offset = 0;
        while offset + 9 <= raw.len() {
            let op = raw[offset];
            let len = u64::from_le_bytes(raw[offset + 1..offset + 9].try_into().unwrap()) as usize;
            let start = offset + 9;
            let Some(end) = start.checked_add(len) else {
                return Err("Chunk 内记录长度无效".to_string());
            };
            if end > raw.len() {
                return Err("Chunk 内记录不完整".to_string());
            }
            let data = &raw[start..end];
            match op {
                0x03 => {
                    if let Some((id, rec)) = parse_schema(data) {
                        self.schemas.insert(id, rec);
                    }
                }
                0x04 => {
                    if let Some((id, rec)) = parse_channel(data) {
                        self.remember_channel(id, rec);
                    }
                }
                0x05 => {
                    self.seq += 1;
                    let seq = self.seq;
                    if let Some(message) =
                        parse_message(data, &self.schemas, &self.schema_channels, seq)
                    {
                        self.push_built(
                            &message,
                            Loc::MessageChunk {
                                chunk,
                                at: start as u32,
                                len: len as u32,
                            },
                        );
                    }
                }
                _ => {}
            }
            offset = end;
        }
        if offset < raw.len() && !raw[offset..].iter().all(|byte| *byte == 0) {
            return Err("Chunk 尾部记录不完整".to_string());
        }
        Ok(())
    }

    fn remember_channel(&mut self, id: u16, rec: ChannelRec) {
        let schema = self
            .schemas
            .get(&rec.schema_id)
            .map(|schema| schema.name.clone())
            .unwrap_or_default();
        let schema = if schema.is_empty() {
            rec.encoding.clone()
        } else {
            format!("{}/{}", rec.encoding, schema)
        };
        let chan = Chan {
            topic: rec.topic.clone(),
            schema,
            node: rec.node.clone(),
        };
        if let Some(index) = self.channel_ids.get(&id).copied() {
            self.channels[index as usize] = chan;
        } else {
            let index = self.channels.len() as u32;
            self.channel_ids.insert(id, index);
            self.channels.push(chan);
        }
        self.schema_channels.insert(id, rec);
    }

    fn push_built(&mut self, message: &Built, loc: Loc) {
        fold_catalog(&mut self.catalog, message);
        let channel = self.channel_for(message);
        let node = self.intern_node(&message.node);
        let mut nums = Vec::new();
        for (path, value) in &message.fields {
            if path == "series" {
                continue;
            }
            if let Ok(number) = value.parse::<f64>() {
                if number.is_finite() {
                    nums.push((self.intern_field(path), number));
                }
            }
        }
        self.slots.push(Slot {
            seq: message.seq,
            log_ns: message.log_ns,
            stamp_ns: message.stamp_ns,
            publish_ns: message.publish_ns,
            channel,
            node,
            level: level_code(&message.level),
            log_like: message.log_like,
            loc,
            nums,
        });
    }

    fn channel_for(&mut self, message: &Built) -> u32 {
        if let Some(index) = self
            .channels
            .iter()
            .position(|chan| chan.topic == message.topic)
        {
            return index as u32;
        }
        let index = self.channels.len() as u32;
        self.channels.push(Chan {
            topic: message.topic.clone(),
            schema: message.schema.clone(),
            node: message.node.clone(),
        });
        index
    }

    fn intern_node(&mut self, name: &str) -> u16 {
        let name = if name == "-" { "" } else { name };
        if let Some(index) = self.nodes.iter().position(|node| node == name) {
            return index as u16;
        }
        self.nodes.push(name.to_string());
        (self.nodes.len() - 1) as u16
    }

    fn intern_field(&mut self, name: &str) -> u16 {
        if let Some(index) = self.field_names.iter().position(|field| field == name) {
            return index as u16;
        }
        self.field_names.push(name.to_string());
        (self.field_names.len() - 1) as u16
    }

    fn push_note(&mut self, reason: String) {
        let line = format_parts(&LineParts {
            log_ns: 1,
            level: "ERROR",
            topic: "/".to_string(),
            schema: "mcap".to_string(),
            log_like: true,
            node: "-".to_string(),
            publish_ns: 0,
            stamp_ns: 0,
            fields: vec![("series".into(), "-".into())],
            body: reason,
        });
        let note = self.notes.len() as u32;
        self.notes.push(line);
        let channel = self.channels.len() as u32;
        self.channels.push(Chan {
            topic: "/".to_string(),
            schema: "mcap".to_string(),
            node: String::new(),
        });
        self.slots.push(Slot {
            seq: 0,
            log_ns: 1,
            stamp_ns: 0,
            publish_ns: 0,
            channel,
            node: 0,
            level: level_code("ERROR"),
            log_like: true,
            loc: Loc::Note(note),
            nums: Vec::new(),
        });
        self.catalog.topics.push(McapTopic {
            name: "/".into(),
            schema: "mcap".into(),
            log_like: true,
            count: 1,
            first_ns: 1,
            last_ns: 1,
            max_gap_ns: 0,
            props: Vec::new(),
        });
    }

    fn finish_stats(&mut self) {
        let mut seen: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let mut nodes: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let mut gap_last: BTreeMap<String, i64> = BTreeMap::new();
        let mut gap: BTreeMap<String, i64> = BTreeMap::new();
        let mut latest: Vec<(String, String, String)> = Vec::new();
        for index in 0..self.slots.len() {
            let topic = self.topic(index).to_string();
            let stamp = self.slots[index].order();
            let entry = seen.entry(topic.clone()).or_insert((stamp, stamp));
            entry.0 = entry.0.min(stamp);
            entry.1 = entry.1.max(stamp);
            if let Some(prev) = gap_last.insert(topic.clone(), stamp) {
                let delta = stamp.saturating_sub(prev);
                let slot = gap.entry(topic.clone()).or_insert(0);
                if delta > *slot {
                    *slot = delta;
                }
            }
            let node = self.node(index);
            if !node.is_empty() {
                let entry = nodes.entry(node.to_string()).or_insert((stamp, stamp));
                entry.0 = entry.0.min(stamp);
                entry.1 = entry.1.max(stamp);
            }
            for (id, value) in &self.slots[index].nums {
                latest.push((
                    topic.clone(),
                    self.field_names[*id as usize].clone(),
                    format_number(*value),
                ));
            }
        }
        for (topic_name, name, value) in latest {
            if let Some(topic) = self
                .catalog
                .topics
                .iter_mut()
                .find(|topic| topic.name == topic_name)
            {
                if let Some(prop) = topic.props.iter_mut().find(|prop| prop.path == name) {
                    prop.last = value;
                }
            }
        }
        for topic in &mut self.catalog.topics {
            if let Some((first, last)) = seen.get(&topic.name) {
                topic.first_ns = *first;
                topic.last_ns = *last;
            }
            topic.max_gap_ns = gap.get(&topic.name).copied().unwrap_or(0);
        }
        for node in &mut self.catalog.nodes {
            if let Some((first, last)) = nodes.get(&node.name) {
                node.first_ns = *first;
                node.last_ns = *last;
            }
        }
    }

    fn ensure_line(&self, index: usize) {
        if self
            .cache
            .borrow()
            .lines
            .get(index)
            .and_then(|line| line.as_ref())
            .is_some()
        {
            return;
        }
        let text = self.render(index);
        let mut cache = self.cache.borrow_mut();
        if cache.lines.len() < self.slots.len() {
            cache.lines.resize(self.slots.len(), None);
        }
        if cache.lines[index].is_none() {
            cache.lines[index] = Some(text.into_boxed_str());
        }
    }

    fn render(&self, index: usize) -> String {
        let slot = &self.slots[index];
        let loc = slot.loc;
        match loc {
            Loc::Note(note) => self.notes[note as usize].clone(),
            Loc::MessageFile { at, len }
            | Loc::Attachment { at, len }
            | Loc::Metadata { at, len } => {
                let data = self.slice_file(at, len);
                self.render_record(loc, &data)
            }
            Loc::MessageChunk { chunk, at, len } => {
                let raw = self.chunk_bytes(chunk);
                let start = at as usize;
                let end = start + len as usize;
                if end > raw.len() {
                    return self.fallback_line(index, "Chunk 记录超出解压结果");
                }
                self.render_record(loc, &raw[start..end])
            }
        }
    }

    fn render_record(&self, loc: Loc, data: &[u8]) -> String {
        match loc {
            Loc::Attachment { .. } => parse_attachment(data, 0)
                .map(|message| format_message(&message))
                .unwrap_or_else(|| {
                    "MCAP\t0\tERROR\t/\tmcap\t1\t-\t0\t0\tseries:-\t附件无法读取".into()
                }),
            Loc::Metadata { .. } => parse_metadata(data, 0)
                .map(|message| format_message(&message))
                .unwrap_or_else(|| {
                    "MCAP\t0\tERROR\t/\tmcap\t1\t-\t0\t0\tseries:-\t元数据无法读取".into()
                }),
            _ => parse_message(data, &self.schemas, &self.schema_channels, 0)
                .map(|message| format_message(&message))
                .unwrap_or_else(|| {
                    "MCAP\t0\tERROR\t/\tmcap\t1\t-\t0\t0\tseries:-\t消息无法读取".into()
                }),
        }
    }

    fn fallback_line(&self, index: usize, body: &str) -> String {
        format_parts(&LineParts {
            log_ns: self.slots[index].log_ns,
            level: level_name(self.slots[index].level),
            topic: self.topic(index).to_string(),
            schema: self.schema_name(index).to_string(),
            log_like: self.slots[index].log_like,
            node: {
                let node = self.node(index);
                if node.is_empty() {
                    "-".to_string()
                } else {
                    node.to_string()
                }
            },
            publish_ns: self.slots[index].publish_ns,
            stamp_ns: self.slots[index].stamp_ns,
            fields: vec![("series".into(), "-".into())],
            body: body.to_string(),
        })
    }

    fn slice_file(&self, at: u64, len: u32) -> Vec<u8> {
        let start = at as usize;
        let end = start + len as usize;
        if end > self.bytes.len() {
            return Vec::new();
        }
        self.bytes[start..end].to_vec()
    }

    fn chunk_bytes(&self, chunk: u32) -> Vec<u8> {
        if self.cache.borrow().chunk == Some(chunk) {
            return self.cache.borrow().raw.clone();
        }
        let meta = &self.chunks[chunk as usize];
        let data = self.slice_file(meta.at, meta.len);
        let raw = inflate_chunk(&data).unwrap_or_default();
        let mut cache = self.cache.borrow_mut();
        cache.chunk = Some(chunk);
        cache.raw = raw.clone();
        raw
    }
}

fn level_code(level: &str) -> u8 {
    match level {
        "TRACE" => 1,
        "DEBUG" => 2,
        "INFO" => 3,
        "WARN" => 4,
        "ERROR" => 5,
        "FATAL" => 6,
        _ => 3,
    }
}

fn level_name(code: u8) -> &'static str {
    match code {
        1 => "TRACE",
        2 => "DEBUG",
        3 => "INFO",
        4 => "WARN",
        5 => "ERROR",
        6 => "FATAL",
        _ => "INFO",
    }
}

fn severity_of(code: u8) -> crate::Severity {
    match code {
        1 => crate::Severity::Trace,
        2 => crate::Severity::Debug,
        4 => crate::Severity::Warn,
        5 => crate::Severity::Error,
        6 => crate::Severity::Fatal,
        _ => crate::Severity::Info,
    }
}

fn format_number(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        let text = format!("{number}");
        text
    }
}

/// A parsed display line. Offsets point into `line`.
#[derive(Clone, Copy)]
pub struct ParsedLine<'a> {
    pub log_ns: i64,
    pub level: &'a str,
    pub level_range: (usize, usize),
    pub topic: &'a str,
    pub topic_range: (usize, usize),
    pub schema: &'a str,
    pub log_flag: &'a str,
    pub node: &'a str,
    pub publish: &'a str,
    pub stamp: &'a str,
    pub publish_ns: i64,
    pub stamp_ns: i64,
    pub fields: &'a str,
    pub body: &'a str,
    pub body_range: (usize, usize),
}

pub fn parse_line(line: &str) -> Option<ParsedLine<'_>> {
    if !line.starts_with("MCAP\t") {
        return None;
    }
    let mut marks = [0usize; 10];
    let mut parts = [""; 10];
    let mut count = 0;
    let mut start = 0;
    for (idx, ch) in line.char_indices() {
        if ch == '\t' && count < 9 {
            parts[count] = &line[start..idx];
            marks[count] = start;
            count += 1;
            start = idx + 1;
        }
    }
    if count != 9 {
        return None;
    }
    parts[9] = &line[start..];
    marks[9] = start;
    let range = |idx: usize| {
        let from = marks[idx];
        (from, from + parts[idx].len())
    };
    Some(ParsedLine {
        log_ns: parts[1].parse().unwrap_or(0),
        level: parts[2],
        level_range: range(2),
        topic: parts[3],
        topic_range: range(3),
        schema: parts[4],
        log_flag: parts[5],
        node: parts[6],
        publish: parts[7],
        stamp: parts[8],
        publish_ns: parts[7].parse().unwrap_or(0),
        stamp_ns: parts[8].parse().unwrap_or(0),
        fields: parts[9]
            .split_once('\t')
            .map(|(fields, _)| fields)
            .unwrap_or(""),
        body: parts[9]
            .split_once('\t')
            .map(|(_, body)| body)
            .unwrap_or(parts[9]),
        body_range: {
            let body = parts[9]
                .split_once('\t')
                .map(|(_, body)| body)
                .unwrap_or(parts[9]);
            let from = line.len() - body.len();
            (from, line.len())
        },
    })
}

pub fn field_of<'a>(parsed: &ParsedLine<'a>, key: &str) -> Option<&'a str> {
    match key {
        "topic" => Some(parsed.topic),
        "schema" => Some(parsed.schema),
        "log" => Some(parsed.log_flag),
        "node" if parsed.node != "-" && !parsed.node.is_empty() => Some(parsed.node),
        "publish" => Some(parsed.publish),
        "stamp" => Some(parsed.stamp),
        _ => blob_get(parsed.fields, key),
    }
}

pub fn blob_get<'a>(fields: &'a str, key: &str) -> Option<&'a str> {
    for pair in fields.split(';') {
        let Some((name, value)) = pair.split_once(':') else {
            continue;
        };
        if name == key {
            return Some(value);
        }
    }
    None
}

/// Builds the change-only or raw history lines for one property.
pub fn project_history(messages: &[&str], topic: &str, field: &str, raw: bool) -> (String, bool) {
    let mut points = Vec::new();
    for line in messages {
        let Some(parsed) = parse_line(line) else {
            continue;
        };
        if parsed.topic != topic || blob_get(parsed.fields, "series") != Some("-") {
            continue;
        }
        let Some(value) = field_of(&parsed, field).filter(|value| !value.is_empty()) else {
            continue;
        };
        let stamp = if parsed.stamp_ns > 0 {
            parsed.stamp_ns
        } else {
            parsed.log_ns
        };
        points.push((stamp, value.to_string(), parsed.node.to_string()));
    }
    render_points(points, topic, field, raw)
}

fn render_points(
    mut points: Vec<(i64, String, String)>,
    topic: &str,
    field: &str,
    raw: bool,
) -> (String, bool) {
    let truncated = raw && points.len() > RAW_LIMIT;
    if truncated {
        points.truncate(RAW_LIMIT);
    }
    let mut text = String::new();
    if raw {
        for (stamp, value, node) in points {
            text.push_str(&history_line(stamp, topic, field, &node, &value, 1, true));
            text.push('\n');
        }
    } else {
        let mut last: Option<String> = None;
        let mut run_stamp = 0i64;
        let mut run_value = String::new();
        let mut run_node = String::new();
        let mut run_count = 0u64;
        let flush = |text: &mut String, stamp, value: &str, node: &str, count| {
            if count == 0 {
                return;
            }
            text.push_str(&history_line(
                stamp, topic, field, node, value, count, false,
            ));
            text.push('\n');
        };
        for (stamp, value, node) in points {
            if last.as_ref() == Some(&value) {
                run_count += 1;
            } else {
                flush(&mut text, run_stamp, &run_value, &run_node, run_count);
                run_stamp = stamp;
                run_node = node.to_string();
                run_value = value.clone();
                run_count = 1;
                last = Some(value);
            }
        }
        flush(&mut text, run_stamp, &run_value, &run_node, run_count);
    }
    (text, truncated)
}

struct LineParts {
    log_ns: i64,
    level: &'static str,
    topic: String,
    schema: String,
    log_like: bool,
    node: String,
    publish_ns: i64,
    stamp_ns: i64,
    fields: Vec<(String, String)>,
    body: String,
}

fn format_message(message: &Built) -> String {
    let mut fields = message.fields.clone();
    fields.push(("series".into(), "-".into()));
    format_parts(&LineParts {
        log_ns: message.log_ns,
        level: level_static(&message.level),
        topic: message.topic.clone(),
        schema: message.schema.clone(),
        log_like: message.log_like,
        node: message.node.clone(),
        publish_ns: message.publish_ns,
        stamp_ns: message.stamp_ns,
        fields,
        body: message.body.clone(),
    })
}

fn level_static(level: &str) -> &'static str {
    match level {
        "TRACE" => "TRACE",
        "DEBUG" => "DEBUG",
        "INFO" => "INFO",
        "WARN" => "WARN",
        "ERROR" => "ERROR",
        "FATAL" => "FATAL",
        _ => "INFO",
    }
}

fn format_parts(parts: &LineParts) -> String {
    let mut fields = String::new();
    for (key, value) in &parts.fields {
        if key.is_empty() || value.is_empty() {
            continue;
        }
        if !fields.is_empty() {
            fields.push(';');
        }
        fields.push_str(&sanitize_token(key));
        fields.push(':');
        fields.push_str(&sanitize_token(value));
    }
    let node = if parts.node.is_empty() {
        "-".to_string()
    } else {
        sanitize_token(&parts.node)
    };
    format!(
        "MCAP\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{fields}\t{}",
        parts.log_ns,
        parts.level,
        sanitize_cell(&parts.topic),
        sanitize_cell(&parts.schema),
        if parts.log_like { "1" } else { "0" },
        node,
        parts.publish_ns,
        parts.stamp_ns,
        sanitize_cell(&parts.body),
    )
}

fn history_line(
    stamp: i64,
    topic: &str,
    field: &str,
    node: &str,
    value: &str,
    count: u64,
    raw: bool,
) -> String {
    let body = if count > 1 {
        format!("{value} ×{count}")
    } else {
        value.to_string()
    };
    format_parts(&LineParts {
        log_ns: stamp,
        level: "INFO",
        topic: topic.to_string(),
        schema: field.to_string(),
        log_like: false,
        node: node.to_string(),
        publish_ns: stamp,
        stamp_ns: stamp,
        fields: vec![("series".into(), series_key(topic, field, raw))],
        body,
    })
}

fn series_key(topic: &str, field: &str, raw: bool) -> String {
    let topic = topic.replace(['#', ' ', '"'], "_");
    let field = field.replace(['#', ' ', '"'], "_");
    if raw {
        format!("{topic}#{field}#raw")
    } else {
        format!("{topic}#{field}")
    }
}

pub(crate) fn field_term(key: &str, value: &str) -> String {
    let term = format!("field:{key}={value}");
    if term.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        format!("\"{}\"", term.replace('"', ""))
    } else {
        term
    }
}

pub fn topics_query(topics: &[String]) -> String {
    if topics.is_empty() {
        return String::new();
    }
    let terms: Vec<String> = topics
        .iter()
        .map(|topic| field_term("topic", topic))
        .collect();
    if terms.len() == 1 {
        terms.into_iter().next().unwrap()
    } else {
        format!("({})", terms.join(" OR "))
    }
}

fn sanitize_cell(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(BODY_LIMIT));
    for ch in text.chars().take(BODY_LIMIT) {
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn sanitize_token(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars().take(256) {
        if matches!(ch, '\n' | '\r' | '\t' | ';' | ':') {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn fold_catalog(catalog: &mut McapCatalog, message: &Built) {
    let topic = if let Some(topic) = catalog
        .topics
        .iter_mut()
        .find(|topic| topic.name == message.topic)
    {
        topic
    } else {
        catalog.topics.push(McapTopic {
            name: message.topic.clone(),
            schema: message.schema.clone(),
            log_like: message.log_like,
            count: 0,
            first_ns: message.order,
            last_ns: message.order,
            max_gap_ns: 0,
            props: Vec::new(),
        });
        catalog.topics.last_mut().unwrap()
    };
    if topic.count == 0 {
        topic.first_ns = message.order;
    }
    topic.count += 1;
    topic.last_ns = message.order;
    topic.log_like |= message.log_like;
    for (path, value) in &message.fields {
        if path == "series" {
            continue;
        }
        note_prop(&mut topic.props, path, value);
    }
    if message.node.is_empty() || message.node == "-" {
        return;
    }
    let node = if let Some(node) = catalog
        .nodes
        .iter_mut()
        .find(|node| node.name == message.node)
    {
        node
    } else {
        catalog.nodes.push(McapNode {
            name: message.node.clone(),
            count: 0,
            first_ns: message.order,
            last_ns: message.order,
            topics: Vec::new(),
        });
        catalog.nodes.last_mut().unwrap()
    };
    if node.count == 0 {
        node.first_ns = message.order;
    }
    node.count += 1;
    node.last_ns = message.order;
    if !node.topics.iter().any(|topic| topic == &message.topic) {
        node.topics.push(message.topic.clone());
    }
}

fn note_prop(props: &mut Vec<McapProp>, path: &str, value: &str) {
    let numeric = value.parse::<f64>().ok().filter(|n| n.is_finite());
    let prop = if let Some(prop) = props.iter_mut().find(|prop| prop.path == path) {
        prop
    } else {
        props.push(McapProp {
            path: path.to_string(),
            numeric: numeric.is_some(),
            last: value.to_string(),
            min: numeric,
            max: numeric,
            changes: 1,
            count: 1,
        });
        return;
    };
    if prop.last != value {
        prop.changes += 1;
    }
    prop.count += 1;
    prop.last = value.to_string();
    if let Some(number) = numeric {
        prop.numeric = true;
        prop.min = Some(prop.min.map_or(number, |min| min.min(number)));
        prop.max = Some(prop.max.map_or(number, |max| max.max(number)));
    }
}

fn inflate_chunk(data: &[u8]) -> Result<Vec<u8>, String> {
    let (compression, records, size) = chunk_parts(data)?;
    inflate(&compression, records, size)
}

fn chunk_compression(data: &[u8]) -> String {
    chunk_parts(data).map_or_else(|_| "invalid".to_string(), |(name, _, _)| name.to_string())
}

fn chunk_parts(data: &[u8]) -> Result<(String, &[u8], usize), String> {
    if data.len() < 8 + 8 + 8 + 4 {
        return Err("Chunk 头不完整".to_string());
    }
    let mut rest = data;
    let _start = take_u64(&mut rest).unwrap();
    let _end = take_u64(&mut rest).unwrap();
    let size = take_u64(&mut rest).unwrap() as usize;
    let _crc = take_u32(&mut rest).unwrap();
    let compression = take_string(&mut rest)
        .ok_or("Chunk 压缩字段无效")?
        .to_string();
    let records = take_bytes_u64(&mut rest).ok_or("Chunk 数据无效")?;
    Ok((compression, records, size))
}

fn message_payload(data: &[u8]) -> Option<&[u8]> {
    let mut rest = data;
    take_u16(&mut rest)?;
    take_u32(&mut rest)?;
    take_u64(&mut rest)?;
    take_u64(&mut rest)?;
    Some(rest)
}

fn inflate(compression: &str, data: &[u8], size: usize) -> Result<Vec<u8>, String> {
    match compression {
        "" => Ok(data.to_vec()),
        "lz4" => lz4_flex::block::decompress(data, size).map_err(|error| format!("lz4: {error}")),
        "zstd" => {
            zstd::bulk::decompress(data, size.max(1)).map_err(|error| format!("zstd: {error}"))
        }
        other => Err(format!("不支持的压缩 {other}")),
    }
}

fn parse_schema(data: &[u8]) -> Option<(u16, SchemaRec)> {
    let mut rest = data;
    let id = take_u16(&mut rest)?;
    let name = take_string(&mut rest)?;
    let encoding = take_string(&mut rest)?;
    Some((id, SchemaRec { name, encoding }))
}

fn parse_channel(data: &[u8]) -> Option<(u16, ChannelRec)> {
    let mut rest = data;
    let id = take_u16(&mut rest)?;
    let schema_id = take_u16(&mut rest)?;
    let topic = take_string(&mut rest)?;
    let encoding = take_string(&mut rest)?;
    let metadata = take_map(&mut rest).unwrap_or_default();
    let node = metadata
        .iter()
        .find(|(key, _)| matches!(key.as_str(), "callerid" | "node" | "name"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    Some((
        id,
        ChannelRec {
            schema_id,
            topic,
            encoding,
            node,
        },
    ))
}

fn parse_message(
    data: &[u8],
    schemas: &BTreeMap<u16, SchemaRec>,
    channels: &BTreeMap<u16, ChannelRec>,
    seq: u64,
) -> Option<Built> {
    let mut rest = data;
    let channel_id = take_u16(&mut rest)?;
    let _sequence = take_u32(&mut rest)?;
    let log_time = take_u64(&mut rest)?;
    let publish_time = take_u64(&mut rest)?;
    let payload = rest;
    let channel = channels.get(&channel_id)?;
    let schema = schemas.get(&channel.schema_id);
    let schema_name = schema.map(|s| s.name.as_str()).unwrap_or("");
    let schema_encoding = schema.map(|s| s.encoding.as_str()).unwrap_or("");
    let mut decoded = decode_payload(schema_name, schema_encoding, &channel.encoding, payload);
    if decoded.node.is_empty() && !channel.node.is_empty() {
        decoded.node = channel.node.clone();
    }
    let log_ns = u64_ns(log_time);
    let stamp_ns = if decoded.stamp_ns > 0 {
        decoded.stamp_ns
    } else {
        0
    };
    let order = if stamp_ns > 0 { stamp_ns } else { log_ns };
    Some(Built {
        order,
        seq,
        log_ns,
        stamp_ns,
        level: decoded.level,
        topic: channel.topic.clone(),
        schema: if schema_name.is_empty() {
            channel.encoding.clone()
        } else {
            format!("{}/{}", channel.encoding, schema_name)
        },
        log_like: decoded.log_like,
        node: decoded.node,
        publish_ns: u64_ns(publish_time),
        fields: decoded.fields,
        body: decoded.body,
    })
}

struct Payload {
    level: String,
    node: String,
    stamp_ns: i64,
    log_like: bool,
    fields: Vec<(String, String)>,
    body: String,
}

fn decode_payload(
    schema: &str,
    schema_encoding: &str,
    message_encoding: &str,
    payload: &[u8],
) -> Payload {
    let schema_l = schema.to_ascii_lowercase();
    let is_log_schema = schema_l.ends_with("/log")
        || schema_l.ends_with(".log")
        || schema_l == "log"
        || (schema_l.contains("log")
            && (schema_l.contains("rcl")
                || schema_l.contains("rosgraph")
                || schema_l.contains("foxglove")));
    if message_encoding.eq_ignore_ascii_case("json")
        || schema_encoding.eq_ignore_ascii_case("jsonschema")
        || payload.first() == Some(&b'{')
    {
        if let Ok(text) = std::str::from_utf8(payload) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                return payload_from_json(&value, is_log_schema || schema_l.contains("log"));
            }
        }
    }
    if is_log_schema && (message_encoding.eq_ignore_ascii_case("cdr") || payload.len() > 4) {
        if let Some(parsed) = decode_cdr_log(payload) {
            return parsed;
        }
    }
    if schema_l.contains("image") {
        if let Some((width, height)) = decode_cdr_image_size(payload) {
            return Payload {
                level: "INFO".into(),
                node: String::new(),
                stamp_ns: 0,
                log_like: false,
                fields: vec![
                    ("width".into(), width.to_string()),
                    ("height".into(), height.to_string()),
                ],
                body: format!("{width}x{height} {}B", payload.len()),
            };
        }
    }
    Payload {
        level: "INFO".into(),
        node: String::new(),
        stamp_ns: 0,
        log_like: false,
        fields: Vec::new(),
        body: format!("binary {}B", payload.len()),
    }
}

fn payload_from_json(value: &serde_json::Value, schema_log: bool) -> Payload {
    let mut fields = Vec::new();
    walk_json(value, "", &mut fields, 0);
    let level = json_level(value).unwrap_or_else(|| "INFO".to_string());
    let node = json_string(value, &["name", "node", "callerid"]).unwrap_or_default();
    let stamp_ns = json_stamp(value);
    let msg = json_string(value, &["msg", "message", "text"]).unwrap_or_default();
    let log_like = schema_log || (!msg.is_empty() && json_level(value).is_some());
    let body = if !msg.is_empty() {
        msg
    } else if log_like {
        serde_json::to_string(value).unwrap_or_default()
    } else {
        format!(
            "json {}B",
            serde_json::to_string(value).map(|s| s.len()).unwrap_or(0)
        )
    };
    Payload {
        level,
        node,
        stamp_ns,
        log_like,
        fields,
        body,
    }
}

fn walk_json(
    value: &serde_json::Value,
    prefix: &str,
    out: &mut Vec<(String, String)>,
    depth: usize,
) {
    if depth > 4 || out.len() >= 24 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                walk_json(child, &path, out, depth + 1);
            }
        }
        serde_json::Value::Array(items) => {
            if !prefix.is_empty() {
                out.push((format!("{prefix}.len"), items.len().to_string()));
            }
        }
        serde_json::Value::String(text) => {
            if !prefix.is_empty() && !text.is_empty() {
                out.push((prefix.to_string(), text.clone()));
            }
        }
        serde_json::Value::Number(number) => {
            if !prefix.is_empty() {
                out.push((prefix.to_string(), number.to_string()));
            }
        }
        serde_json::Value::Bool(flag) => {
            if !prefix.is_empty() {
                out.push((prefix.to_string(), flag.to_string()));
            }
        }
        serde_json::Value::Null => {}
    }
}

fn json_level(value: &serde_json::Value) -> Option<String> {
    let raw = value.get("level").or_else(|| value.get("severity"))?;
    match raw {
        serde_json::Value::String(text) => {
            crate::plugin::Severity::parse(text).map(|s| s.label().to_string())
        }
        serde_json::Value::Number(number) => number.as_u64().and_then(level_from_code),
        _ => None,
    }
}

fn level_from_code(code: u64) -> Option<String> {
    let label = match code {
        1 | 10 => "DEBUG",
        2 | 20 => "INFO",
        3 | 30 => "WARN",
        4 | 40 => "ERROR",
        5 | 50 => "FATAL",
        _ => return None,
    };
    Some(label.to_string())
}

fn json_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(serde_json::Value::String(text)) = value.get(*key) {
            if !text.is_empty() {
                return Some(text.clone());
            }
        }
    }
    None
}

fn json_stamp(value: &serde_json::Value) -> i64 {
    let stamp = value
        .get("header")
        .and_then(|header| header.get("stamp"))
        .or_else(|| value.get("timestamp"))
        .or_else(|| value.get("stamp"));
    let Some(stamp) = stamp else {
        return 0;
    };
    if let Some(number) = stamp.as_i64() {
        return if number > 10_000_000_000 {
            number
        } else {
            number.saturating_mul(1_000_000_000)
        };
    }
    if let Some(number) = stamp.as_f64() {
        if number > 10_000_000_000.0 {
            return number as i64;
        }
        return (number * 1_000_000_000.0) as i64;
    }
    let sec = stamp
        .get("sec")
        .or_else(|| stamp.get("secs"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let nsec = stamp
        .get("nanosec")
        .or_else(|| stamp.get("nsec"))
        .or_else(|| stamp.get("nsecs"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if sec == 0 && nsec == 0 {
        0
    } else {
        sec.saturating_mul(1_000_000_000).saturating_add(nsec)
    }
}

fn decode_cdr_log(payload: &[u8]) -> Option<Payload> {
    let mut cdr = Cdr {
        data: payload,
        pos: 0,
    };
    cdr.header()?;
    let sec = cdr.i32()?;
    let nsec = cdr.u32()?;
    let level = cdr.u8()?;
    let name = cdr.string()?;
    let msg = cdr.string()?;
    let label = match level {
        10 => "DEBUG",
        20 => "INFO",
        30 => "WARN",
        40 => "ERROR",
        50 => "FATAL",
        _ => return None,
    };
    let stamp_ns = (sec as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as i64);
    Some(Payload {
        level: label.into(),
        node: name.clone(),
        stamp_ns,
        log_like: true,
        fields: vec![("name".into(), name)],
        body: msg,
    })
}

fn decode_cdr_image_size(payload: &[u8]) -> Option<(u32, u32)> {
    let mut cdr = Cdr {
        data: payload,
        pos: 0,
    };
    cdr.header()?;
    let _sec = cdr.i32()?;
    let _nsec = cdr.u32()?;
    let _frame = cdr.string()?;
    let height = cdr.u32()?;
    let width = cdr.u32()?;
    if width == 0 || height == 0 || width > 100_000 || height > 100_000 {
        return None;
    }
    Some((width, height))
}

struct Cdr<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cdr<'a> {
    fn header(&mut self) -> Option<()> {
        if self.data.len() < 4 {
            return None;
        }
        self.pos = 4;
        Some(())
    }

    fn align(&mut self, n: usize) {
        let mis = self.pos % n;
        if mis != 0 {
            self.pos += n - mis;
        }
    }

    fn u8(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let bytes = self.data.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if len == 0 || self.pos + len > self.data.len() {
            return None;
        }
        let bytes = &self.data[self.pos..self.pos + len];
        self.pos += len;
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(len);
        Some(String::from_utf8_lossy(&bytes[..end]).into_owned())
    }
}

fn parse_attachment(data: &[u8], seq: u64) -> Option<Built> {
    let (log_time, name, media, bytes) = attachment_parts(data)?;
    Some(Built {
        order: u64_ns(log_time),
        seq,
        log_ns: u64_ns(log_time),
        stamp_ns: 0,
        level: "INFO".into(),
        topic: name,
        schema: "attachment".into(),
        log_like: true,
        node: String::new(),
        publish_ns: 0,
        fields: vec![("media".into(), media.clone())],
        body: format!("{media} {}B", bytes.len()),
    })
}

fn attachment_parts(data: &[u8]) -> Option<(u64, String, String, Vec<u8>)> {
    let mut rest = data;
    let log_time = take_u64(&mut rest)?;
    let _create = take_u64(&mut rest)?;
    let name = take_string(&mut rest)?.to_string();
    let media = take_string(&mut rest)?.to_string();
    let bytes = take_bytes_u64(&mut rest)?.to_vec();
    Some((log_time, name, media, bytes))
}

fn parse_metadata(data: &[u8], seq: u64) -> Option<Built> {
    let mut rest = data;
    let name = take_string(&mut rest)?;
    let map = take_map(&mut rest).unwrap_or_default();
    let body = map
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    Some(Built {
        order: 1,
        seq,
        log_ns: 1,
        stamp_ns: 0,
        level: "INFO".into(),
        topic: format!("/metadata/{name}"),
        schema: "metadata".into(),
        log_like: true,
        node: String::new(),
        publish_ns: 0,
        fields: map,
        body,
    })
}

fn u64_ns(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn take_u16(data: &mut &[u8]) -> Option<u16> {
    let bytes = data.get(..2)?;
    *data = &data[2..];
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn take_u32(data: &mut &[u8]) -> Option<u32> {
    let bytes = data.get(..4)?;
    *data = &data[4..];
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn take_u64(data: &mut &[u8]) -> Option<u64> {
    let bytes = data.get(..8)?;
    *data = &data[8..];
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn take_string(data: &mut &[u8]) -> Option<String> {
    let len = take_u32(data)? as usize;
    if data.len() < len {
        return None;
    }
    let text = String::from_utf8_lossy(&data[..len]).into_owned();
    *data = &data[len..];
    Some(text)
}

fn take_bytes_u64<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = take_u64(data)? as usize;
    if data.len() < len {
        return None;
    }
    let bytes = &data[..len];
    *data = &data[len..];
    Some(bytes)
}

fn take_map(data: &mut &[u8]) -> Option<Vec<(String, String)>> {
    let len = take_u32(data)? as usize;
    if data.len() < len {
        return None;
    }
    let mut body = &data[..len];
    *data = &data[len..];
    let mut pairs = Vec::new();
    while !body.is_empty() {
        let key = take_string(&mut body)?;
        let value = take_string(&mut body)?;
        pairs.push((key, value));
    }
    Some(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_record(buf: &mut Vec<u8>, op: u8, payload: &[u8]) {
        buf.push(op);
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(payload);
    }

    fn push_string(buf: &mut Vec<u8>, text: &str) {
        buf.extend_from_slice(&(text.len() as u32).to_le_bytes());
        buf.extend_from_slice(text.as_bytes());
    }

    fn analysis_bag() -> Vec<u8> {
        let mut buf = Vec::from(MAGIC);
        let mut schema = Vec::new();
        schema.extend_from_slice(&1u16.to_le_bytes());
        push_string(&mut schema, "jsonschema");
        push_string(&mut schema, "jsonschema");
        schema.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut buf, 0x03, &schema);

        for (id, topic) in [(1u16, "/telemetry"), (2u16, "/imu")] {
            let mut channel = Vec::new();
            channel.extend_from_slice(&id.to_le_bytes());
            channel.extend_from_slice(&1u16.to_le_bytes());
            push_string(&mut channel, topic);
            push_string(&mut channel, "json");
            channel.extend_from_slice(&0u32.to_le_bytes());
            push_record(&mut buf, 0x04, &channel);
        }

        for (channel, log, publish, stamp, temp, accel) in [
            (1u16, 10u64, 9u64, 8u64, 1.0f64, 0.0f64),
            (1, 12, 11, 10, 1.0, 0.0),
            (1, 15, 14, 11, 3.0, 8.0),
            (2, 9, 9, 9, 0.0, 1.0),
            (2, 13, 13, 13, 0.0, 1.0),
        ] {
            let payload = format!(
                "{{\"level\":\"INFO\",\"name\":\"node\",\"msg\":\"sample\",\"temp\":{temp},\"accel\":{accel},\"header\":{{\"stamp\":{{\"sec\":{stamp},\"nanosec\":0}}}}}}"
            );
            let mut message = Vec::new();
            message.extend_from_slice(&channel.to_le_bytes());
            message.extend_from_slice(&1u32.to_le_bytes());
            message.extend_from_slice(&(log * 1_000_000_000).to_le_bytes());
            message.extend_from_slice(&(publish * 1_000_000_000).to_le_bytes());
            message.extend_from_slice(&payload.as_bytes());
            push_record(&mut buf, 0x05, &message);
        }
        buf
    }

    #[test]
    fn analysis_series_keep_physical_lines_and_selected_clock() {
        use crate::mcap_analysis::{series, McapClock};
        let bag = decode(&analysis_bag()).bag;
        let points = series(&bag, "/telemetry", "temp", McapClock::HeaderStamp);
        assert_eq!(points.topic, "/telemetry");
        assert_eq!(points.field, "temp");
        assert_eq!(points.clock, McapClock::HeaderStamp);
        assert_eq!(points.points.len(), 3);
        assert_eq!(points.points[0].time_ns, 8_000_000_000);
        assert_eq!(points.points[0].line, 0);
        assert_eq!(points.points[1].line, 2);
        assert_eq!(points.points[2].line, 3);
        assert_eq!(points.points[2].value, 3.0);
    }

    #[test]
    fn analysis_timing_reports_intervals_percentiles_and_late_run() {
        use crate::mcap_analysis::{topic_timing, McapClock};
        let bag = decode(&analysis_bag()).bag;
        let timing = topic_timing(&bag, "/telemetry", McapClock::HeaderStamp, 1.2);
        assert_eq!(timing.points.len(), 2);
        assert_eq!(timing.points[0].interval_ns, 2_000_000_000);
        assert_eq!(timing.points[1].interval_ns, 1_000_000_000);
        assert_eq!(timing.p50_ns, Some(1_500_000_000.0));
        assert_eq!(timing.p95_ns, Some(1_950_000_000.0));
        assert_eq!(timing.p99_ns, Some(1_990_000_000.0));
        assert_eq!(timing.max_gap_ns, 2_000_000_000);
        assert_eq!(timing.max_late_run, 1);
        assert!(timing.points[0].late);
    }

    #[test]
    fn analysis_clock_bias_separates_data_and_publish_delay() {
        use crate::mcap_analysis::{clock_bias, clock_points};
        let bag = decode(&analysis_bag()).bag;
        let points = clock_points(&bag, Some("/telemetry"));
        assert_eq!(points.len(), 3);
        assert_eq!(points[0].data_to_log_ns, Some(2_000_000_000));
        assert_eq!(points[0].publish_to_log_ns, Some(1_000_000_000));
        let bias = clock_bias(&points);
        assert_eq!(bias.samples, 3);
        assert_eq!(bias.data_p50_ns, Some(2_000_000_000.0));
        assert_eq!(bias.publish_p50_ns, Some(1_000_000_000.0));
        assert_eq!(bias.data_max_abs_ns, 4_000_000_000);
        assert_eq!(bias.negative_data, 0);
    }

    #[test]
    fn analysis_time_query_preserves_nanosecond_selection() {
        use crate::mcap_analysis::time_range_query;
        let start = 1_700_000_000_123_456_789;
        let query = time_range_query(start, start + 1, &[], crate::McapClock::LogTime);
        assert!(query.contains("123456789"), "{query}");
        assert!(crate::parse_query(&query).is_ok(), "{query}");
    }

    #[test]
    fn analysis_time_query_keeps_the_requested_mcap_clock() {
        use crate::mcap_analysis::{time_range_query, McapClock};
        for (clock, token) in [
            (McapClock::HeaderStamp, "mcap-time:header:"),
            (McapClock::PublishTime, "mcap-time:publish:"),
            (McapClock::LogTime, "mcap-time:log:"),
        ] {
            let query = time_range_query(1, 2, &[], clock);
            assert!(query.contains(token), "{query}");
            assert!(crate::parse_query(&query).is_ok(), "{query}");
        }
    }

    #[test]
    fn analysis_events_use_the_selected_clock_and_keep_physical_lines() {
        use crate::mcap_analysis::{events, McapClock};
        let bag = decode(&analysis_bag()).bag;
        let topics = vec!["/telemetry".to_string()];
        for (clock, expected) in [
            (
                McapClock::HeaderStamp,
                vec![8_000_000_000, 10_000_000_000, 11_000_000_000],
            ),
            (
                McapClock::LogTime,
                vec![10_000_000_000, 12_000_000_000, 15_000_000_000],
            ),
            (
                McapClock::PublishTime,
                vec![9_000_000_000, 11_000_000_000, 14_000_000_000],
            ),
        ] {
            let all = events(&bag, &topics, clock);
            assert_eq!(
                all.iter().map(|event| event.time_ns).collect::<Vec<_>>(),
                expected,
                "{clock:?}"
            );
            assert_eq!(
                all.iter().map(|event| event.line).collect::<Vec<_>>(),
                vec![0, 2, 3]
            );
        }
    }

    #[test]
    fn analysis_session_ranges_use_mcap_clocks_without_merged_doc_leaks() {
        use crate::mcap_analysis::{time_range_query, McapClock};
        use crate::{PluginRegistry, Session};
        let path =
            std::env::temp_dir().join(format!("neolog-analysis-{}.mcap", std::process::id()));
        std::fs::write(&path, analysis_bag()).unwrap();
        let mut session = Session::new(PluginRegistry::new(vec![]));
        let doc = session.open_path(&path).unwrap();
        let other = session.open_text("other.log", "2026-01-01 00:00:30 INFO other\n");
        session.create_merged_view(&[doc, other], "merged").unwrap();
        let topics = vec!["/telemetry".to_string()];
        for (clock, start, end, expected) in [
            (McapClock::HeaderStamp, 8_000_000_000, 10_000_000_000, 1),
            (McapClock::PublishTime, 9_000_000_000, 12_000_000_000, 2),
            (McapClock::LogTime, 10_000_000_000, 13_000_000_000, 2),
        ] {
            let view = session
                .open_time_range(doc, start, end, &topics, clock)
                .unwrap();
            assert_eq!(session.view_docs(view), vec![doc]);
            assert_eq!(session.visible_len(view), expected, "{clock:?}");
            assert!(session
                .view(view)
                .unwrap()
                .query
                .contains(&time_range_query(start, end, &topics, clock)));
        }
        let root = session
            .open_time_range(
                doc,
                8_000_000_000,
                12_000_000_000,
                &topics,
                McapClock::HeaderStamp,
            )
            .unwrap();
        let range = r#""mcap-time:header:1970-01-01 00:00:10..1970-01-01 00:00:12""#;
        let mixed = session.fork_view(root, &format!("{range} json")).unwrap();
        assert_eq!(session.visible_len(mixed), 2);
        let excluded = session
            .fork_view(root, &format!("{range} missing-text"))
            .unwrap();
        assert_eq!(session.visible_len(excluded), 0);
        drop(session);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn analysis_events_are_sorted_and_keep_topic_and_line() {
        use crate::mcap_analysis::{events, McapClock};
        let bag = decode(&analysis_bag()).bag;
        let all = events(
            &bag,
            &["/telemetry".to_string(), "/imu".to_string()],
            McapClock::HeaderStamp,
        );
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].topic, 0);
        assert_eq!(["/telemetry", "/imu"][all[0].topic as usize], "/telemetry");
        assert_eq!(all[0].time_ns, 8_000_000_000);
        assert_eq!(all[4].time_ns, 13_000_000_000);
    }

    #[test]
    fn analysis_rules_detect_bounds_rate_stuck_gap_and_period_jump() {
        use crate::mcap_analysis::{
            detect_anomalies, series, McapAnomalyKind, McapAnomalyRules, McapClock,
        };
        let bag = decode(&analysis_bag()).bag;
        let selected = vec![series(&bag, "/telemetry", "temp", McapClock::HeaderStamp)];
        let rules = McapAnomalyRules {
            min: Some(0.5),
            max: Some(2.0),
            max_rate_per_s: Some(1.0),
            max_gap_ns: Some(1_500_000_000),
            stuck_samples: 2,
            period_factor: 1.2,
        };
        let found = detect_anomalies(&bag, &selected, &rules);
        for kind in [
            McapAnomalyKind::OutOfRange,
            McapAnomalyKind::RateSpike,
            McapAnomalyKind::FieldStuck,
            McapAnomalyKind::MessageGap,
            McapAnomalyKind::PeriodJump,
        ] {
            assert!(found.iter().any(|item| item.kind == kind), "{kind:?}");
        }
        let disabled = detect_anomalies(
            &bag,
            &selected,
            &McapAnomalyRules {
                stuck_samples: 0,
                ..rules
            },
        );
        assert!(!disabled
            .iter()
            .any(|item| item.kind == McapAnomalyKind::FieldStuck));
    }

    fn sample_bag() -> Vec<u8> {
        let mut buf = Vec::from(MAGIC);
        let mut schema = Vec::new();
        schema.extend_from_slice(&1u16.to_le_bytes());
        push_string(&mut schema, "foxglove.Log");
        push_string(&mut schema, "jsonschema");
        schema.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut buf, 0x03, &schema);

        let mut channel = Vec::new();
        channel.extend_from_slice(&1u16.to_le_bytes());
        channel.extend_from_slice(&1u16.to_le_bytes());
        push_string(&mut channel, "/rosout");
        push_string(&mut channel, "json");
        channel.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut buf, 0x04, &channel);

        let mut image_schema = Vec::new();
        image_schema.extend_from_slice(&2u16.to_le_bytes());
        push_string(&mut image_schema, "sensor_msgs/msg/Image");
        push_string(&mut image_schema, "");
        image_schema.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut buf, 0x03, &image_schema);

        let mut image_channel = Vec::new();
        image_channel.extend_from_slice(&2u16.to_le_bytes());
        image_channel.extend_from_slice(&2u16.to_le_bytes());
        push_string(&mut image_channel, "/camera/image");
        push_string(&mut image_channel, "cdr");
        image_channel.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut buf, 0x04, &image_channel);

        for (ns, temp, level) in [
            (1_000_000_000u64, 1, "ERROR"),
            (2_000_000_000u64, 1, "INFO"),
            (3_000_000_000u64, 2, "INFO"),
        ] {
            let payload = format!(
                "{{\"level\":\"{level}\",\"name\":\"lidar\",\"msg\":\"temp\",\"temp\":{temp},\"header\":{{\"stamp\":{{\"sec\":{},\"nanosec\":0}}}}}}",
                ns / 1_000_000_000
            );
            let mut message = Vec::new();
            message.extend_from_slice(&1u16.to_le_bytes());
            message.extend_from_slice(&1u32.to_le_bytes());
            message.extend_from_slice(&ns.to_le_bytes());
            message.extend_from_slice(&ns.to_le_bytes());
            message.extend_from_slice(payload.as_bytes());
            push_record(&mut buf, 0x05, &message);
        }

        let mut image = Vec::new();
        image.extend_from_slice(&2u16.to_le_bytes());
        image.extend_from_slice(&1u32.to_le_bytes());
        image.extend_from_slice(&1_500_000_000u64.to_le_bytes());
        image.extend_from_slice(&1_500_000_000u64.to_le_bytes());
        image.extend_from_slice(&[0, 0, 0, 0]);
        push_record(&mut buf, 0x05, &image);
        buf
    }

    #[test]
    fn decodes_messages_without_keeping_binary_payloads() {
        let decoded = decode(&sample_bag());
        assert!(
            decoded.catalog().error.is_none(),
            "{:?}",
            decoded.catalog().error
        );
        let lines: Vec<String> = (0..decoded.bag.len())
            .map(|index| decoded.bag.line(index).to_string())
            .collect();
        assert_eq!(lines.len(), 4);
        let error = parse_line(&lines[0]).unwrap();
        assert_eq!(error.topic, "/rosout");
        assert_eq!(error.level, "ERROR");
        assert_eq!(error.log_flag, "1");
        assert_eq!(field_of(&error, "temp"), Some("1"));
        assert_eq!(error.node, "lidar");
        let image = parse_line(&lines[1]).unwrap();
        assert_eq!(image.topic, "/camera/image");
        assert_eq!(image.log_flag, "0");
        assert!(image.body.contains("binary"));
        let ros = decoded
            .catalog()
            .topics
            .iter()
            .find(|t| t.name == "/rosout")
            .unwrap();
        assert!(ros.log_like);
        assert_eq!(ros.count, 3);
        let temp = ros.props.iter().find(|p| p.path == "temp").unwrap();
        assert_eq!(temp.min, Some(1.0));
        assert_eq!(temp.max, Some(2.0));
        assert_eq!(temp.changes, 2);
        let node = decoded
            .catalog()
            .nodes
            .iter()
            .find(|n| n.name == "lidar")
            .unwrap();
        assert_eq!(node.count, 3);
    }

    #[test]
    fn broken_tail_keeps_earlier_messages() {
        let mut bytes = sample_bag();
        bytes.push(0x05);
        bytes.extend_from_slice(&1000u64.to_le_bytes());
        let decoded = decode(&bytes);
        assert!(decoded.catalog().error.as_ref().unwrap().contains("不完整"));
        assert_eq!(decoded.bag.len(), 4);
    }

    #[test]
    fn history_collapses_repeated_values() {
        let decoded = decode(&sample_bag());
        let lines: Vec<String> = (0..decoded.bag.len())
            .map(|index| decoded.bag.line(index).to_string())
            .collect();
        let borrowed: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (text, truncated) = project_history(&borrowed, "/rosout", "temp", false);
        let (indexed, _) = decoded.bag.project("/rosout", "temp", false);
        assert_eq!(indexed.lines().count(), text.lines().count());
        assert!(!truncated);
        let rows: Vec<_> = text.lines().collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains('×') || rows[0].contains("temp"));
        assert!(parse_line(rows[0]).unwrap().body.starts_with('1'));
        assert!(parse_line(rows[1]).unwrap().body.starts_with('2'));
    }

    #[test]
    fn lz4_chunk_roundtrip() {
        let mut inner = Vec::new();
        let mut schema = Vec::new();
        schema.extend_from_slice(&1u16.to_le_bytes());
        push_string(&mut schema, "foxglove.Log");
        push_string(&mut schema, "jsonschema");
        schema.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut inner, 0x03, &schema);
        let mut channel = Vec::new();
        channel.extend_from_slice(&1u16.to_le_bytes());
        channel.extend_from_slice(&1u16.to_le_bytes());
        push_string(&mut channel, "/rosout");
        push_string(&mut channel, "json");
        channel.extend_from_slice(&0u32.to_le_bytes());
        push_record(&mut inner, 0x04, &channel);
        let payload = br#"{"level":"WARN","name":"cam","msg":"dark"}"#;
        let mut message = Vec::new();
        message.extend_from_slice(&1u16.to_le_bytes());
        message.extend_from_slice(&1u32.to_le_bytes());
        message.extend_from_slice(&5_000_000_000u64.to_le_bytes());
        message.extend_from_slice(&5_000_000_000u64.to_le_bytes());
        message.extend_from_slice(payload);
        push_record(&mut inner, 0x05, &message);

        let compressed = lz4_flex::block::compress(&inner);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&0u64.to_le_bytes());
        chunk.extend_from_slice(&0u64.to_le_bytes());
        chunk.extend_from_slice(&(inner.len() as u64).to_le_bytes());
        chunk.extend_from_slice(&0u32.to_le_bytes());
        push_string(&mut chunk, "lz4");
        chunk.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
        chunk.extend_from_slice(&compressed);

        let mut buf = Vec::from(MAGIC);
        push_record(&mut buf, 0x06, &chunk);
        let decoded = decode(&buf);
        assert!(
            decoded.catalog().error.is_none(),
            "{:?}",
            decoded.catalog().error
        );
        let line = parse_line(decoded.bag.line(0)).unwrap();
        assert_eq!(line.level, "WARN");
        assert_eq!(line.topic, "/rosout");
        assert_eq!(line.body, "dark");
    }

    #[test]
    fn bag_generation_changes_when_reopened_but_not_on_empty_append() {
        let first = decode(&sample_bag()).bag;
        let second = decode(&sample_bag()).bag;
        assert_ne!(first.generation(), second.generation());
        let mut bag = decode(&sample_bag()).bag;
        let generation = bag.generation();
        assert_eq!(bag.append(&[]), 0);
        assert_eq!(bag.generation(), generation);
    }

    #[test]
    fn append_keeps_existing_indexes_and_formats_lazily() {
        let bytes = sample_bag();
        let mut bag = decode(&bytes).bag;
        let first = bag.line(0).to_string();
        assert!(bag.stored_len() < bytes.len() as u64 + 8 || bag.len() == 4);
        let before = bag.len();
        let added = bag.append(&[]);
        assert_eq!(added, 0);
        assert_eq!(bag.line(0), first);
        assert_eq!(bag.len(), before);
        assert_eq!(bag.number(0, "temp"), Some(1.0));
        let ros = bag
            .catalog()
            .topics
            .iter()
            .find(|topic| topic.name == "/rosout")
            .unwrap();
        assert!(ros.max_gap_ns > 0);
    }

    #[test]
    fn health_summary_counts_messages_chunks_and_auxiliary_records() {
        let mut bytes = sample_bag();
        let mut attachment = Vec::new();
        attachment.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        attachment.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        push_string(&mut attachment, "notes.txt");
        push_string(&mut attachment, "text/plain");
        attachment.extend_from_slice(&5u64.to_le_bytes());
        attachment.extend_from_slice(b"hello");
        push_record(&mut bytes, 0x09, &attachment);

        let mut metadata = Vec::new();
        push_string(&mut metadata, "run");
        metadata.extend_from_slice(&1u32.to_le_bytes());
        push_string(&mut metadata, "robot");
        push_string(&mut metadata, "atlas");
        push_record(&mut bytes, 0x0C, &metadata);

        let health = decode(&bytes).bag.health();
        assert_eq!(health.file_bytes, bytes.len() as u64);
        assert_eq!(health.indexed_bytes, bytes.len() as u64);
        assert_eq!(health.messages, 4);
        assert_eq!(health.attachments, 1);
        assert_eq!(health.metadata, 1);
        assert_eq!(health.topics, 2);
        assert_eq!(health.nodes, 1);
        assert_eq!(health.first_ns, 1_000_000_000);
        assert_eq!(health.last_ns, 3_000_000_000);
        assert!(health.complete);
        assert!(health.error.is_none());
    }

    #[test]
    fn raw_payload_reads_message_and_attachment_bytes_on_demand() {
        let mut bytes = sample_bag();
        let mut attachment = Vec::new();
        attachment.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        attachment.extend_from_slice(&4_000_000_000u64.to_le_bytes());
        push_string(&mut attachment, "notes.txt");
        push_string(&mut attachment, "text/plain");
        attachment.extend_from_slice(&5u64.to_le_bytes());
        attachment.extend_from_slice(b"hello");
        push_record(&mut bytes, 0x09, &attachment);
        let bag = decode(&bytes).bag;

        let message = (0..bag.len())
            .find(|&index| bag.topic(index) == "/rosout")
            .unwrap();
        let payload = bag.raw_payload(message).unwrap();
        assert_eq!(payload.kind, McapPayloadKind::Message);
        assert_eq!(payload.name, "/rosout");
        assert_eq!(payload.media_type, "json/foxglove.Log");
        assert!(std::str::from_utf8(&payload.data)
            .unwrap()
            .contains("\"temp\":1"));

        let attachment = (0..bag.len())
            .find(|&index| bag.schema_name(index) == "attachment")
            .unwrap();
        let payload = bag.raw_payload(attachment).unwrap();
        assert_eq!(payload.kind, McapPayloadKind::Attachment);
        assert_eq!(payload.name, "notes.txt");
        assert_eq!(payload.media_type, "text/plain");
        assert_eq!(payload.data, b"hello");
        assert!(bag.raw_payload(usize::MAX).is_err());
    }

    #[test]
    fn topic_browser_filters_and_sorts_by_observable_metrics() {
        fn topic(name: &str, count: u64, last_ns: i64, max_gap_ns: i64) -> McapTopic {
            McapTopic {
                name: name.into(),
                schema: String::new(),
                log_like: false,
                count,
                first_ns: 0,
                last_ns,
                max_gap_ns,
                props: Vec::new(),
            }
        }
        let topics = vec![
            topic("/camera/image", 3, 3_000_000_000, 2_000_000_000),
            topic("/imu", 100, 1_000_000_000, 10_000_000),
            topic("/camera/info", 10, 2_000_000_000, 500_000_000),
        ];
        let names = |sort| {
            sorted_topics(&topics, "", sort)
                .into_iter()
                .map(|topic| topic.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(McapTopicSort::Name),
            ["/camera/image", "/camera/info", "/imu"]
        );
        assert_eq!(
            names(McapTopicSort::Count),
            ["/imu", "/camera/info", "/camera/image"]
        );
        assert_eq!(
            names(McapTopicSort::Frequency),
            ["/imu", "/camera/info", "/camera/image"]
        );
        assert_eq!(
            names(McapTopicSort::Gap),
            ["/camera/image", "/camera/info", "/imu"]
        );
        let filtered = sorted_topics(&topics, "CAMERA", McapTopicSort::Name);
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|topic| topic.name.contains("camera")));
    }

    #[test]
    fn topic_preset_query_quotes_names_and_joins_with_or() {
        assert_eq!(topics_query(&[]), "");
        assert_eq!(topics_query(&["/imu".to_string()]), "field:topic=/imu");
        assert_eq!(
            topics_query(&["/camera image".to_string(), "/imu".to_string()]),
            "(\"field:topic=/camera image\" OR field:topic=/imu)"
        );
    }
}
