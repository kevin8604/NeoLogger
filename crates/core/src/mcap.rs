//! MCAP (Foxglove / rosbag2) reader.
//!
//! Files are indexed one record at a time. Slots keep physical record order,
//! independent of recording time and publisher clocks. Display strings and
//! decompressed chunks are shared across readers and evicted under byte limits.

mod attributes;
mod index;
#[cfg(test)]
mod index_tests;
mod native;
pub mod ros2;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::Mutex;

const MAX_RECORD: usize = 512 * 1024 * 1024;
const CHUNK_BUDGET: usize = 128 * 1024 * 1024;
const LINE_BUDGET: usize = 8 * 1024 * 1024;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8] = b"\x89MCAP0\r\n";
const BODY_LIMIT: usize = 4096;
const RAW_LIMIT: usize = 10_000;
static NEXT_BAG_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    pub index_status: &'static str,
    pub deferred_chunks: usize,
    pub decompressions: u64,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        (self.count - 1) as f64 / ((self.last_ns - self.first_ns) as f64 / 1_000_000_000.0)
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SchemaRec {
    definition: Option<String>,
    name: String,
    encoding: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ChannelRec {
    schema_id: u16,
    topic: String,
    encoding: String,
    node: String,
}

struct Built {
    channel_id: Option<u16>,
    order: i64,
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
    MessageFile {
        at: u64,
        len: u32,
    },
    MessageChunk {
        chunk: u32,
        at: u32,
        len: u32,
    },
    Attachment {
        at: u64,
        len: u32,
    },
    Metadata {
        at: u64,
        len: u32,
    },
    // Native Message Index points to the record prefix, not the message body.
    Indexed {
        chunk: u32,
        at: u32,
        channel_id: u16,
    },
    Note(u32),
}

struct Slot {
    log_ns: i64,
    stamp_ns: i64,
    publish_ns: i64,
    channel: u32,
    node: u16,
    level: u8,
    log_like: bool,
    loc: Loc,
    nums: Box<[(u16, f64)]>,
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

#[derive(Serialize, Deserialize)]
struct Chan {
    topic: String,
    schema: String,
    node: String,
}

#[derive(Serialize, Deserialize)]
struct ChunkMeta {
    at: u64,
    len: u32,
    compression: String,
}

#[derive(Default)]
struct Cache {
    chunks: VecDeque<(u32, Arc<Vec<u8>>)>,
    chunk_bytes: usize,
    health: Option<McapHealth>,
    decompressions: u64,
    read_error: Option<String>,
    lines: HashMap<usize, Arc<str>>,
    fifo: VecDeque<usize>,
    line_bytes: usize,
}

impl Cache {
    fn insert_line(&mut self, index: usize, text: Arc<str>) {
        if text.len() <= LINE_BUDGET {
            while self.line_bytes + text.len() > LINE_BUDGET || self.lines.len() >= 32768 {
                let Some(old) = self.fifo.pop_front() else {
                    break;
                };
                if let Some(evicted) = self.lines.remove(&old) {
                    self.line_bytes -= evicted.len();
                }
            }
            self.line_bytes += text.len();
            self.fifo.push_back(index);
            self.lines.insert(index, text);
        }
    }
}

// A seekable handle keeps rotation by rename independent of subsequent reads.
// Do not map live files: on Windows that would block truncation.
enum Storage {
    Memory(Vec<u8>),
    File {
        reader: Mutex<(BufReader<File>, u64)>,
        len: u64,
    },
}

impl Storage {
    fn len(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::File { len, .. } => *len,
        }
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|end| *end <= self.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        match self {
            Self::Memory(bytes) => buf.copy_from_slice(&bytes[offset as usize..end as usize]),
            Self::File { reader, .. } => {
                let (reader, pos) = &mut *reader.lock().unwrap();
                if *pos != offset {
                    if offset >= *pos && offset - *pos <= reader.buffer().len() as u64 {
                        // Sequential MCAP messages are separated by the record prefix.
                        reader.seek_relative((offset - *pos) as i64)?;
                    } else {
                        reader.seek(SeekFrom::Start(offset))?;
                    }
                }
                *pos = u64::MAX;
                reader.read_exact(buf)?;
                *pos = end;
            }
        }
        Ok(())
    }
}

pub struct McapBag {
    ros2: ros2::Decoders,
    generation: u64,
    index_status: &'static str,
    deferred_chunks: usize,
    storage: Storage,
    pending: Option<String>,
    topic_lines: HashMap<String, Vec<u32>>,
    log_order: Vec<u32>,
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
    catalog: McapCatalog,
    cache: Mutex<Cache>,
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
        let valid = is_mcap(&bytes);
        let mut bag = Self::empty(Storage::Memory(bytes));
        if !valid {
            bag.catalog.error = Some("不是 MCAP 文件".to_string());
            bag.push_note(
                bag.catalog
                    .error
                    .clone()
                    .unwrap_or_else(|| "不是 MCAP 文件".to_string()),
            );
            return bag;
        }
        bag.index_more(MAGIC.len() as u64, &mut |_, _| true)
            .unwrap();
        bag
    }

    pub(crate) fn from_file(
        path: &std::path::Path,
        file: File,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        let len = file.metadata()?.len();
        let reader = Mutex::new((BufReader::with_capacity(16 * 1024, file), 0));
        Self::empty(Storage::File { reader, len }).open_indexed(path, progress)
    }

    /// Slots keep physical record order. Display and analysis sort references only.
    fn index_more(
        &mut self,
        from: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<usize> {
        self.ros2.clear();
        self.cache.get_mut().unwrap().health = None;
        let before = self.slots.len();
        if self.pending.take().is_some() {
            self.catalog.error = None;
        }
        let summary = if from == MAGIC.len() as u64 && matches!(self.storage, Storage::File { .. })
        {
            native::Summary::load(self)
        } else {
            None
        };
        self.parse_from(from, progress, summary.as_ref())?;
        let expected = summary.and_then(|s| s.messages);
        if self.deferred_chunks > 0 && expected.is_some_and(|count| count != self.message_count()) {
            // Inconsistent statistics can mean an incomplete message index.
            let storage = std::mem::replace(&mut self.storage, Storage::Memory(Vec::new()));
            *self = Self::empty(storage);
            self.parse_from(from, progress, None)?;
        }
        if self.catalog.error.is_none() {
            self.catalog.error = self.pending.clone();
        } else {
            self.pending = None;
        }
        if self.slots.len() > before {
            self.finish_stats();
        }
        self.catalog.message_lines = self.slots.len();
        Ok(self.slots.len() - before)
    }

    pub fn append(&mut self, extra: &[u8]) -> usize {
        if extra.is_empty() {
            return 0;
        }
        let Storage::Memory(bytes) = &mut self.storage else {
            return 0;
        };
        bytes.extend_from_slice(extra);
        self.generation = NEXT_BAG_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.index_more(self.consumed, &mut |_, _| true).unwrap()
    }

    pub(crate) fn extend_file(&mut self, file: File, size: u64) {
        self.storage = Storage::File {
            reader: Mutex::new((BufReader::with_capacity(16 * 1024, file), 0)),
            len: size,
        };
        self.generation = NEXT_BAG_GENERATION.fetch_add(1, Ordering::Relaxed);
        self.index_status = "已追加 · 内存索引";
        self.index_more(self.consumed, &mut |_, _| true).unwrap();
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn catalog(&self) -> &McapCatalog {
        &self.catalog
    }

    fn message_count(&self) -> u64 {
        self.slots
            .iter()
            .filter(|slot| {
                matches!(
                    slot.loc,
                    Loc::MessageFile { .. } | Loc::MessageChunk { .. } | Loc::Indexed { .. }
                )
            })
            .count() as u64
    }

    pub fn health(&self) -> McapHealth {
        let mut result = self.index_health();
        let cache = self.cache.lock().unwrap();
        result.decompressions = cache.decompressions;
        if let Some(error) = &cache.read_error {
            result.error = Some(error.clone());
            result.complete = false;
        }
        result
    }

    fn index_health(&self) -> McapHealth {
        if let Some(health) = &self.cache.lock().unwrap().health {
            return health.clone();
        }
        let mut health = McapHealth {
            index_status: self.index_status,
            deferred_chunks: self.deferred_chunks,
            file_bytes: self.storage.len(),
            indexed_bytes: self.consumed,
            complete: self.consumed == self.storage.len() && self.catalog.error.is_none(),
            error: self.catalog.error.clone().or_else(|| self.pending.clone()),
            ..McapHealth::default()
        };
        let mut topics = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        for (index, slot) in self.slots.iter().enumerate() {
            match slot.loc {
                Loc::MessageFile { .. } | Loc::MessageChunk { .. } | Loc::Indexed { .. } => {
                    topics.insert(self.topic(index));
                    let node = self.node(index);
                    if !node.is_empty() {
                        nodes.insert(node);
                    }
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
        health.topics = topics.len();
        health.nodes = nodes.len();
        for chunk in &self.chunks {
            *health
                .compression
                .entry(chunk.compression.clone())
                .or_default() += 1;
        }
        self.cache.lock().unwrap().health = Some(health.clone());
        health
    }

    pub fn payload_kind(&self, index: usize) -> Option<McapPayloadKind> {
        match self.slots.get(index)?.loc {
            Loc::MessageFile { .. } | Loc::MessageChunk { .. } | Loc::Indexed { .. } => {
                Some(McapPayloadKind::Message)
            }
            Loc::Attachment { .. } => Some(McapPayloadKind::Attachment),
            Loc::Metadata { .. } => Some(McapPayloadKind::Metadata),
            Loc::Note(_) => None,
        }
    }

    /// The Topic index is ordered by header stamp (recording time fallback), then line ID.
    pub fn previous_message(&self, index: usize) -> Option<usize> {
        if self.payload_kind(index)? != McapPayloadKind::Message {
            return None;
        }
        let ids = self.topic_lines.get(self.topic(index))?;
        let key = (self.slots[index].order(), index);
        let pos = ids.partition_point(|&id| (self.slots[id as usize].order(), id as usize) < key);
        ids[..pos]
            .iter()
            .rev()
            .map(|&i| i as usize)
            .find(|&i| self.payload_kind(i) == Some(McapPayloadKind::Message))
    }

    pub fn raw_payload(&self, index: usize) -> Result<McapPayload, String> {
        self.payload_prefix(index, usize::MAX)
            .map(|(payload, _)| payload)
    }

    /// Copy only the requested preview, including for large images and attachments.
    pub fn payload_prefix(
        &self,
        index: usize,
        limit: usize,
    ) -> Result<(McapPayload, usize), String> {
        let slot = self
            .slots
            .get(index)
            .ok_or_else(|| "消息行不存在".to_string())?;
        self.with_record(index, |record| match slot.loc {
            Loc::MessageFile { .. } | Loc::MessageChunk { .. } | Loc::Indexed { .. } => {
                let payload = message_payload(record).ok_or_else(|| "消息头不完整".to_string())?;
                Ok((
                    McapPayload {
                        kind: McapPayloadKind::Message,
                        name: self.topic(index).to_string(),
                        media_type: self.schema_name(index).to_string(),
                        data: payload[..limit.min(payload.len())].to_vec(),
                    },
                    payload.len(),
                ))
            }
            Loc::Attachment { .. } => {
                let (_, name, media_type, data) =
                    attachment_parts(record).ok_or_else(|| "附件记录不完整".to_string())?;
                Ok((
                    McapPayload {
                        kind: McapPayloadKind::Attachment,
                        name,
                        media_type,
                        data: data[..limit.min(data.len())].to_vec(),
                    },
                    data.len(),
                ))
            }
            Loc::Metadata { .. } => Ok((
                McapPayload {
                    kind: McapPayloadKind::Metadata,
                    name: self.topic(index).to_string(),
                    media_type: "application/x-mcap-metadata".to_string(),
                    data: record[..limit.min(record.len())].to_vec(),
                },
                record.len(),
            )),
            Loc::Note(_) => unreachable!(),
        })?
    }

    pub fn catalog_mut(&mut self) -> &mut McapCatalog {
        &mut self.catalog
    }

    /// How many file bytes are already in the index. Follow reads past this.
    pub fn stored_len(&self) -> u64 {
        self.storage.len()
    }

    pub fn clock(&self, index: usize) -> i64 {
        self.slots[index].log_ns
    }

    pub fn timestamps(&self, index: usize) -> (i64, i64, i64) {
        let slot = &self.slots[index];
        let publish = if matches!(slot.loc, Loc::Indexed { .. }) {
            self.with_record(index, |data| {
                u64_ns(u64::from_le_bytes(data[14..22].try_into().unwrap()))
            })
            .unwrap_or(0)
        } else {
            slot.publish_ns
        };
        (slot.log_ns, publish, slot.stamp_ns)
    }

    /// Accessing log or header time never triggers payload reads.
    pub fn clock_time(&self, index: usize, clock: crate::McapClock) -> i64 {
        let slot = &self.slots[index];
        match clock {
            crate::McapClock::HeaderStamp => slot.order(),
            crate::McapClock::LogTime => slot.log_ns,
            crate::McapClock::PublishTime => {
                let (log, publish, stamp) = self.timestamps(index);
                crate::mcap_analysis::clock_time(clock, log, publish, stamp)
            }
        }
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

    pub fn line(&self, index: usize) -> Arc<str> {
        if let Some(text) = self.cache.lock().unwrap().lines.get(&index) {
            return text.clone();
        }
        let text: Arc<str> = self.render(index).into();
        let mut cache = self.cache.lock().unwrap();
        cache.insert_line(index, text.clone());
        text
    }

    /// Change-only or raw history for one property. Points use `header.stamp`
    /// when the message has one. The text is a separate document, not new
    /// rows of this bag.
    pub fn project(&self, topic: &str, field: &str, raw: bool) -> (String, bool) {
        let field_id = self.field_id(field);
        let points = self.topic_lines(topic).filter_map(|index| {
            let value = if let Some(number) = field_id.and_then(|id| self.number_by_id(index, id)) {
                format_number(number)
            } else {
                let text = self.line(index);
                let parsed = parse_line(&text)?;
                field_of(&parsed, field)
                    .filter(|v| !v.is_empty())?
                    .to_string()
            };
            Some((self.slots[index].order(), value, self.node(index)))
        });
        render_points(points, topic, field, raw)
    }

    fn empty(storage: Storage) -> Self {
        Self {
            ros2: Default::default(),
            index_status: "内存索引",
            deferred_chunks: 0,
            generation: NEXT_BAG_GENERATION.fetch_add(1, Ordering::Relaxed),
            storage,
            pending: None,
            topic_lines: HashMap::new(),
            log_order: Vec::new(),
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
            catalog: McapCatalog::default(),
            cache: Mutex::new(Cache::default()),
        }
    }

    fn parse_from(
        &mut self,
        mut offset: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
        summary: Option<&native::Summary>,
    ) -> io::Result<()> {
        let size = self.storage.len();
        let mut data = Vec::new();
        let mut past_data_end = false;
        while offset < size {
            if !progress(offset, size) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut header = [0u8; 9];
            if size - offset < 9 {
                if size - offset == 8
                    && self.storage.read(offset, &mut header[..8]).is_ok()
                    && is_mcap(&header[..8])
                {
                    offset = size;
                } else {
                    self.pending = Some(format!("停在偏移 {offset}: 记录头不完整"));
                }
                break;
            }
            if let Err(err) = self.storage.read(offset, &mut header) {
                self.pending = Some(format!("读取偏移 {offset} 失败: {err}"));
                break;
            }
            let op = header[0];
            let len = u64::from_le_bytes(header[1..].try_into().unwrap());
            let start = offset + 9;
            let Some(end) = start.checked_add(len).filter(|end| *end <= size) else {
                self.pending = Some(format!("停在偏移 {offset}: 记录不完整"));
                break;
            };
            // The summary only repeats declarations. In particular, never let
            // a damaged summary overwrite schemas from the data section.
            past_data_end |= op == 0x0f;
            if past_data_end || !matches!(op, 0x03..=0x06 | 0x09 | 0x0c) {
                offset = end;
                continue;
            }
            if len > MAX_RECORD as u64 {
                self.catalog.error = Some(format!("偏移 {offset}: 单条记录超过 512 MiB，已跳过"));
                offset = end;
                continue;
            }
            if op == 0x06 {
                if let Some(next) = summary.and_then(|s| s.defer(self, start, end)) {
                    offset = next;
                    continue;
                }
            }
            data.resize(len as usize, 0);
            if let Err(err) = self.storage.read(start, &mut data) {
                self.pending = Some(format!("读取偏移 {start} 失败: {err}"));
                break;
            }
            match op {
                0x03 => {
                    if let Some((id, rec)) = parse_schema(&data) {
                        self.schemas.insert(id, rec);
                    }
                }
                0x04 => {
                    if let Some((id, rec)) = parse_channel(&data) {
                        self.remember_channel(id, rec);
                    }
                }
                0x05 => {
                    if let Some(message) =
                        parse_message(&data, &self.schemas, &self.schema_channels)
                    {
                        self.push_built(
                            &message,
                            Loc::MessageFile {
                                at: start,
                                len: len as u32,
                            },
                        );
                    }
                }
                0x06 => {
                    let chunk = self.chunks.len() as u32;
                    self.chunks.push(ChunkMeta {
                        at: start,
                        len: len as u32,
                        compression: chunk_compression(&data),
                    });
                    let parsed = inflate_chunk(&data).and_then(|raw| {
                        if matches!(raw, std::borrow::Cow::Owned(_)) {
                            self.cache.get_mut().unwrap().decompressions += 1;
                        }
                        // Uncompressed chunks can address the message directly in the file.
                        let base = match &raw {
                            std::borrow::Cow::Borrowed(slice) => {
                                Some(start + (data.len() - slice.len()) as u64)
                            }
                            _ => None,
                        };
                        self.walk_uncompressed(&raw, chunk, base)
                    });
                    if let Err(message) = parsed {
                        self.catalog.error =
                            Some(format!("Chunk {chunk} 偏移 {offset}: {message}"));
                    }
                }
                0x09 => {
                    if let Some(message) = parse_attachment(&data) {
                        self.push_built(
                            &message,
                            Loc::Attachment {
                                at: start,
                                len: len as u32,
                            },
                        );
                    }
                }
                0x0C => {
                    if let Some(message) = parse_metadata(&data) {
                        self.push_built(
                            &message,
                            Loc::Metadata {
                                at: start,
                                len: len as u32,
                            },
                        );
                    }
                }
                _ => {}
            }
            offset = end;
        }
        self.consumed = offset;
        self.catalog.consumed = self.consumed;
        Ok(())
    }

    fn walk_uncompressed(
        &mut self,
        raw: &[u8],
        chunk: u32,
        base: Option<u64>,
    ) -> Result<(), String> {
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
                    if let Some(message) = parse_message(data, &self.schemas, &self.schema_channels)
                    {
                        self.push_built(
                            &message,
                            match base {
                                Some(base) => Loc::MessageFile {
                                    at: base + start as u64,
                                    len: len as u32,
                                },
                                None => Loc::MessageChunk {
                                    chunk,
                                    at: start as u32,
                                    len: len as u32,
                                },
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
        let id = self.slots.len() as u32;
        if let Some(ids) = self.topic_lines.get_mut(&message.topic) {
            ids.push(id)
        } else {
            self.topic_lines.insert(message.topic.clone(), vec![id]);
        }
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
            log_ns: message.log_ns,
            stamp_ns: message.stamp_ns,
            publish_ns: message.publish_ns,
            channel,
            node,
            level: level_code(&message.level),
            log_like: message.log_like,
            loc,
            nums: nums.into_boxed_slice(),
        });
    }

    fn channel_for(&mut self, message: &Built) -> u32 {
        if let Some(index) = message.channel_id.and_then(|id| self.channel_ids.get(&id)) {
            return *index;
        }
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
            log_ns: 1,
            stamp_ns: 0,
            publish_ns: 0,
            channel,
            node: 0,
            level: level_code("ERROR"),
            log_like: true,
            loc: Loc::Note(note),
            nums: Box::default(),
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

    /// Only allocate a permutation for files whose recording times are out of order.
    pub fn log_line(&self, row: usize) -> usize {
        self.log_order.get(row).map_or(row, |line| *line as usize)
    }
    /// Pre-physical-ID snapshots used header time as their bookmark index.
    pub(crate) fn legacy_order(&self) -> Vec<u32> {
        let mut ids: Vec<_> = (0..self.len() as u32).collect();
        ids.sort_unstable_by_key(|id| (self.slots[*id as usize].order(), *id));
        ids
    }

    pub fn has_log_permutation(&self) -> bool {
        !self.log_order.is_empty()
    }

    pub fn topic_lines(&self, topic: &str) -> impl Iterator<Item = usize> + '_ {
        self.topic_lines
            .get(topic)
            .into_iter()
            .flatten()
            .map(|id| *id as usize)
    }

    fn finish_stats(&mut self) {
        let slots = &self.slots;
        let recording = |i: &u32| (slots[*i as usize].log_ns, *i);
        if !slots
            .windows(2)
            .all(|pair| pair[0].log_ns <= pair[1].log_ns)
        {
            self.log_order = (0..slots.len() as u32).collect();
            self.log_order.sort_unstable_by_key(recording);
        }
        let mut nodes: HashMap<&str, (i64, i64)> = HashMap::new();
        for slot in slots {
            let stamp = slot.order();
            let node = &self.nodes[slot.node as usize];
            if !node.is_empty() {
                let entry = nodes.entry(node).or_insert((stamp, stamp));
                entry.0 = entry.0.min(stamp);
                entry.1 = entry.1.max(stamp);
            }
        }
        for node in &mut self.catalog.nodes {
            if let Some(&(first, last)) = nodes.get(node.name.as_str()) {
                node.first_ns = first;
                node.last_ns = last;
            }
        }
        for topic in &mut self.catalog.topics {
            let Some(ids) = self.topic_lines.get_mut(&topic.name) else {
                continue;
            };
            let stamp = |id: u32| slots[id as usize].order();
            if !ids.is_sorted_by_key(|id| stamp(*id)) {
                ids.sort_unstable_by_key(|id| (stamp(*id), *id));
            }
            topic.first_ns = stamp(ids[0]);
            topic.last_ns = stamp(*ids.last().unwrap());
            topic.max_gap_ns = ids
                .windows(2)
                .map(|pair| stamp(pair[1]) - stamp(pair[0]))
                .max()
                .unwrap_or(0);
            let mut latest = HashMap::new();
            for &id in ids.iter().rev() {
                for &(key, value) in &slots[id as usize].nums {
                    latest.entry(key).or_insert(value);
                }
                if latest.len() == topic.props.len() {
                    break;
                }
            }
            for (key, value) in latest {
                if let Some(prop) = topic
                    .props
                    .iter_mut()
                    .find(|p| p.path == self.field_names[key as usize])
                {
                    prop.last = format_number(value);
                }
            }
        }
    }

    fn render(&self, index: usize) -> String {
        let loc = self.slots[index].loc;
        if let Loc::Note(note) = loc {
            return self.notes[note as usize].clone();
        }
        self.with_record(index, |data| self.render_record(loc, data))
            .unwrap_or_else(|err| self.fallback_line(index, &err))
    }

    fn with_record<T>(&self, index: usize, read: impl FnOnce(&[u8]) -> T) -> Result<T, String> {
        let slot = &self.slots[index];
        let result = (|| {
            let data;
            let raw;
            let record = match slot.loc {
                Loc::MessageFile { at, len }
                | Loc::Attachment { at, len }
                | Loc::Metadata { at, len } => match &self.storage {
                    Storage::Memory(bytes) => {
                        let start = usize::try_from(at).map_err(|_| "记录偏移溢出")?;
                        bytes
                            .get(start..start.checked_add(len as usize).ok_or("记录长度溢出")?)
                            .ok_or("消息超出录包边界")?
                    }
                    Storage::File { .. } => {
                        data = self.slice_file(at, len)?;
                        data.as_slice()
                    }
                },
                Loc::MessageChunk { chunk, at, len } => {
                    raw = self.chunk_bytes(chunk)?;
                    let start = at as usize;
                    raw.get(start..start + len as usize)
                        .ok_or("Chunk 记录超出解压结果")?
                }
                Loc::Indexed {
                    chunk,
                    at,
                    channel_id,
                } => {
                    raw = self.chunk_bytes(chunk)?;
                    native::message_at(&raw, at, channel_id, slot.log_ns)
                        .ok_or("消息索引与 Chunk 内容不符")?
                }
                Loc::Note(_) => return Err(String::from("这一行没有原始载荷")),
            };
            Ok(read(record))
        })();
        if let Err(message) = &result {
            self.cache.lock().unwrap().read_error = Some(format!("记录 {} · {message}", index + 1));
        }
        result
    }

    fn render_record(&self, loc: Loc, data: &[u8]) -> String {
        match loc {
            Loc::Attachment { .. } => parse_attachment(data)
                .map(|message| format_message(&message))
                .unwrap_or_else(|| {
                    "MCAP\t0\tERROR\t/\tmcap\t1\t-\t0\t0\tseries:-\t附件无法读取".into()
                }),
            Loc::Metadata { .. } => parse_metadata(data)
                .map(|message| format_message(&message))
                .unwrap_or_else(|| {
                    "MCAP\t0\tERROR\t/\tmcap\t1\t-\t0\t0\tseries:-\t元数据无法读取".into()
                }),
            _ => parse_message(data, &self.schemas, &self.schema_channels)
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

    fn slice_file(&self, at: u64, len: u32) -> Result<Vec<u8>, String> {
        let mut data = vec![0; len as usize];
        self.storage
            .read(at, &mut data)
            .map_err(|err| format!("偏移 {at}: {err}"))?;
        Ok(data)
    }

    fn chunk_bytes(&self, chunk: u32) -> Result<Arc<Vec<u8>>, String> {
        let mut cache = self.cache.lock().unwrap();
        if let Some(pos) = cache.chunks.iter().position(|(id, _)| *id == chunk) {
            let entry = cache.chunks.remove(pos).unwrap();
            let raw = entry.1.clone();
            cache.chunks.push_front(entry);
            return Ok(raw);
        }
        let meta = &self.chunks[chunk as usize];
        let data = self.slice_file(meta.at, meta.len)?;
        let raw = Arc::new(inflate_chunk(&data)?.into_owned());
        cache.decompressions += 1;
        if raw.capacity() <= CHUNK_BUDGET {
            while cache.chunk_bytes + raw.capacity() > CHUNK_BUDGET || cache.chunks.len() >= 64 {
                let Some((_, old)) = cache.chunks.pop_back() else {
                    break;
                };
                cache.chunk_bytes -= old.capacity();
            }
            cache.chunk_bytes += raw.capacity();
            cache.chunks.push_front((chunk, raw.clone()));
        }
        Ok(raw)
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
        points.push((stamp, value.to_string(), parsed.node));
    }
    render_points(points, topic, field, raw)
}

fn render_points<'a>(
    points: impl IntoIterator<Item = (i64, String, &'a str)>,
    topic: &str,
    field: &str,
    raw: bool,
) -> (String, bool) {
    let mut text = String::new();
    if raw {
        for (index, (stamp, value, node)) in points.into_iter().enumerate() {
            if index == RAW_LIMIT {
                return (text, true);
            }
            text.push_str(&history_line(stamp, topic, field, node, &value, 1, true));
            text.push('\n');
        }
    } else {
        let mut run_stamp = 0i64;
        let mut run_value = String::new();
        let mut run_node = "";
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
            if run_count > 0 && run_value == value && run_node == node {
                run_count += 1;
            } else {
                flush(&mut text, run_stamp, &run_value, run_node, run_count);
                run_stamp = stamp;
                run_node = node;
                run_value = value;
                run_count = 1;
            }
        }
        flush(&mut text, run_stamp, &run_value, run_node, run_count);
    }
    (text, false)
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

/// Match the same tokens that the MCAP display plugin exposes. Use an
/// anchored field-list match for values that the query grammar cannot quote.
pub fn property_query(topic: &str, field: &str, value: &str) -> String {
    let field = sanitize_token(field);
    let value = sanitize_token(value);
    let scope = field_term("topic", topic);
    if !value.is_empty()
        && !value.starts_with('=')
        && !value.ends_with(')')
        && !field.contains(['=', '~'])
        && !field.contains(['"', '<', '>'])
        && !value.contains(['"', '<', '>'])
    {
        return format!("{scope} {}", field_term(&field, &value));
    }
    let token = regex::escape(&format!("{field}:{value}"))
        .replace('"', r"\x22")
        .replace(' ', r"\x20");
    format!(r#"{scope} "re-s:^MCAP\t(?:[^\t]*\t){{8}}(?:[^\t]*;)?{token}(?:;|\t)""#)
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

fn inflate_chunk(data: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>, String> {
    let (compression, records, size) = chunk_parts(data)?;
    let raw = if compression.is_empty() {
        std::borrow::Cow::Borrowed(records)
    } else {
        std::borrow::Cow::Owned(inflate(&compression, records, size)?)
    };
    if raw.len() != size {
        return Err("Chunk 解压长度不匹配".into());
    }
    let crc = u32::from_le_bytes(data[24..28].try_into().unwrap());
    if crc != 0 && crc32fast::hash(&raw) != crc {
        return Err("Chunk CRC 校验失败".into());
    }
    Ok(raw)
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
    let size = usize::try_from(take_u64(&mut rest).unwrap()).map_err(|_| "Chunk 长度无效")?;
    if size > MAX_RECORD {
        return Err("Chunk 解压后超过 512 MiB".into());
    }
    let _crc = take_u32(&mut rest).unwrap();
    let compression = take_string(&mut rest)
        .ok_or("Chunk 压缩字段无效")?
        .to_string();
    let records = take_bytes_u64(&mut rest).ok_or("Chunk 数据无效")?;
    if !rest.is_empty() {
        return Err("Chunk 长度无效".into());
    }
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
        "lz4" if data.starts_with(&[4, 34, 77, 24]) => {
            let mut raw = Vec::new();
            lz4_flex::frame::FrameDecoder::new(data)
                .take(size as u64 + 1)
                .read_to_end(&mut raw)
                .map_err(|err| format!("lz4 frame: {err}"))?;
            Ok(raw)
        }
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
    let definition = if matches!(
        encoding.to_ascii_lowercase().as_str(),
        "ros2msg" | "ros2idl" | "idl"
    ) {
        take_u32(&mut rest).and_then(|len| {
            let len = len as usize;
            if len == 0 || len > ros2::MAX_SOURCE {
                return None;
            }
            std::str::from_utf8(rest.get(..len)?)
                .ok()
                .map(str::to_owned)
        })
    } else {
        None
    };
    Some((
        id,
        SchemaRec {
            name,
            encoding,
            definition,
        },
    ))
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
        channel_id: Some(channel_id),
        order,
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

fn parse_attachment(data: &[u8]) -> Option<Built> {
    let (log_time, name, media, bytes) = attachment_parts(data)?;
    Some(Built {
        channel_id: None,
        order: u64_ns(log_time),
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

fn attachment_parts(data: &[u8]) -> Option<(u64, String, String, &[u8])> {
    let mut rest = data;
    let log_time = take_u64(&mut rest)?;
    let _create = take_u64(&mut rest)?;
    let name = take_string(&mut rest)?.to_string();
    let media = take_string(&mut rest)?.to_string();
    let bytes = take_bytes_u64(&mut rest)?;
    Some((log_time, name, media, bytes))
}

fn parse_metadata(data: &[u8]) -> Option<Built> {
    let mut rest = data;
    let name = take_string(&mut rest)?;
    let map = take_map(&mut rest).unwrap_or_default();
    let body = map
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(" ");
    Some(Built {
        channel_id: None,
        order: 1,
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
    let len = usize::try_from(take_u64(data)?).ok()?;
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

    pub(super) fn push_record(buf: &mut Vec<u8>, op: u8, payload: &[u8]) {
        buf.push(op);
        buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        buf.extend_from_slice(payload);
    }

    pub(super) fn push_string(buf: &mut Vec<u8>, text: &str) {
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
            message.extend_from_slice(payload.as_bytes());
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
        assert_eq!(points.points[1].line, 1);
        assert_eq!(points.points[2].line, 2);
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
                vec![0, 1, 2]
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

    pub(super) fn sample_bag() -> Vec<u8> {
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
        let image = parse_line(&lines[3]).unwrap();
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

    pub(super) fn wrapped_chunk(raw: &[u8], compression: &str, encoded: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 16];
        data.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        data.extend_from_slice(&crc32fast::hash(raw).to_le_bytes());
        push_string(&mut data, compression);
        data.extend_from_slice(&(encoded.len() as u64).to_le_bytes());
        data.extend_from_slice(encoded);
        data
    }

    #[test]
    fn standard_frames_crc_trailing_magic_and_cache_reuse() {
        use std::io::Write;
        let bytes = sample_bag();
        let inner = &bytes[MAGIC.len()..];
        let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
        encoder.write_all(inner).unwrap();
        for (compression, encoded) in [
            ("lz4", encoder.finish().unwrap()),
            ("zstd", zstd::bulk::compress(inner, 1).unwrap()),
            ("", inner.to_vec()),
        ] {
            let mut chunk = wrapped_chunk(inner, compression, &encoded);
            let mut buf = MAGIC.to_vec();
            push_record(&mut buf, 6, &chunk);
            buf.extend_from_slice(MAGIC);
            let bag = McapBag::open(buf);
            assert!(bag.health().complete, "{:?}", bag.health());
            assert_eq!(bag.len(), 4);
            assert!(bag.cache.lock().unwrap().lines.is_empty());
            let first = bag.line(0);
            assert!(Arc::ptr_eq(&first, &bag.line(0)));
            assert!(first.contains("ERROR"));
            if !compression.is_empty() {
                let raw = bag.chunk_bytes(0).unwrap();
                assert!(Arc::ptr_eq(&raw, &bag.chunk_bytes(0).unwrap()));
            }
            chunk[24] ^= 1;
            assert!(inflate_chunk(&chunk).unwrap_err().contains("CRC"));
            chunk[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
            assert!(inflate_chunk(&chunk).is_err());
        }
    }

    #[test]
    fn caches_evict_without_invalidating_held_references() {
        let data = sample_bag();
        let inner = &data[MAGIC.len()..];
        let chunk = wrapped_chunk(inner, "lz4", &lz4_flex::block::compress(inner));
        let mut buf = MAGIC.to_vec();
        for _ in 0..65 {
            push_record(&mut buf, 6, &chunk);
        }
        let bag = McapBag::open(buf);
        let first = bag.chunk_bytes(0).unwrap();
        for i in 1..65 {
            bag.chunk_bytes(i).unwrap();
        }
        assert_eq!(bag.cache.lock().unwrap().chunks.len(), 64);
        assert!(!Arc::ptr_eq(&first, &bag.chunk_bytes(0).unwrap()));
        assert_eq!(first.as_slice(), inner);
        let held = bag.line(0);
        // Exercise the real byte limit with one large cached line.
        bag.cache
            .lock()
            .unwrap()
            .insert_line(usize::MAX, Arc::from("x".repeat(LINE_BUDGET)));
        assert_eq!(bag.cache.lock().unwrap().line_bytes, LINE_BUDGET);
        bag.line(1);
        assert!(bag.cache.lock().unwrap().line_bytes < LINE_BUDGET);
        assert!(!bag.cache.lock().unwrap().lines.contains_key(&0));
        assert!(held.contains("ERROR"));
    }

    #[test]
    fn partial_record_is_retried_without_duplicating_rows() {
        let data = sample_bag();
        let cut = data.len() - 2;
        let mut bag = McapBag::open(data[..cut].to_vec());
        assert_eq!(bag.len(), 3);
        assert!(bag.health().error.is_some());
        assert_eq!(bag.append(&data[cut..]), 1);
        assert!(bag.health().complete);
        assert_eq!(bag.topic(3), "/camera/image");
        assert_eq!(bag.log_line(1), 3);
        assert_eq!(
            bag.catalog()
                .topics
                .iter()
                .find(|t| t.name == "/rosout")
                .unwrap()
                .hz(),
            1.0
        );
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
        let rendered = decoded.bag.line(0);
        let line = parse_line(&rendered).unwrap();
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
        assert_eq!(&*bag.line(0), first);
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
    fn bounded_previews_and_previous_message_use_topic_index() {
        let bag = decode(&analysis_bag()).bag;
        assert_eq!(bag.previous_message(0), None);
        assert_eq!(bag.previous_message(3), None);
        assert_eq!(bag.previous_message(4), Some(3));
        let all = bag.raw_payload(2).unwrap();
        let (preview, len) = bag.payload_prefix(2, 5).unwrap();
        assert_eq!(len, all.data.len());
        assert_eq!(preview.data, &all.data[..5]);
        assert!(bag.payload_prefix(bag.len(), 2).is_err());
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
