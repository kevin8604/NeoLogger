//! Lossless per-message inspection. The formatted log row is a bounded preview;
//! it cannot supply arbitrary JSON keys, quoted text or array members.
use super::*;
use serde_json::Value;

impl McapBag {
    pub fn attributes(&self, line: usize) -> Result<BTreeMap<String, Value>, String> {
        self.selected_attributes(line, &[])
    }
    /// For CDR, skip unrequested primitive array entries without allocating paths.
    pub fn selected_attributes(
        &self,
        line: usize,
        wanted: &[&str],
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
                    return decoder.decode(payload, wanted);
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
