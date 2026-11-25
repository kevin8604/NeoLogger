pub struct TextPreview {
    pub text: String,
    pub truncated: bool,
}

pub fn text_preview(data: &[u8], max_chars: usize) -> TextPreview {
    let text = if let Ok(text) = std::str::from_utf8(data) {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or_else(|| text.to_string())
    } else {
        String::from_utf8_lossy(data).into_owned()
    };
    let truncated = text.chars().count() > max_chars;
    TextPreview {
        text: text.chars().take(max_chars).collect(),
        truncated,
    }
}

pub fn hex_preview(data: &[u8], max_bytes: usize) -> String {
    let mut out = String::new();
    for (offset, bytes) in data[..data.len().min(max_bytes)].chunks(16).enumerate() {
        let hex = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        let ascii = bytes
            .iter()
            .map(|byte| {
                if (0x20..=0x7e).contains(byte) {
                    *byte as char
                } else {
                    '.'
                }
            })
            .collect::<String>();
        out.push_str(&format!("{:08x}  {hex:<47} |{ascii}|\n", offset * 16));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preview_pretty_prints_json_without_mutating_the_payload() {
        let preview = text_preview(br#"{"temp":1,"ok":true}"#, 1024);
        assert!(!preview.truncated);
        assert_eq!(preview.text, "{\n  \"ok\": true,\n  \"temp\": 1\n}");
    }

    #[test]
    fn text_preview_replaces_invalid_utf8_and_reports_truncation() {
        let preview = text_preview(&[b'a', 0xff, b'b'], 2);
        assert!(preview.truncated);
        assert_eq!(preview.text, "a\u{fffd}");
    }

    #[test]
    fn hex_preview_groups_bytes_and_limits_the_dump() {
        let dump = hex_preview(&[0x41, 0x42, 0x0a, 0xff], 3);
        let line = dump.lines().next().unwrap();
        assert!(line.starts_with("00000000  41 42 0a"));
        assert!(line.ends_with("|AB.|"));
        assert!(hex_preview(&[0u8; 32], 17).contains("00000010"));
    }
}
