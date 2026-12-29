//! CDR alignment is relative to the payload. Fixed layouts depend only on
//! the low three offset bits, even when a struct begins after a short field.
use super::*;
use std::{cell::RefCell, sync::Weak};

impl Kind {
    fn end(&self, at: usize, n: usize) -> Option<usize> {
        if n == 0 {
            return Some(at);
        }
        if let Some(w) = self.width() {
            return at
                .checked_next_multiple_of(w)?
                .checked_add(w.checked_mul(n)?);
        }
        let Kind::Nested(m) = self else { return None };
        let sizes = m.1?;
        let first = at.checked_add(sizes[at % 8])?;
        // After the first element, every element ends at the same residue
        // modulo its greatest alignment requirement.
        first.checked_add(sizes[first % 8].checked_mul(n - 1)?)
    }
}
impl Message {
    pub(super) fn new(fields: Vec<Field>, extent: Extent) -> Result<Self, String> {
        let mut sizes = [0; 8];
        for (start, size) in sizes.iter_mut().enumerate() {
            let mut at = start + usize::from(fields.is_empty());
            for field in &fields {
                let n = match field.shape {
                    Shape::One => 1,
                    Shape::Fixed(n) => n,
                    Shape::Sequence(_) => return Ok(Self(fields, None, extent)),
                };
                if matches!(field.kind, Kind::Text(_))
                    || matches!(&field.kind,Kind::Nested(m) if m.1.is_none())
                {
                    return Ok(Self(fields, None, extent));
                }
                at = field.kind.end(at, n).ok_or("消息长度溢出")?;
            }
            *size = at - start;
        }
        Ok(Self(fields, Some(sizes), extent))
    }
    fn locate(&self, mut at: usize, path: &str) -> Option<(usize, Kind)> {
        for field in &self.0 {
            let n = match field.shape {
                Shape::One => 1,
                Shape::Fixed(n) => n,
                _ => return None,
            };
            if let Some(mut tail) = path
                .strip_prefix(&field.name)
                .filter(|s| s.is_empty() || s.starts_with(['.', '[']))
            {
                if !matches!(field.shape, Shape::One) {
                    let (index, rest) = tail.strip_prefix('[')?.split_once(']')?;
                    let i = index.parse::<usize>().ok()?;
                    if i >= n {
                        return None;
                    }
                    at = field.kind.end(at, i)?;
                    tail = rest;
                }
                return match &field.kind {
                    Kind::Nested(m) => m.locate(at, tail.strip_prefix('.')?),
                    k if tail.is_empty() => Some((at, k.clone())),
                    _ => None,
                };
            }
            at = field.kind.end(at, n)?;
        }
        None
    }
}
#[derive(Default)]
struct Projection {
    msg: Weak<Message>,
    keys: Vec<String>,
    offsets: Option<Vec<(usize, Kind)>>,
}
thread_local! {static LAST:RefCell<Projection>=RefCell::default();}
impl Reader<'_> {
    pub(super) fn project(&mut self, message: &Arc<Message>) -> Result<bool, String> {
        if self.v2() {
            return Ok(false);
        }
        let Some(sizes) = message.1 else {
            return Ok(false);
        };
        LAST.with(|cell| {
            let mut plan = cell.borrow_mut();
            if plan.msg.as_ptr() != Arc::as_ptr(message) || plan.keys.as_slice() != self.wanted {
                plan.msg = Arc::downgrade(message);
                plan.keys = self.wanted.iter().map(|s| s.to_string()).collect();
                plan.offsets = self.wanted.iter().map(|k| message.locate(0, k)).collect();
            }
            let Some(reads) = &plan.offsets else {
                return Ok(false);
            };
            if sizes[0] > self.bytes.len() {
                return Err(format!(
                    "CDR 数据不足，偏移 0 需要 {} 字节，剩余 {}",
                    sizes[0],
                    self.bytes.len()
                ));
            }
            for ((at, k), path) in reads.iter().zip(self.wanted) {
                self.pos = *at;
                self.item(k, path, 0)?;
            }
            self.pos = sizes[0];
            Ok(true)
        })
    }
    pub(super) fn skip_field(&mut self, f: &Field, depth: usize) -> Result<(), String> {
        let n = match f.shape {
            Shape::One => 1,
            Shape::Fixed(n) => n,
            Shape::Sequence(bound) => {
                let count = self.len()?;
                if bound.is_some_and(|m| count > m) {
                    return Err("数组长度超过定义上限".into());
                }
                count
            }
        };
        self.skip_many(&f.kind, n, depth)
    }
    pub(super) fn skip_many(&mut self, k: &Kind, n: usize, depth: usize) -> Result<(), String> {
        if n == 0 {
            return Ok(());
        }
        if self.v2() {
            if let Some(w) = k.width() {
                self.take(n.checked_mul(w).ok_or("数组长度溢出")?, w)?;
                return Ok(());
            }
        } else if let Some(end) = k.end(self.pos, n) {
            self.take(end - self.pos, 1)?;
            return Ok(());
        }
        if depth >= MAX_DEPTH || n > 1_000_000usize.saturating_sub(self.skipped) {
            return Err("变长字段跳读超限".into());
        }
        self.skipped += n;
        for _ in 0..n {
            match k {
                Kind::Text(_) => {
                    let len = self.len()?;
                    self.take(len, 1)?;
                }
                Kind::Nested(m) if self.v2() || m.1.is_none() => {
                    self.walk(m, depth + 1, |r, f| r.skip_field(f, depth + 1))?;
                }
                _ => return Err("消息长度溢出".into()),
            }
        }
        Ok(())
    }
}

