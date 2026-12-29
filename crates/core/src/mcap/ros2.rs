//! Lazy ROS 2 message definitions. Only schema text belongs in the persistent
//! index. A user override can therefore be applied without touching a chunk.
use super::*;
use serde_json::Value;
use std::sync::RwLock;

pub const MAX_SOURCE: usize = 1024 * 1024;
const MAX_FIELDS: usize = 8192;
const MAX_DEPTH: usize = 32;
const MAX_ELEMENTS: usize = 4096;
const MAX_VALUES: usize = 16384;
const MAX_STRING: usize = 1024 * 1024;
type Attributes = BTreeMap<String, Value>;

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Definitions {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<String, BTreeMap<String, Choice>>,
    #[serde(skip)]
    pub file: String,
    /// Canonical package/msg/Type => definition, optionally including MSG blocks.
    pub types: BTreeMap<String, String>,
    /// Derived from watched files. Never copy these into manual overrides.
    #[serde(skip)]
    pub directory: Arc<BTreeMap<String, String>>,
    /// Fallback for channels recorded without a usable ROS type name.
    pub topics: BTreeMap<String, String>,
}

mod versions;
pub use versions::{Choice, Version};
pub struct Channel<'a> {
    pub id: u16,
    pub topic: &'a str,
    pub name: &'a str,
    pub embedded: Option<&'a str>,
}

type Compiled = Result<Option<Arc<Message>>, String>;
#[derive(Default)]
struct State {
    definitions: Arc<Definitions>,
    channels: HashMap<u16, Compiled>,
}
#[derive(Default)]
pub(super) struct Decoders {
    state: RwLock<State>,
    revision: AtomicU64,
}
impl Decoders {
    pub(super) fn clear(&mut self) {
        self.state.get_mut().unwrap().channels.clear();
    }
}
pub(super) fn cdr_encoding(s: &str) -> bool {
    ["cdr", "cdr2", "xcdr2"]
        .iter()
        .any(|name| s.eq_ignore_ascii_case(name))
}
impl McapBag {
    pub fn is_cdr(&self, i: usize) -> bool {
        self.slots.get(i).is_some_and(|slot| {
            self.channels[slot.channel as usize]
                .schema
                .split('/')
                .next()
                .is_some_and(cdr_encoding)
        })
    }
    fn ros_channel(&self, id: u16) -> Option<Channel<'_>> {
        let ch = self.schema_channels.get(&id)?;
        if !cdr_encoding(&ch.encoding) {
            return None;
        }
        let s = self.schemas.get(&ch.schema_id);
        Some(Channel {
            id,
            topic: &ch.topic,
            name: s.map_or("", |s| &s.name),
            embedded: s.and_then(|s| s.definition.as_deref()),
        })
    }
    pub fn ros_channels(&self) -> impl Iterator<Item = Channel<'_>> {
        self.schema_channels
            .keys()
            .filter_map(|&id| self.ros_channel(id))
    }
    pub fn set_ros_definitions(&self, definitions: Arc<Definitions>) {
        let mut state = self.ros2.state.write().unwrap();
        if Arc::ptr_eq(&state.definitions, &definitions) {
            return;
        }
        state.definitions = definitions;
        state.channels.clear();
        self.ros2.revision.fetch_add(1, Ordering::Release);
    }
    pub fn definition_revision(&self) -> u64 {
        self.ros2.revision.load(Ordering::Acquire)
    }
    pub(super) fn decoder(&self, id: u16) -> Compiled {
        if let Some(plan) = self.ros2.state.read().unwrap().channels.get(&id) {
            return plan.clone();
        }
        let Some(channel) = self.ros_channel(id) else {
            return Ok(None);
        };
        let mut state = self.ros2.state.write().unwrap();
        let plan = state.definitions.compile(&channel);
        state.channels.insert(id, plan.clone());
        plan
    }
    pub fn channel_for_line(&self, i: usize) -> Option<u16> {
        let slot = self.slots.get(i)?;
        self.channel_ids
            .iter()
            .find_map(|(&id, &n)| (n == slot.channel).then_some(id))
    }
    pub fn verify_ros(&self, line: usize) -> Result<(), String> {
        if self.payload_kind(line) != Some(McapPayloadKind::Message) {
            return Err("不是消息记录".into());
        }
        self.with_record(line, |record| {
            let payload = message_payload(record).ok_or("消息头不完整")?;
            let id = u16::from_le_bytes([record[0], record[1]]);
            self.decoder(id)?
                .ok_or("缺少 .msg 或 .idl 定义")?
                .run(payload, &[], None, true)
                .map(|_| ())
        })?
    }
    pub fn version_conflict(&self, ch: &Channel<'_>) -> bool {
        let defs = self.ros2.state.read().unwrap().definitions.clone();
        let mut layouts = [Choice::Embedded, Choice::Directory, Choice::Manual]
            .into_iter()
            .filter_map(|c| defs.version(ch, &c).ok().map(|v| v.layout));
        let Some(first) = layouts.next() else {
            return false;
        };
        layouts.any(|l| l != first)
    }
    /// Preview a single physical sample, without publishing draft definitions.
    pub fn preview_ros(&self, line: usize, defs: &Definitions) -> Result<Attributes, String> {
        if self.payload_kind(line) != Some(McapPayloadKind::Message) {
            return Err("请选择一条消息".into());
        }
        self.with_record(line, |record| {
            let payload = message_payload(record).ok_or("消息头不完整")?;
            let id = u16::from_le_bytes([record[0], record[1]]);
            let channel = self.ros_channel(id).ok_or("不是 ROS 2 CDR 通道")?;
            let msg = defs.compile(&channel)?.ok_or("缺少 .msg 或 .idl 定义")?;
            msg.run(payload, &[], None, true)?;
            msg.decode_page(payload, &[], Some(&BTreeMap::new()))
        })?
    }
}

