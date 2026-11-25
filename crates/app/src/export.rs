use neolog_core::format_ts;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Text,
    Csv,
    JsonLines,
}

impl ExportFormat {
    pub const ALL: [Self; 3] = [Self::Text, Self::Csv, Self::JsonLines];

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本（含书签与规则）",
            Self::Csv => "CSV 表格",
            Self::JsonLines => "JSON Lines",
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Text => "NeoLogger.txt",
            Self::Csv => "NeoLogger.csv",
            Self::JsonLines => "NeoLogger.jsonl",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Csv => "csv",
            Self::JsonLines => "jsonl",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExportRow {
    pub file: String,
    pub line: usize,
    pub timestamp_ns: Option<i64>,
    pub level: String,
    pub module: String,
    pub message: String,
}

pub fn render_csv(rows: &[ExportRow]) -> String {
    let mut out = String::from("file,line,time,level,module,message\n");
    for row in rows {
        let time = row.timestamp_ns.map(format_ts).unwrap_or_default();
        for value in [
            &row.file,
            &row.line.to_string(),
            &time,
            &row.level,
            &row.module,
            &row.message,
        ] {
            out.push_str(&csv_cell(value));
            out.push(',');
        }
        out.pop();
        out.push('\n');
    }
    out
}

fn csv_cell(value: &str) -> String {
    let trimmed = value.trim_start();
    let safe = matches!(trimmed.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@'))
        && trimmed.parse::<f64>().is_err();
    let quoted = safe || value.contains([',', '"', '\n', '\r']) || value.starts_with(['\t', ' ']);
    if !quoted {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 3);
    out.push('"');
    if safe {
        out.push('\'');
    }
    out.push_str(&value.replace('"', "\"\""));
    out.push('"');
    out
}

pub fn render_json_lines(rows: &[ExportRow]) -> String {
    let mut out = String::new();
    for row in rows {
        let value = serde_json::json!({
            "file": row.file,
            "line": row.line,
            "timestamp_ns": row.timestamp_ns,
            "level": row.level,
            "module": row.module,
            "message": row.message,
        });
        out.push_str(&serde_json::to_string(&value).unwrap());
        out.push('\n');
    }
    out
}

pub fn safe_payload_name(name: &str, fallback: &str) -> String {
    let normalized = name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or_default();
    let mut out: String = base
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    out = out.trim_matches(['.', ' ']).to_string();
    if out.is_empty() {
        return fallback.to_string();
    }
    let stem = out.split('.').next().unwrap_or(&out);
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        out.insert(0, '_');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<ExportRow> {
        vec![ExportRow {
            file: "robot,\"north\".log".into(),
            line: 7,
            timestamp_ns: None,
            level: "ERROR".into(),
            module: "planner".into(),
            message: "failed, retry\n\"now\"".into(),
        }]
    }

    #[test]
    fn csv_quotes_commas_newlines_and_embedded_quotes() {
        assert_eq!(
            render_csv(&rows()),
            "file,line,time,level,module,message\n\"robot,\"\"north\"\".log\",7,,ERROR,planner,\"failed, retry\n\"\"now\"\"\"\n"
        );
    }

    #[test]
    fn csv_defuses_spreadsheet_formulas_without_changing_normal_negative_numbers() {
        let mut rows = rows();
        rows[0].file = "=HYPERLINK(\"https://example.invalid\")".into();
        rows[0].module = "-1".into();
        let csv = render_csv(&rows);
        assert!(csv.contains("\"'=HYPERLINK"));
        assert!(csv.contains("ERROR,-1,\"failed"));
        assert!(!csv.contains(",-'1,"));
    }

    #[test]
    fn csv_defuses_formulas_after_leading_whitespace() {
        let mut rows = rows();
        rows[0].module = "\t=1+1".into();
        let csv = render_csv(&rows);
        assert!(csv.contains("\"'\t=1+1\""));
    }

    #[test]
    fn json_lines_emits_one_complete_object_per_visible_row() {
        let output = render_json_lines(&rows());
        assert_eq!(output.lines().count(), 1);
        let value: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        assert_eq!(value["file"], "robot,\"north\".log");
        assert_eq!(value["line"], 7);
        assert_eq!(value["timestamp_ns"], serde_json::Value::Null);
        assert_eq!(value["message"], "failed, retry\n\"now\"");
    }

    #[test]
    fn payload_names_cannot_escape_the_selected_directory() {
        assert_eq!(
            safe_payload_name("../../notes.txt", "payload.bin"),
            "notes.txt"
        );
        assert_eq!(
            safe_payload_name("C:\\tmp\\a:b?.bin", "payload.bin"),
            "ab.bin"
        );
        assert_eq!(safe_payload_name("..\\..", "payload.bin"), "payload.bin");
        assert_eq!(safe_payload_name("CON.log", "payload.bin"), "_CON.log");
    }
}