// Explicit copy traverses only the requested subtree. Never silently export a
// paged array as though it were complete.
impl McapBag {
    pub fn ros_json(&self, line: usize, path: &str) -> Result<Value, String> {
        if self.payload_kind(line) != Some(McapPayloadKind::Message) {
            return Err("不是消息记录".into());
        }
        self.with_record(line, |record| {
            let payload = message_payload(record).ok_or("消息头不完整")?;
            let id = u16::from_le_bytes([record[0], record[1]]);
            let msg = self.decoder(id)?.ok_or("缺少 .msg 或 .idl 定义")?;
            Reader::new(payload, &[], None, false)?.json(&msg, path, 0, &mut 200_000)
        })?
    }
}
impl Reader<'_> {
    pub(super) fn json(
        &mut self,
        m: &Message,
        path: &str,
        depth: usize,
        budget: &mut usize,
    ) -> Result<Value, String> {
        if depth >= MAX_DEPTH {
            return Err("消息层数超限".into());
        }
        let mut object = serde_json::Map::new();
        let mut selected = None;
        self.walk(m, depth, |r, f| {
            if let Some(value) = r.json_field(f, path, depth, budget)? {
                if path.is_empty() {
                    object.insert(f.name.clone(), value);
                } else {
                    selected = Some(value);
                }
            }
            Ok(())
        })?;
        if !path.is_empty() {
            return selected.ok_or_else(|| "字段路径不存在".into());
        }
        Ok(Value::Object(object))
    }
    fn json_field(
        &mut self,
        f: &Field,
        path: &str,
        depth: usize,
        budget: &mut usize,
    ) -> Result<Option<Value>, String> {
        let tail = if path.is_empty() {
            ""
        } else if let Some(t) = path
            .strip_prefix(&f.name)
            .filter(|t| t.is_empty() || t.starts_with(['[', '.']))
        {
            t
        } else {
            self.skip_field(f, depth)?;
            return Ok(None);
        };
        let n = match f.shape {
            Shape::One => None,
            Shape::Fixed(n) => Some(n),
            Shape::Sequence(max) => {
                let n = self.len()?;
                if max.is_some_and(|v| n > v) {
                    return Err("数组长度超过定义上限".into());
                }
                Some(n)
            }
        };
        let mut item = |r: &mut Self, sub: &str| -> Result<Value, String> {
            *budget = budget
                .checked_sub(1)
                .ok_or("结构体超过 20 万项，请复制当前页")?;
            if let Kind::Nested(inner) = &f.kind {
                return r.json(
                    inner,
                    sub.strip_prefix('.').unwrap_or(sub),
                    depth + 1,
                    budget,
                );
            }
            if !sub.is_empty() {
                return Err("字段路径不存在".into());
            }
            r.steps = 0;
            r.item(&f.kind, &f.name, depth)?;
            r.values
                .remove(&f.name)
                .ok_or_else(|| "读取属性失败".into())
        };
        let value = if let Some(n) = n {
            if tail.is_empty() {
                let mut array = Vec::new();
                for _ in 0..n {
                    array.push(item(self, "")?);
                }
                Value::Array(array)
            } else {
                let (index, sub) = tail
                    .strip_prefix('[')
                    .and_then(|v| v.split_once(']'))
                    .ok_or("缺少数组下标")?;
                let index = index
                    .parse::<usize>()
                    .ok()
                    .filter(|&i| i < n)
                    .ok_or("下标越界")?;
                self.skip_many(&f.kind, index, depth)?;
                let result = item(self, sub)?;
                self.skip_many(&f.kind, n - index - 1, depth)?;
                result
            }
        } else {
            item(self, tail)?
        };
        Ok(Some(value))
    }
}
