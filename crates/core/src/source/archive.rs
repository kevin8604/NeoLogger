//! Archive names are metadata only. No paths supplied by a ZIP are extracted.
use super::*;
use std::io::Write;
use std::path::Path;

const LIMIT: u64 = 16 * 1024 * 1024 * 1024;
fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
fn invalid(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}
fn spool(
    mut r: impl Read,
    total: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<File> {
    let mut file = tempfile::tempfile()?;
    let mut block = vec![0; 256 * 1024];
    let mut bytes = 0;
    loop {
        if !progress(bytes, total.max(bytes + 1)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = r.read(&mut block)?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > LIMIT {
            return Err(invalid("归档展开后超过 16 GiB"));
        }
        file.write_all(&block[..n])?;
    }
    file.rewind()?;
    Ok(file)
}
impl LogDoc {
    pub fn compressed(path: &Path) -> bool {
        matches!(
            extension(path).as_str(),
            "gz" | "gzipped" | "gzip" | "zip" | "zst" | "zstd"
        )
    }
    pub fn archive_entries(path: &Path) -> io::Result<Vec<Option<String>>> {
        if extension(path) != "zip" {
            return Ok(vec![None]);
        }
        let mut zip = zip::ZipArchive::new(File::open(path)?).map_err(invalid)?;
        let mut entries = Vec::new();
        let mut total = 0u64;
        for i in 0..zip.len() {
            let entry = zip.by_index_raw(i).map_err(invalid)?;
            if !entry.is_file() || entry.is_symlink() || entry.name().starts_with("__MACOSX/") {
                continue;
            }
            total = total.saturating_add(entry.size());
            if total > LIMIT || entries.len() >= 4096 {
                return Err(invalid("ZIP 展开超过 16 GiB 或 4096 个文件"));
            }
            entries.push(Some(entry.name().to_owned()));
        }
        if entries.is_empty() {
            return Err(invalid("ZIP 没有可读文件"));
        }
        Ok(entries)
    }
    pub fn open_member(
        id: DocId,
        path: &Path,
        member: Option<&str>,
        forced: Option<TextEncoding>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Self> {
        if !Self::compressed(path) {
            return Self::open_progress(id, path, forced, progress);
        }
        let input = File::open(path)?;
        let mut label = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let file = match extension(path).as_str() {
            "zip" => {
                label = match member {
                    Some(member) => member.to_owned(),
                    None => Self::archive_entries(path)?.remove(0).unwrap(),
                };
                let mut zip = zip::ZipArchive::new(input).map_err(invalid)?;
                let entry = zip.by_name(&label).map_err(invalid)?;
                if !entry.is_file() || entry.is_symlink() {
                    return Err(invalid("不支持的归档成员"));
                }
                let total = entry.size();
                let file = spool(entry, total, progress)?;
                if file.metadata()?.len() != total {
                    return Err(invalid("归档成员长度不符"));
                }
                file
            }
            "gz" | "gzip" | "gzipped" => {
                spool(flate2::read::MultiGzDecoder::new(input), 0, progress)?
            }
            _ => spool(zstd::stream::read::Decoder::new(input)?, 0, progress)?,
        };
        let mut doc = Self::from_file(id, path.to_owned(), file, forced, progress, true)?;
        doc.archive_member = Some(label);
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gzip_zstd_zip_decoding_cancel_and_session() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("sys.log.gz");
        let b = tmp.path().join("sys.log.zst");
        let z = tmp.path().join("many.zip");
        let data = "10:00:00 ERROR 测试\n  stack\n".as_bytes();
        let mut enc = flate2::write::GzEncoder::new(File::create(&a).unwrap(), Default::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap();
        std::fs::write(&b, zstd::stream::encode_all(data, 1).unwrap()).unwrap();
        for path in [a, b] {
            let d = LogDoc::open(0, &path).unwrap();
            assert_eq!(d.len(), 2);
            assert!(d.line_text(0).contains("测试"));
            assert!(
                matches!(LogDoc::open_progress(0,&path,None,&mut |_,_|false),Err(e) if e.kind()==io::ErrorKind::Interrupted)
            );
        }
        let mut zip = zip::ZipWriter::new(File::create(&z).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("test/a.log", options).unwrap();
        zip.write_all(data).unwrap();
        zip.start_file("../b.log", options).unwrap();
        zip.write_all(&[0xd6, 0xd0, 0xce, 0xc4, 10]).unwrap();
        zip.finish().unwrap();
        let entries = LogDoc::archive_entries(&z).unwrap();
        assert_eq!(entries.len(), 2);
        let mut s = crate::Session::new(crate::PluginRegistry::new(vec![]));
        for e in &entries {
            let d = LogDoc::open_member(0, &z, e.as_deref(), None, &mut |_, _| true).unwrap();
            let id = s.attach_document(d);
            s.create_doc_view(id).unwrap();
        }
        assert_eq!(&*s.doc(1).unwrap().line_text(0), "中文");
        let snap = s.snapshot();
        s.restore(&snap).unwrap();
        s.reload_doc(1, crate::ReloadMode::Rewrite).unwrap();
        assert_eq!(s.doc(0).unwrap().len(), 2);
        assert_eq!(&*s.doc(1).unwrap().line_text(0), "中文");
        assert!(!tmp.path().join("test/a.log").exists());
    }
}