fn ident(s: &str) -> bool {
    s.len() <= 128
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
pub fn type_name(name: &str) -> Result<String, String> {
    let pieces: Vec<_> = name.trim().split('/').collect();
    match pieces.as_slice() {
        [package, ty] | [package, "msg", ty] if ident(package) && ident(ty) => {
            Ok(format!("{package}/msg/{ty}"))
        }
        _ => Err(format!("消息类型应为 包名/msg/类型名，收到 {name:?}")),
    }
}

fn builtin(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "builtin_interfaces/msg/Time" | "builtin_interfaces/msg/Duration" => {
            "int32 sec\nuint32 nanosec"
        }
        "std_msgs/msg/Header" => "builtin_interfaces/Time stamp\nstring frame_id",
        "geometry_msgs/msg/Point" | "geometry_msgs/msg/Vector3" => {
            "float64 x\nfloat64 y\nfloat64 z"
        }
        "geometry_msgs/msg/Quaternion" => "float64 x\nfloat64 y\nfloat64 z\nfloat64 w",
        "geometry_msgs/msg/PoseStamped" => "std_msgs/Header header\nPose pose",
        "geometry_msgs/msg/PointStamped" => "std_msgs/Header header\nPoint point",
        "geometry_msgs/msg/TransformStamped" => "std_msgs/Header header\nstring child_frame_id\nTransform transform",
        "geometry_msgs/msg/PoseWithCovariance" => "Pose pose\nfloat64[36] covariance",
        "geometry_msgs/msg/TwistWithCovariance" => "Twist twist\nfloat64[36] covariance",
        "nav_msgs/msg/Odometry" => "std_msgs/Header header\nstring child_frame_id\ngeometry_msgs/PoseWithCovariance pose\ngeometry_msgs/TwistWithCovariance twist",
        "sensor_msgs/msg/Imu" => "std_msgs/Header header\ngeometry_msgs/Quaternion orientation\nfloat64[9] orientation_covariance\ngeometry_msgs/Vector3 angular_velocity\nfloat64[9] angular_velocity_covariance\ngeometry_msgs/Vector3 linear_acceleration\nfloat64[9] linear_acceleration_covariance",
        "geometry_msgs/msg/Pose" => "Point position\nQuaternion orientation",
        "geometry_msgs/msg/Twist" => "Vector3 linear\nVector3 angular",
        "geometry_msgs/msg/Transform" => "Vector3 translation\nQuaternion rotation",
        _ => return None,
    })
}

impl Definitions {
    pub fn source(&self, name: &str) -> Option<&str> {
        self.types
            .get(name)
            .or_else(|| self.directory.get(name))
            .map(String::as_str)
    }

    /// Check the complete dependency tree without reading any recording.
    pub fn validate_type(&self, name: &str) -> Result<(), String> {
        Builder::new(self).message(&type_name(name)?, 0).map(|_| ())
    }

