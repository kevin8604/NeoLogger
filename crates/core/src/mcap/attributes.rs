//! Lossless per-message inspection. The formatted log row is a bounded preview;
//! it cannot supply arbitrary JSON keys, quoted text or array members.
use super::*;
use serde_json::Value;

impl McapBag {
    /// Resolve an alternate clock once per physical record. Zero and
    /// unavailable samples fall back to recording time independently.
    pub fn synchronized_times(
        &self,
        clock: crate::McapClock,
        ctl: Option<&crate::session::ScanControl>,
    ) -> (Vec<i64>, usize) {
        use crate::McapClock::*;
        if clock == LogTime {
            return Default::default();
        }
        let mut times = Vec::with_capacity(self.len());
        let mut fallback = 0;
        for i in 0..self.len() {
            if i % 128 == 0
                && ctl.is_some_and(|c| {
                    c.report(i, self.len());
                    c.cancelled()
                })
            {
                return Default::default();
            }
            let mut t = self.clock(i);
            if self.payload_kind(i) == Some(McapPayloadKind::Message) {
                let raw = match clock {
                    PublishTime => self.timestamps(i).1,
                    HeaderStamp => self.header_ns(i),
                    LogTime => unreachable!(),
                };
                if raw > 0 {
                    t = raw;
                } else {
                    fallback += 1;
                }
            }
            times.push(t);
        }
        (times, fallback)
    }
    pub(crate) fn header_ns(&self, i: usize) -> i64 {
        let stored = self.slots[i].stamp_ns;
        if stored > 0 {
            return stored;
        }
        let Ok(v) = self.selected_attributes(
            i,
            &[
                "header.stamp.sec",
                "header.stamp.nanosec",
                "stamp.sec",
                "stamp.nanosec",
            ],
        ) else {
            return 0;
        };
        for (sec, ns) in [
            ("header.stamp.sec", "header.stamp.nanosec"),
            ("stamp.sec", "stamp.nanosec"),
        ] {
            if let (Some(s), Some(n)) = (
                v.get(sec).and_then(Value::as_i64),
                v.get(ns).and_then(Value::as_i64),
            ) {
                if (0..1_000_000_000).contains(&n) {
                    return s
                        .checked_mul(1_000_000_000)
                        .and_then(|v| v.checked_add(n))
                        .unwrap_or(0);
                }
            }
        }
        0
    }
    /// Stream matches without allocating the full expanded CDR array. A corrupt
    /// record can fail after producing values, so callers must discard that row.
    pub fn visit_attributes(
        &self,
        line: usize,
        mut visitor: impl FnMut(&str, &str, Value) -> bool,
    ) -> Result<(), String> {
        if let Some(id) = self.channel_for_line(line) {
            if let Some(decoder) = self.decoder(id)? {
                return self.with_record(line, |data| {
                    decoder.visit(message_payload(data).ok_or("消息头不完整")?, &mut visitor)
                })?;
            }
        }
        for (key, v) in self.attributes(line)? {
            if !visitor(&key, "", v) {
                break;
            }
        }
        Ok(())
    }
    pub fn attributes(&self, line: usize) -> Result<BTreeMap<String, Value>, String> {
        self.selected_attributes(line, &[])
    }
    /// For CDR, skip unrequested primitive array entries without allocating paths.
    pub fn selected_attributes(
        &self,
        line: usize,
        wanted: &[&str],
    ) -> Result<BTreeMap<String, Value>, String> {
        self.read_attributes(line, wanted, None)
    }
    pub fn paged_attributes(
        &self,
        line: usize,
        pages: &BTreeMap<String, usize>,
    ) -> Result<BTreeMap<String, Value>, String> {
        self.read_attributes(line, &[], Some(pages))
    }
    fn read_attributes(
        &self,
        line: usize,
        wanted: &[&str],
        pages: Option<&BTreeMap<String, usize>>,
    ) -> Result<BTreeMap<String, Value>, String> {
        if self.payload_kind(line) != Some(McapPayloadKind::Message) {
            return Err("不是消息记录".into());
        }
        self.with_record(line, |data| {
            let payload = message_payload(data).ok_or("消息头不完整")?;
            let mut out = BTreeMap::new();
            let channel_id = u16::from_le_bytes([data[0], data[1]]);
            let ch = self.schema_channels.get(&channel_id).ok_or("缺少通道")?;
            if ch.encoding.eq_ignore_ascii_case("cdr") {
                if let Some(decoder) = self.decoder(channel_id)? {
                    return decoder.decode_page(payload, wanted, pages);
                }
            }
            let json = ch.encoding.eq_ignore_ascii_case("json")
                || self
                    .schemas
                    .get(&ch.schema_id)
                    .is_some_and(|s| s.encoding.eq_ignore_ascii_case("jsonschema"));
            if json || matches!(payload.first(), Some(b'{' | b'[')) {
                match serde_json::from_slice::<Value>(payload) {
                    Ok(value) => {
                        flatten(value, String::new(), &mut out);
                        return Ok(out);
                    }
                    Err(e) if json => return Err(format!("JSON 解码失败 · {e}")),
                    _ => {}
                }
            }
            let msg =
                parse_message(data, &self.schemas, &self.schema_channels).ok_or("无法解析消息")?;
            for (key, val) in msg.fields {
                let value = if matches!(key.as_str(), "width" | "height") {
                    val.parse::<u64>()
                        .map(Value::from)
                        .unwrap_or(Value::String(val))
                } else {
                    Value::String(val)
                };
                out.insert(key, value);
            }
            if msg.log_like {
                out.insert("level".into(), Value::String(msg.level));
                out.insert("msg".into(), Value::String(msg.body));
                out.insert("stamp_ns".into(), msg.stamp_ns.into());
            }
            if out.is_empty() {
                out.insert("@payload_bytes".into(), payload.len().into());
            }
            Ok(out)
        })?
    }
}

fn flatten(value: Value, path: String, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(obj) if !obj.is_empty() => {
            for (key, child) in obj {
                let name = if key.is_empty() || key.contains(['.', '[', ']', '\\']) {
                    format!("{path}[{}]", Value::String(key))
                } else if path.is_empty() {
                    key
                } else {
                    format!("{path}.{key}")
                };
                flatten(child, name, out);
            }
        }
        Value::Array(items) => {
            out.insert(
                if path.is_empty() {
                    "len".into()
                } else {
                    format!("{path}.len")
                },
                items.len().into(),
            );
            for (i, v) in items.into_iter().enumerate() {
                flatten(v, format!("{path}[{i}]"), out)
            }
        }
        v => {
            out.insert(if path.is_empty() { "$".into() } else { path }, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_keys_are_not_log_preview_tokens() {
        let mut out = BTreeMap::new();
        flatten(
            serde_json::json!({"a.b":false,"a":{"b":[null,"x:y;a",{"nested":{"property":23}}]}}),
            String::new(),
            &mut out,
        );
        assert_eq!(out["a.b[2].nested.property"], 23);
        assert!(out["a.b[0]"].is_null());
        assert_eq!(out["a.b[1]"], "x:y;a");
        assert_eq!(out["[\"a.b\"]"], false);
    }
}
