use super::*;
use neolog_core::ViewId;
pub type Hits = neolog_core::RowSet;
pub fn mark(s: &mut Session, v: ViewId, hits: &Hits) -> usize {
    s.mark_iter(v, hits.iter())
}
pub fn json(s: &Session, v: ViewId, w: &mut impl Write) -> io::Result<usize> {
    let mut samples = 0;
    export::stream(s, v, export::ExportFormat::JsonLines, w, |i, _| {
        if i > 0 && i % 524288 == 0 {
            samples += 1;
            stage(&format!("json_progress={i}"), Instant::now());
        }
        true
    })?;
    Ok(samples)
}
pub fn find(s: &Session, v: ViewId) -> Hits {
    s.find_rows(v, |line| line.contains("packet"), |_, _| true)
}