    fn compile(&self, ch: &Channel<'_>) -> Compiled {
        if let Some((msg, _)) = self.resolve(ch, self.choice(ch))? {
            return Ok(Some(msg));
        }
        if let Ok(name) = type_name(ch.name) {
            if builtin(&name).is_some() {
                return Builder::new(self).message(&name, 0).map(Some);
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
enum Shape {
    One,
    Fixed(usize),
    Sequence(Option<usize>),
}
#[derive(Clone)]
enum Kind {
    Bool,
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
    Text(Option<usize>),
    Nested(Arc<Message>),
}
struct Field {
    id: u32,
    spec: String,
    name: String,
    kind: Kind,
    shape: Shape,
}
pub mod idl;
mod layout;
mod xcdr;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Extent {
    Final,
    Appendable,
    Mutable,
}
pub(super) struct Message(Vec<Field>, Option<[usize; 8]>, Extent);

struct Builder<'a> {
    defs: &'a Definitions,
    blocks: BTreeMap<String, String>,
    active: BTreeSet<String>,
    compiled: BTreeMap<String, Arc<Message>>,
    count: usize,
}
impl<'a> Builder<'a> {
    fn new(defs: &'a Definitions) -> Self {
        Self {
            defs,
            blocks: Default::default(),
            active: Default::default(),
            compiled: Default::default(),
            count: 0,
        }
    }
    fn add(&mut self, name: &str, source: &str) -> Result<(), String> {
        if source.len() > MAX_SOURCE {
            return Err("单个消息定义超过 1 MiB".into());
        }
        let converted = idl::normalize(name, source)?;
        let source = converted.as_deref().unwrap_or(source);
        let end = source
            .split_inclusive('\n')
            .take_while(|line| !line.trim_start().starts_with("MSG:"))
            .map(str::len)
            .sum::<usize>();
        self.blocks.insert(name.to_owned(), source[..end].into());
        self.dependencies(source)
    }
    fn dependencies(&mut self, source: &str) -> Result<(), String> {
        let mut dep = None;
        let mut start = 0;
        let mut offset = 0;
        for line in source.split_inclusive('\n') {
            if let Some(ty) = line.trim().strip_prefix("MSG:") {
                if let Some(name) = dep.take() {
                    self.blocks
                        .entry(name)
                        .or_insert_with(|| source[start..offset].to_owned());
                }
                dep = Some(type_name(ty)?);
                start = offset + line.len();
            }
            offset += line.len();
        }
        if let Some(name) = dep {
            self.blocks
                .entry(name)
                .or_insert_with(|| source[start..].to_owned());
        }
        Ok(())
    }
    fn message(&mut self, ty: &str, depth: usize) -> Result<Arc<Message>, String> {
        if depth >= MAX_DEPTH {
            return Err("消息嵌套超过 32 层".into());
        }
        if let Some(m) = self.compiled.get(ty) {
            return Ok(m.clone());
        }
        if !self.active.insert(ty.into()) {
            return Err(format!("循环引用 {ty}"));
        }
        if !self.blocks.contains_key(ty) {
            if let Some(src) = self.defs.source(ty) {
                self.add(ty, src)?;
            }
        }
        let text = self
            .blocks
            .remove(ty)
            .or_else(|| builtin(ty).map(str::to_owned))
            .ok_or_else(|| format!("缺少依赖 {ty}，请导入对应 .msg 或 .idl"))?;
        let package = ty.split('/').next().unwrap();
        let mut fields = vec![];
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut next_id = 0;
        let mut extent = Extent::Final;
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let (line, annotation) = line.split_once('#').unwrap_or((line, ""));
            let line = line.trim();
            match annotation.trim() {
                "@appendable" => extent = Extent::Appendable,
                "@mutable" => extent = Extent::Mutable,
                _ => {}
            }
            if line.is_empty() || line.bytes().all(|c| c == b'=') {
                continue;
            }
            let err = |msg: &str| format!("{ty} 第 {} 行 · {msg}", i + 1);
            let (spec, rest) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| err("缺少字段名"))?;
            let rest = rest.trim();
            let name = rest.split([' ', '\t', '=']).next().unwrap();
            if !ident(name) {
                return Err(err("字段名无效"));
            }
            if rest[name.len()..].trim_start().starts_with('=') {
                continue;
            } // constants are not serialized
            if !names.insert(name) {
                return Err(err(&format!("重复字段 {name}")));
            }
            self.count += 1;
            if self.count > MAX_FIELDS {
                return Err(err("消息字段数量超限"));
            }
            let (kind, shape) = self.field(spec, package, depth).map_err(|e| err(&e))?;
            let id = if let Some(value) = annotation
                .trim()
                .strip_prefix("@id(")
                .and_then(|v| v.strip_suffix(')'))
            {
                value.parse::<u32>().map_err(|_| err("成员编号无效"))?
            } else {
                next_id
            };
            if id > 0x0fff_ffff || !ids.insert(id) {
                return Err(err("成员编号重复或超限"));
            }
            next_id = id + 1;
            fields.push(Field {
                id,
                spec: spec.into(),
                name: name.into(),
                kind,
                shape,
            });
        }
        self.active.remove(ty);
        let msg = Arc::new(Message::new(fields, extent)?);
        self.compiled.insert(ty.into(), msg.clone());
        Ok(msg)
    }
    fn field(&mut self, spec: &str, pkg: &str, depth: usize) -> Result<(Kind, Shape), String> {
        let length = |s: &str| {
            s.parse::<usize>()
                .ok()
                .filter(|&n| n > 0 && n <= u32::MAX as usize)
                .ok_or_else(|| format!("非法长度 {s}"))
        };
        let (ty, shape) = if let Some((t, tail)) = spec.split_once('[') {
            let size = tail.strip_suffix(']').ok_or("数组缺少 ]")?;
            (
                t,
                if size.is_empty() {
                    Shape::Sequence(None)
                } else if let Some(n) = size.strip_prefix("<=") {
                    Shape::Sequence(Some(length(n)?))
                } else {
                    Shape::Fixed(length(size)?)
                },
            )
        } else {
            (spec, Shape::One)
        };
        use Kind::*;
        let k = match ty {
            "bool" => Bool,
            "byte" | "char" | "uint8" => U8,
            "int8" => I8,
            "uint16" => U16,
            "int16" => I16,
            "uint32" => U32,
            "int32" => I32,
            "uint64" => U64,
            "int64" => I64,
            "float32" => F32,
            "float64" => F64,
            "string" => Text(None),
            "wstring" => return Err("当前不支持 wstring".into()),
            s if s.starts_with("string<=") => Text(Some(length(&s[8..])?)),
            s => {
                let nested = if s == "Header"
                    && self.defs.source(&format!("{pkg}/msg/Header")).is_none()
                    && !self.blocks.contains_key(&format!("{pkg}/msg/Header"))
                    && !self.compiled.contains_key(&format!("{pkg}/msg/Header"))
                {
                    "std_msgs/msg/Header".into()
                } else if s.contains('/') {
                    type_name(s)?
                } else {
                    type_name(&format!("{pkg}/{s}"))?
                };
                Nested(self.message(&nested, depth + 1)?)
            }
        };
        Ok((k, shape))
    }
}

impl Kind {
    fn width(&self) -> Option<usize> {
        use Kind::*;
        Some(match self {
            Bool | U8 | I8 => 1,
            U16 | I16 => 2,
            U32 | I32 | F32 => 4,
            U64 | I64 | F64 => 8,
            Text(_) | Nested(_) => return None,
        })
    }
}

pub(super) type Visitor<'a> = dyn FnMut(&str, &str, Value) -> bool + 'a;
struct Reader<'a> {
    visitor: Option<&'a mut Visitor<'a>>,
    spec: String,
    bytes: &'a [u8],
    pos: usize,
    le: bool,
    representation: u8,
    values: Attributes,
    wanted: &'a [&'a str],
    steps: usize,
    skipped: usize,
    verify: bool,
    strings: usize,
    pages: Option<&'a BTreeMap<String, usize>>,
}
impl Message {
    #[cfg(test)]
    fn decode(self: &Arc<Self>, payload: &[u8], wanted: &[&str]) -> Result<Attributes, String> {
        self.decode_page(payload, wanted, None)
    }
    pub(super) fn decode_page(
        self: &Arc<Self>,
        payload: &[u8],
        wanted: &[&str],
        pages: Option<&BTreeMap<String, usize>>,
    ) -> Result<Attributes, String> {
        self.run(payload, wanted, pages, false)
    }
    fn run(
        self: &Arc<Self>,
        payload: &[u8],
        wanted: &[&str],
        pages: Option<&BTreeMap<String, usize>>,
        verify: bool,
    ) -> Result<Attributes, String> {
        let mut reader = Reader::new(payload, wanted, pages, verify)?;
        if wanted.is_empty() || !reader.project(self)? {
            reader.message(self, "", 0)?;
        }
        Self::finish(reader, payload)
    }

