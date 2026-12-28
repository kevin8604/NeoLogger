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

use neolog_core::{RuleScope, Session, ViewId};
use std::{
    fs,
    io::{self, BufWriter, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(serde::Serialize)]
struct ExportRow<'a> {
    file: &'a str,
    level: &'a str,
    line: usize,
    message: &'a str,
    module: &'a str,
    timestamp_ns: Option<i64>,
}
impl ExportRow<'_> {
    fn write(&self, w: &mut impl Write, format: ExportFormat) -> io::Result<()> {
        match format {
            ExportFormat::JsonLines => serde_json::to_writer(&mut *w, self)?,
            ExportFormat::Csv => {
                let time = self.timestamp_ns.map(format_ts).unwrap_or_default();
                for (i, cell) in [
                    self.file,
                    &self.line.to_string(),
                    &time,
                    self.level,
                    self.module,
                    self.message,
                ]
                .into_iter()
                .enumerate()
                {
                    if i > 0 {
                        w.write_all(b",")?
                    }
                    write_csv_cell(w, cell)?;
                }
            }
            ExportFormat::Text => w.write_all(self.message.as_bytes())?,
        }
        w.write_all(b"\n")
    }
}

pub(crate) fn write_csv_cell(w: &mut impl Write, value: &str) -> io::Result<()> {
    let trimmed = value.trim_start();
    let safe = matches!(trimmed.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@'))
        && trimmed.parse::<f64>().is_err();
    let quoted = safe || value.contains([',', '"', '\n', '\r']) || value.starts_with(['\t', ' ']);
    if !quoted {
        return w.write_all(value.as_bytes());
    }
    w.write_all(if safe { b"\"'" } else { b"\"" })?;
    for part in value.split_inclusive('"') {
        w.write_all(part.as_bytes())?;
        if part.ends_with('"') {
            w.write_all(b"\"")?
        }
    }
    w.write_all(b"\"")
}

const CSV_HEADER: &[u8] = b"file,line,time,level,module,message\n";

pub fn stream(
    s: &Session,
    view: ViewId,
    format: ExportFormat,
    mut w: impl Write,
    mut progress: impl FnMut(usize, usize) -> bool,
) -> io::Result<()> {
    let n = s.visible_len(view);
    let text = format == ExportFormat::Text;
    let total = if text { n.saturating_mul(2) } else { n };
    let mut tick = |i| {
        if progress(i, total) {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        }
    };
    let mut names = std::collections::HashMap::new();
    let mut plugins = std::collections::HashMap::new();
    for d in s.view_docs(view) {
        if let Some(doc) = s.doc(d) {
            names.insert(d, doc.short_name());
            plugins.insert(d, s.plugin_for(d));
        }
    }
    if format == ExportFormat::Csv {
        w.write_all(CSV_HEADER)?
    }
    if text {
        if let Some(node) = s.view(view) {
            writeln!(w, "# view: {}", node.title)?;
            if !node.query.is_empty() {
                writeln!(w, "# query: {}", node.query)?
            }
        }
    }
    for i in 0..n {
        if i % 512 == 0 {
            tick(i)?
        }
        let Some(lr) = s.line_ref(view, i) else {
            continue;
        };
        let doc = s.doc(lr.doc).unwrap();
        let line = doc.try_line_text(lr.line as usize)?;
        if text {
            writeln!(w, "{line}")?;
            continue;
        }
        let (level, module) = doc.indexed_fields(lr.line as usize).unwrap_or_else(|| {
            let p = &plugins[&lr.doc];
            (p.severity(&line), p.module(&line))
        });
        ExportRow {
            file: &names[&lr.doc],
            line: lr.line as usize + 1,
            timestamp_ns: s.line_time(lr),
            level: level.map_or("", |l| l.label()),
            module: module.unwrap_or_default().trim(),
            message: &line,
        }
        .write(&mut w, format)?;
    }
    if text {
        writeln!(w, "\n# bookmarks")?;
        for i in 0..n {
            if i % 512 == 0 {
                tick(n + i)?
            }
            let Some(lr) = s.line_ref(view, i) else {
                continue;
            };
            if s.is_bookmarked(lr) {
                writeln!(
                    w,
                    "# {}:{} {}",
                    names[&lr.doc],
                    lr.line as usize + 1,
                    s.doc(lr.doc).unwrap().try_line_text(lr.line as usize)?
                )?
            }
        }
        writeln!(w, "# rules")?;
        for rule in s.rules() {
            let scope = match &rule.scope {
                RuleScope::Global => "全局".to_string(),
                RuleScope::Doc(id) => s
                    .doc(*id)
                    .map(|d| d.short_name())
                    .unwrap_or_else(|| format!("文档 {id}")),
                RuleScope::Plugin(plugin) => format!("插件 {plugin}"),
            };
            let matcher = match &rule.matcher {
                neolog_core::style::Matcher::Plain(needle) => needle.raw().to_string(),
                neolog_core::style::Matcher::Regex(re) => format!("/{}/", re.as_str()),
            };
            writeln!(w, "# {} · {} · {}", rule.label, scope, matcher)?;
        }
    }
    tick(total)?;
    w.flush()
}

// The worker may finish just as Cancel is pressed. Only the live receiver
// can publish the staged file. A dropped job cleans it up in either case.
pub struct Staged {
    temp: PathBuf,
    target: PathBuf,
    rows: usize,
}
impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp);
    }
}
impl Staged {
    pub fn prepare(
        s: &Session,
        v: ViewId,
        format: ExportFormat,
        target: PathBuf,
        progress: impl FnMut(usize, usize) -> bool,
    ) -> io::Result<Self> {
        Self::write(s, target, s.visible_len(v), |w| {
            stream(s, v, format, w, progress)
        })
    }
    pub(crate) fn write(
        s: &Session,
        target: PathBuf,
        rows: usize,
        produce: impl FnOnce(&mut BufWriter<fs::File>) -> io::Result<()>,
    ) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if let Ok(real) = target.canonicalize() {
            if s.docs()
                .iter()
                .any(|d| d.path.canonicalize().is_ok_and(|p| p == real))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "不能覆盖已打开的日志",
                ));
            }
        }
        let temp = target.with_file_name(format!(
            ".neolog-export-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let file = fs::File::options()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        let stage = Self { target, temp, rows };
        let mut w = BufWriter::with_capacity(128 * 1024, file);
        produce(&mut w)?;
        w.flush()?;
        Ok(stage)
    }
    pub fn publish(self) -> io::Result<String> {
        fs::rename(&self.temp, &self.target)?;
        Ok(format!(
            "已导出 {} 行到 {}",
            self.rows,
            self.target.display()
        ))
    }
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

    fn render_csv(rows: &[ExportRow<'_>]) -> String {
        let mut bytes = CSV_HEADER.to_vec();
        for row in rows {
            row.write(&mut bytes, ExportFormat::Csv).unwrap()
        }
        String::from_utf8(bytes).unwrap()
    }
    fn render_json_lines(rows: &[ExportRow<'_>]) -> String {
        let mut bytes = Vec::new();
        for row in rows {
            row.write(&mut bytes, ExportFormat::JsonLines).unwrap()
        }
        String::from_utf8(bytes).unwrap()
    }
    fn rows() -> Vec<ExportRow<'static>> {
        vec![ExportRow {
            file: "robot,\"north\".log",
            line: 7,
            timestamp_ns: None,
            level: "ERROR",
            module: "planner",
            message: "failed, retry\n\"now\"",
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
        rows[0].file = "=HYPERLINK(\"https://example.invalid\")";
        rows[0].module = "-1";
        let csv = render_csv(&rows);
        assert!(csv.contains("\"'=HYPERLINK"));
        assert!(csv.contains("ERROR,-1,\"failed"));
        assert!(!csv.contains(",-'1,"));
    }

    #[test]
    fn csv_defuses_formulas_after_leading_whitespace() {
        let mut rows = rows();
        rows[0].module = "\t=1+1";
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

    #[test]
    fn cancelled_or_abandoned_export_keeps_target() {
        let mut s = Session::new(neolog_core::PluginRegistry::new(vec![]));
        let d = s.open_text("x.log", &"err\n".repeat(2048));
        let v = s.create_doc_view(d).unwrap();
        let dir = std::env::temp_dir().join(format!("neolog-export-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("out.txt");
        fs::write(&path, b"original").unwrap();
        s.toggle_bookmark(s.line_ref(v, 1).unwrap());
        for format in ExportFormat::ALL {
            let mut reports = vec![];
            let result = Staged::prepare(&s, v, format, path.clone(), |i, _| {
                reports.push(i);
                i < 512
            });
            assert!(matches!(result,Err(e) if e.kind()==io::ErrorKind::Interrupted));
            assert_eq!(reports, [0, 512]);
            drop(Staged::prepare(&s, v, format, path.clone(), |_, _| true).unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"original");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        }
        Staged::prepare(&s, v, ExportFormat::Text, path.clone(), |_, _| true)
            .unwrap()
            .publish()
            .unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .ends_with("# bookmarks\n# x.log:2 err\n# rules\n"));
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
