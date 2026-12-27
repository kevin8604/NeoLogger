use super::*;
use neolog_core::ViewId;
pub type Hits = Vec<usize>;
pub fn mark(s: &mut Session, v: ViewId, hits: &Hits) -> usize {
    s.mark_many(v, hits)
}
pub fn json(
    s: &Session,
    v: ViewId,
    w: &mut impl Write,
) -> io::Result<(Vec<export::ExportRow>, String)> {
    let count = s.visible_len(v);
    let mut rows = Vec::with_capacity(count);
    for row in 0..count {
        let lr = s.line_ref(v, row).unwrap();
        let text = &s.line_text(lr);
        let p = s.plugin_for(lr.doc);
        rows.push(export::ExportRow {
            file: s.doc(lr.doc).unwrap().short_name(),
            line: row + 1,
            timestamp_ns: s.line_time(lr),
            level: p
                .severity(text)
                .map(|x| x.label().to_string())
                .unwrap_or_default(),
            module: p.module(text).unwrap_or_default().trim().into(),
            message: text.to_string(),
        });
    }
    let output = export::render_json_lines(&rows);
    w.write_all(output.as_bytes())?;
    Ok((rows, output))
}
pub fn find(s: &Session, v: ViewId) -> Hits {
    let mut hits = Hits::default();
    for i in 0..s.visible_len(v) {
        if s.line_text(s.line_ref(v, i).unwrap()).contains("packet") {
            hits.push(i);
        }
    }
    hits
}