    pub(super) fn visit<'a>(
        &self,
        payload: &'a [u8],
        visitor: &'a mut Visitor<'a>,
    ) -> Result<(), String> {
        let mut reader = Reader::new(payload, &[], None, false)?;
        reader.visitor = Some(visitor);
        reader.message(self, "", 0)?;
        Self::finish(reader, payload).map(drop)
    }

    fn finish(reader: Reader<'_>, payload: &[u8]) -> Result<Attributes, String> {
        let extra = reader.bytes.len() - reader.pos;
        // Some writers pad to a 4-byte boundary. Do not silently accept
        // unconsumed nonzero fields as padding during a definition preview.
        if extra > 0
            && (extra > 3
                || !reader.bytes.len().is_multiple_of(4)
                || (payload[3] as usize & 3 != extra
                    && reader.bytes[reader.pos..].iter().any(|&x| x != 0)))
        {
            return Err(format!("消息定义与载荷长度不符，剩余 {extra} 字节"));
        }
        Ok(reader.values)
    }
}

impl<'a> Reader<'a> {
    fn new(
        payload: &'a [u8],
        wanted: &'a [&'a str],
        pages: Option<&'a BTreeMap<String, usize>>,
        verify: bool,
    ) -> Result<Self, String> {
        let representation = match payload.get(..2) {
            Some([0, id @ (0 | 1 | 6..=11)]) => *id,
            Some([0, id @ (16 | 17)]) => id - 10,
            Some([0, id @ (20 | 21)]) => id - 12,
            Some([0, id @ (18 | 19)]) => id - 8,
            Some(tag) => return Err(format!("不支持 CDR 表示 {:02x}{:02x}", tag[0], tag[1])),
            None => return Err("CDR 消息缺少封装头".into()),
        };
        let le = representation & 1 != 0;
        Ok(Self {
            bytes: payload.get(4..).ok_or("CDR 封装头不完整")?,
            pos: 0,
            le,
            representation,
            values: Attributes::new(),
            visitor: None,
            spec: String::new(),
            wanted,
            steps: 0,
            skipped: 0,
            verify,
            strings: 0,
            pages,
        })
    }

    fn take(&mut self, n: usize, align: usize) -> Result<&[u8], String> {
        // Offsets are relative to the end of the encapsulation header.
        let at = self
            .pos
            .next_multiple_of(if self.v2() { align.min(4) } else { align });
        let end = at.checked_add(n).ok_or("长度溢出")?;
        let data = self.bytes.get(at..end).ok_or_else(|| {
            format!(
                "CDR 数据不足，偏移 {at} 需要 {n} 字节，剩余 {}",
                self.bytes.len().saturating_sub(at)
            )
        })?;
        self.pos = end;
        Ok(data)
    }
    fn read<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut b: [u8; N] = self.take(N, N)?.try_into().unwrap();
        if !self.le {
            b.reverse();
        }
        Ok(b)
    }
    fn len(&mut self) -> Result<usize, String> {
        Ok(u32::from_le_bytes(self.read()?) as usize)
    }
    fn save(&mut self, key: &str, val: Value) -> Result<(), String> {
        if self.verify {
            return Ok(());
        }
        if let Some(visit) = &mut self.visitor {
            if !visit(key, &self.spec, val) {
                return Err("搜索已停止".into());
            }
            return Ok(());
        }
        if self.wanted.is_empty() || self.wanted.contains(&key) {
            if self.values.len() >= MAX_VALUES {
                return Err("单条消息展开超过 16384 个值".into());
            }
            self.values.insert(key.into(), val);
        }
        Ok(())
    }
    fn message(&mut self, msg: &Message, parent: &str, depth: usize) -> Result<(), String> {
        if depth >= MAX_DEPTH {
            return Err("嵌套层数超限".into());
        }
        self.walk(msg, depth, |r, field| r.read_field(field, parent, depth))
    }
    fn read_field(&mut self, f: &Field, parent: &str, depth: usize) -> Result<(), String> {
        if !self.wanted.is_empty()
            && !self.wanted.iter().any(|k| {
                let tail = if parent.is_empty() {
                    Some(*k)
                } else {
                    k.strip_prefix(parent).and_then(|s| s.strip_prefix('.'))
                };
                tail.and_then(|s| s.strip_prefix(&f.name))
                    .is_some_and(|s| s.is_empty() || s.starts_with(['.', '[']))
            })
        {
            self.skip_field(f, depth)
                .map_err(|e| format!("{} · {e}", f.name))?;
            return Ok(());
        }
        let path = if parent.is_empty() {
            f.name.clone()
        } else {
            format!("{parent}.{}", f.name)
        };
        if self
            .pages
            .is_some_and(|p| p.get(&path) == Some(&usize::MAX))
        {
            let start = self.pos;
            self.skip_field(f, depth)
                .map_err(|e| format!("{path} · {e}"))?;
            self.folded(&path, start)?;
            return Ok(());
        }
        if self.visitor.is_some() {
            self.spec.clone_from(&f.spec);
        }
        let n = match f.shape {
            Shape::One => {
                self.item(&f.kind, &path, depth)?;
                return Ok(());
            }
            Shape::Fixed(n) => n,
            Shape::Sequence(max) => {
                let n = self.len().map_err(|e| format!("{path} · {e}"))?;
                if max.is_some_and(|m| n > m) {
                    return Err(format!("{path} · 数组长度 {n} 超过定义上限"));
                }
                n
            }
        };
        self.save(&format!("{path}.len"), n.into())?;
        if n == 0 {
            return Ok(());
        }
        if self.verify {
            if f.kind.width().is_some() && !matches!(f.kind, Kind::Bool) {
                self.skip_many(&f.kind, n, depth)
                    .map_err(|e| format!("{path} · {e}"))?;
            } else if matches!(f.kind, Kind::Bool) {
                let at = self.pos;
                let bytes = self.take(n, 1).map_err(|e| format!("{path} · {e}"))?;
                if let Some(i) = bytes.iter().position(|&v| v > 1) {
                    return Err(format!("{path}[{i}] · 无效的布尔值，偏移 {}", at + i));
                }
            } else {
                for i in 0..n {
                    self.item(&f.kind, &format!("{path}[{i}]"), depth)?;
                }
            }
            return Ok(());
        }
        let (lo, hi) = if self.visitor.is_some() {
            (0, n)
        } else if let Some(pages) = self.pages.filter(|_| n > 256) {
            let start = pages.get(&path).copied().unwrap_or(0).min((n - 1) / 100) * 100;
            (start, n.min(start.saturating_add(100)))
        } else {
            (0, n.min(MAX_ELEMENTS))
        };
        if self.wanted.is_empty() {
            self.skip_many(&f.kind, lo, depth)
                .map_err(|e| format!("{path} · {e}"))?;
            for i in lo..hi {
                self.item(&f.kind, &format!("{path}[{i}]"), depth)?;
            }
            self.skip_many(&f.kind, n - hi, depth)
                .map_err(|e| format!("{path} · {e}"))?;
        } else {
            let mut ids = self
                .wanted
                .iter()
                .filter_map(|k| {
                    k.strip_prefix(&path)?
                        .strip_prefix('[')?
                        .split_once(']')?
                        .0
                        .parse::<usize>()
                        .ok()
                })
                .filter(|&i| i < n)
                .collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            let mut pos = 0;
            for i in ids {
                self.skip_many(&f.kind, i - pos, depth)
                    .map_err(|e| format!("{path} · {e}"))?;
                self.item(&f.kind, &format!("{path}[{i}]"), depth)?;
                pos = i + 1;
            }
            self.skip_many(&f.kind, n - pos, depth)
                .map_err(|e| format!("{path} · {e}"))?;
        }
        if hi - lo < n && self.pages.is_none() {
            self.save(&format!("{path}.@omitted"), (n - hi).into())?;
        }
        Ok(())
    }
    fn folded(&mut self, path: &str, start: usize) -> Result<(), String> {
        use std::hash::{DefaultHasher, Hasher};
        let mut h = DefaultHasher::new();
        h.write(&self.bytes[start..self.pos]);
        self.save(&format!("{path}.@folded"), h.finish().to_string().into())
    }
    fn item(&mut self, kind: &Kind, path: &str, depth: usize) -> Result<(), String> {
        self.steps += 1;
        if self.steps
            > if self.verify || self.visitor.is_some() {
                2_000_000
            } else {
                65536
            }
        {
            return Err("单条消息解码工作量超限".into());
        }
        use Kind::*;
        if let Nested(msg) = kind {
            if self.pages.is_some_and(|p| p.get(path) == Some(&usize::MAX)) {
                let start = self.pos;
                self.skip_many(kind, 1, depth)?;
                return self.folded(path, start);
            }
            return self.message(msg, path, depth + 1);
        }
        let field_offset = self.pos;
        let val = (|| {
            Ok::<Value, String>(match kind {
                Bool => match self.read::<1>()?[0] {
                    0 => false.into(),
                    1 => true.into(),
                    _ => return Err("无效的布尔值".into()),
                },
                I8 => i8::from_le_bytes(self.read()?).into(),
                U8 => u8::from_le_bytes(self.read()?).into(),
                I16 => i16::from_le_bytes(self.read()?).into(),
                U16 => u16::from_le_bytes(self.read()?).into(),
                I32 => i32::from_le_bytes(self.read()?).into(),
                U32 => u32::from_le_bytes(self.read()?).into(),
                I64 => i64::from_le_bytes(self.read()?).into(),
                U64 => u64::from_le_bytes(self.read()?).into(),
                F32 => float_value(f32::from_le_bytes(self.read()?) as f64),
                F64 => float_value(f64::from_le_bytes(self.read()?)),
                Text(bound) => {
                    let n = self.len()?;
                    self.strings = self.strings.saturating_add(n);
                    if n == 0 || self.strings > MAX_STRING {
                        return Err("字符串长度无效或累计超过 1 MiB".into());
                    }
                    let bytes = self
                        .take(n, 1)?
                        .strip_suffix(&[0])
                        .ok_or("字符串缺少终止符")?;
                    let txt = std::str::from_utf8(bytes).map_err(|_| "字符串不是 UTF-8")?;
                    if bound.is_some_and(|m| txt.len() > m) {
                        return Err("字符串超出声明长度".into());
                    }
                    txt.into()
                }
                Nested(_) => unreachable!(),
            })
        })()
        .map_err(|e| format!("{path} · 偏移 {field_offset} · {e}"))?;
        self.save(path, val)
    }
}
fn float_value(n: f64) -> Value {
    if n.is_finite() {
        n.into()
    } else {
        n.to_string().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan(text: &str) -> Result<Arc<Message>, String> {
        Definitions::default()
            .compile(&Channel {
                id: 1,
                topic: "/a",
                name: "demo/msg/Robot",
                embedded: Some(text),
            })?
            .ok_or("missing".into())
    }

    #[test]
    fn nested_arrays_alignment_defaults_constants_and_projection() {
        let msg=plan("uint8 READY=1\nbool ok true # initial\nfloat64 distance\nstring<=8 label\nWheel[<=2] wheels\nuint8[2] code\n====\nMSG: demo/msg/Wheel\nint16 rpm").unwrap();
        let mut buf = vec![0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
        buf.extend(23.5f64.to_le_bytes());
        buf.extend(4u32.to_le_bytes());
        buf.extend("轮\0".as_bytes());
        buf.extend(2u32.to_le_bytes());
        buf.extend((-2i16).to_le_bytes());
        buf.extend(10i16.to_le_bytes());
        buf.extend([8, 9]);
        let attrs = msg.decode(&buf, &[]).unwrap();
        assert_eq!(attrs["distance"], 23.5);
        assert_eq!(attrs["label"], "轮");
        assert_eq!(attrs["wheels[0].rpm"], -2);
        assert_eq!(attrs["wheels.len"], 2);
        assert_eq!(attrs["code[1]"], 9);
        assert!(!attrs.contains_key("READY"));
        let projected = msg.decode(&buf, &["wheels[1].rpm", "code[0]"]).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(projected["wheels[1].rpm"], 10);
        for len in 0..buf.len() {
            assert!(msg.decode(&buf[..len], &[]).is_err());
        }
    }
    #[test]
    fn big_endian_header_and_primitive_sequence() {
        let msg = plan("std_msgs/Header header\nuint32[] data\nbool valid").unwrap();
        let mut buf = vec![0, 0, 0, 0];
        for n in [2u32, 200, 1, 0, 5000] {
            buf.extend(n.to_be_bytes());
        }
        for n in 0u32..5000 {
            buf.extend(n.to_be_bytes());
        }
        buf.push(1);
        let v = msg
            .decode(&buf, &["header.stamp.nanosec", "data[4999]", "valid"])
            .unwrap();
        assert_eq!(v["header.stamp.nanosec"], 200);
        assert_eq!(v["data[4999]"], 4999);
        assert_eq!(v["valid"], true);
        assert_eq!(msg.decode(&buf, &[]).unwrap()["data.@omitted"], 904);
    }
    #[test]
    fn malformed_schema_and_payload_are_errors() {
        for text in [
            "Robot self_ref",
            "Unknown dependency",
            "bool x\nint8 x",
            "uint32[0] a",
            "uint8[]bad",
            "wstring name",
        ] {
            assert!(plan(text).is_err(), "{text}");
        }
        for (text, data) in [
            ("bool x", vec![0, 1, 0, 0, 2]),
            ("int32 n", vec![0, 5, 0, 0, 1, 0, 0, 0]),
            ("string s", vec![0, 1, 0, 0, 1, 0, 0, 0, 65]),
            ("float64[<=3] a", vec![0, 1, 0, 0, 255, 255, 255, 255]),
        ] {
            assert!(plan(text).unwrap().decode(&data, &[]).is_err());
        }
    }
}

#[cfg(test)]
mod p0_tests {
    use super::*;
    fn schema(text: &str) -> Arc<Message> {
        Definitions::default()
            .compile(&Channel {
                id: 1,
                topic: "/car",
                name: "car/Status",
                embedded: Some(text),
            })
            .unwrap()
            .unwrap()
    }
    #[test]
    fn large_nested_array_pages_direct_access_and_dynamic_skip() {
        let msg = schema(
            "string label\nWheel[] items\nuint32 end\n====\nMSG: car/Wheel\nfloat64 rpm\nuint8 id",
        );
        let mut payload = vec![0, 1, 0, 0, 2, 0, 0, 0, b'x', 0, 0, 0];
        payload.extend(100000u32.to_le_bytes());
        for i in 0..100000u32 {
            while payload.len() % 8 != 4 {
                payload.push(0);
            }
            payload.extend((i as f64).to_le_bytes());
            payload.push(1);
        }
        payload.extend([0; 3]);
        payload.extend(99u32.to_le_bytes());
        let mut found = false;
        msg.visit(&payload, &mut |path, ty, value| {
            if path == "items[99999].rpm" {
                assert_eq!(ty, "float64");
                assert_eq!(value, 99999.);
                found = true;
            }
            true
        })
        .unwrap();
        assert!(found);
        let values = msg.decode(&payload, &["items[99999].rpm", "end"]).unwrap();
        assert_eq!(values["items[99999].rpm"], 99999.);
        assert_eq!(values["end"], 99);
        let pages = BTreeMap::from([("items".to_owned(), 999)]);
        let page = msg.decode_page(&payload, &[], Some(&pages)).unwrap();
        assert_eq!(page.len(), 203);
        assert_eq!(page["items[99900].rpm"], 99900.);
        assert!(!page.contains_key("items[0].rpm"));
        let folded = BTreeMap::from([("items".to_owned(), usize::MAX)]);
        let page = msg.decode_page(&payload, &[], Some(&folded)).unwrap();
        assert_eq!(page.len(), 3);
        assert_eq!(page["end"], 99);
        assert!(msg.decode(&payload[..payload.len() - 1], &["end"]).is_err());
    }
    #[test]
    fn fixed_layout_matches_full_decode_even_with_unaligned_nested_fields() {
        let msg=schema("uint8 prefix\nItem[5] items\nuint32 end\nMSG: car/msg/Item\nuint8 a\nfloat64 b\nuint16 c");
        let mut bytes = vec![0, 1, 0, 0, 1];
        for i in 0..5u8 {
            bytes.push(i);
            while bytes.len() % 8 != 4 {
                bytes.push(0);
            }
            bytes.extend((i as f64).to_le_bytes());
            bytes.extend(32u16.to_le_bytes());
        }
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        bytes.extend(9u32.to_le_bytes());
        let all = msg.decode(&bytes, &[]).unwrap();
        for (path, value) in all {
            assert_eq!(
                msg.decode(&bytes, &[&path]).unwrap()[&path],
                value,
                "{path}"
            );
        }
    }
    #[test]
    fn scoped_choices_freeze_dependencies_and_compare_layouts() {
        let ch = Channel {
            id: 3,
            topic: "/car",
            name: "car/Status",
            embedded: Some("Item x\nMSG: car/Item\nint32 before"),
        };
        let mut defs = Definitions {
            file: "A".into(),
            ..Default::default()
        };
        let dir = Arc::make_mut(&mut defs.directory);
        dir.insert("car/msg/Status".into(), "Item x".into());
        dir.insert("car/msg/Item".into(), "int32 after".into());
        let local = defs.version(&ch, &Choice::Directory).unwrap();
        let embedded = defs.version(&ch, &Choice::Embedded).unwrap();
        assert_ne!(local.fingerprint, embedded.fingerprint);
        assert_eq!(defs.active(&ch), Choice::Embedded);
        defs.bind(&ch, false, Choice::Directory);
        let other = Channel { id: 4, ..ch };
        assert_eq!(defs.choice(&other), &Choice::Directory);
        defs.bind(&ch, true, Choice::Frozen(local.layout.join("\n")));
        Arc::make_mut(&mut defs.directory).insert("car/msg/Item".into(), "int32 changed".into());
        let bytes = [0, 1, 0, 0, 42, 0, 0, 0];
        let decode = |ch: &Channel| {
            defs.compile(ch)
                .unwrap()
                .unwrap()
                .decode(&bytes, &[])
                .unwrap()
        };
        assert_eq!(decode(&ch)["x.after"], 42);
        assert_eq!(decode(&other)["x.changed"], 42);
        let saved = serde_json::to_string(&defs).unwrap();
        let mut loaded: Definitions = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.active(&ch), Choice::Embedded);
        loaded.file = "A".into();
        assert_eq!(
            loaded.version(&ch, loaded.choice(&ch)).unwrap().fingerprint,
            local.fingerprint
        );
    }
}
