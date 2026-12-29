//! Build a complete directory snapshot off the UI thread. All packages must
//! be discovered before validating any of their cross-package references.
use super::*;
use neolog_core::session::ScanControl;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use xml::reader::{EventReader, XmlEvent};

// Bump when changing IDL conversion. A single file can define many types.
const CACHE_VERSION: u32 = 2;
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Cached {
    modified: SystemTime,
    len: u64,
    package: Option<String>,
    blocks: BTreeMap<String, String>,
}
type Cache = BTreeMap<PathBuf, Cached>;

#[derive(Default)]
pub(super) struct Report {
    files: Cache,
    pub sources: BTreeMap<String, PathBuf>,
    pub valid: Arc<BTreeMap<String, String>>,
    pub issues: Vec<String>,
    pub reads: usize,
    pub reused: usize,
}

#[derive(Default)]
pub(super) struct Changes {
    pub full: bool,
    pub revalidate: bool,
    pub paths: BTreeSet<PathBuf>,
}

pub(super) fn is_definition(path: &Path) -> bool {
    is_idl(path)
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("msg"))
}
fn package_name(path: &Path) -> Result<String, String> {
    let text = read_msg(path)?;
    let mut depth = 0;
    let mut name = None;
    for event in EventReader::from_str(&text) {
        match event.map_err(|e| e.to_string())? {
            XmlEvent::StartElement { name: tag, .. } => {
                depth += 1;
                if depth == 1 && tag.local_name != "package" {
                    return Err("根节点应为 package".into());
                }
                if depth == 2 && tag.local_name == "name" {
                    name = Some(String::new());
                }
            }
            XmlEvent::Characters(t) | XmlEvent::CData(t) if depth == 2 => {
                if let Some(n) = &mut name {
                    n.push_str(&t);
                }
            }
            XmlEvent::EndElement { .. } => {
                if depth == 2 {
                    if let Some(n) = name {
                        let package = n.trim();
                        ros2::type_name(&format!("{package}/msg/Test"))?;
                        return Ok(package.to_owned());
                    }
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    Err("找不到 package/name".into())
}

struct Scan<'a> {
    ctl: &'a ScanControl,
    previous: &'a Cache,
    live: Option<&'a Report>,
    changes: Changes,
    seen: BTreeSet<PathBuf>,
    result: Report,
}
impl Scan<'_> {
    fn error(&mut self, path: &Path, e: impl std::fmt::Display) {
        self.result.issues.push(format!("{} · {e}", path.display()));
    }
    fn visit(&mut self, root: &Path) {
        // An explicitly selected msg folder also inherits its parent's manifest.
        let mut stack = vec![(root.to_owned(), None::<String>)];
        while let Some((dir, mut package)) = stack.pop() {
            if self.ctl.cancelled() {
                return;
            }
            if !self.seen.insert(dir.clone()) {
                continue;
            }
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    self.error(&dir, e);
                    continue;
                }
            };
            let manifest = if dir == root && dir.ends_with("msg") {
                dir.parent().unwrap_or(&dir).join("package.xml")
            } else {
                dir.join("package.xml")
            };
            if manifest.is_file() {
                match package_name(&manifest) {
                    Ok(name) => package = Some(name),
                    Err(e) => {
                        self.error(&manifest, e);
                        package = None;
                    }
                }
            }
            if package.is_none() && dir.ends_with("msg") {
                package = dir
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    .map(String::from);
            }
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries {
                if self.ctl.cancelled() {
                    return;
                }
                let entry = match entry {
                    Ok(v) => v,
                    Err(e) => {
                        self.error(&dir, e);
                        continue;
                    }
                };
                let path = entry.path();
                match entry.file_type() {
                    Ok(t) if t.is_dir() && !t.is_symlink() => {
                        // Windows junctions can point back to an ancestor.
                        #[cfg(windows)]
                        {
                            use std::os::windows::fs::MetadataExt;
                            match entry.metadata() {
                                Ok(m) if m.file_attributes() & 0x400 != 0 => continue,
                                Err(e) => {
                                    self.error(&path, e);
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        dirs.push(path);
                    }
                    Ok(t) if t.is_file() && is_definition(&path) => files.push(path),
                    Err(e) => self.error(&path, e),
                    _ => {}
                }
            }
            dirs.sort();
            stack.extend(dirs.into_iter().rev().map(|d| (d, package.clone())));
            // Keep the original .msg when the generated .idl is alongside it.
            files.sort_by(|a, b| is_idl(a).cmp(&is_idl(b)).then_with(|| a.cmp(b)));
            for path in files {
                if self.ctl.cancelled() {
                    return;
                }
                let pkg = package.as_deref().or_else(|| dir.file_name()?.to_str());
                let ty = if is_idl(&path) {
                    None
                } else {
                    let Some(ty) = pkg
                        .zip(path.file_stem().and_then(|s| s.to_str()))
                        .and_then(|(p, n)| ros2::type_name(&format!("{p}/msg/{n}")).ok())
                    else {
                        self.error(&path, "无法识别包名或消息类型");
                        continue;
                    };
                    if self.duplicate(&ty, &path) {
                        continue;
                    }
                    Some(ty)
                };
                match self.read(&path, pkg, ty) {
                    Ok(data) => {
                        for name in data.blocks.keys() {
                            if !self.duplicate(name, &path) {
                                self.result.sources.insert(name.clone(), path.clone());
                            }
                        }
                        self.result.files.insert(path, data);
                    }
                    Err(err) => {
                        self.error(&path, err);
                        // A broken IDL file may no longer even yield its type
                        // names. Keep only live bindings, never cache the error.
                        if let Some(old) = self.live {
                            for (name, file) in &old.sources {
                                if file == &path
                                    && old.valid.contains_key(name)
                                    && !self.duplicate(name, &path)
                                {
                                    self.result.sources.insert(name.clone(), path.clone());
                                    self.result
                                        .issues
                                        .push(format!("{name} · 更新失败，仍使用上一次有效定义"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn duplicate(&mut self, ty: &str, path: &Path) -> bool {
        let Some(first) = self.result.sources.get(ty) else {
            return false;
        };
        self.result.issues.push(format!(
            "重复类型 {ty} · 使用 {} · 忽略 {}",
            first.display(),
            path.display()
        ));
        true
    }

    fn read(
        &mut self,
        path: &Path,
        package: Option<&str>,
        ty: Option<String>,
    ) -> Result<Cached, String> {
        let meta = fs::metadata(path).map_err(|e| e.to_string())?;
        let modified = meta.modified().map_err(|e| e.to_string())?;
        let len = meta.len();
        let old = self
            .previous
            .get(path)
            .filter(|v| v.modified == modified && v.len == len && v.package.as_deref() == package);
        if let Some(old) = old.filter(|_| !self.changes.full && !self.changes.paths.contains(path))
        {
            self.result.reused += 1;
            return Ok(old.clone());
        }
        self.result.reads += 1;
        let text = read_msg(path)?;
        let blocks = match ty {
            Some(ty) => BTreeMap::from([(ty, text)]),
            None => ros2::idl::parse(&text, package)?,
        };
        Ok(Cached {
            modified,
            len,
            package: package.map(str::to_owned),
            blocks,
        })
    }
}

pub(super) fn scan(
    roots: &[PathBuf],
    cache_path: &Path,
    previous: Option<&Report>,
    changes: Changes,
    manual: &Definitions,
    ctl: &ScanControl,
) -> Report {
    let cold: Cache = if previous.is_none() && !changes.full {
        fs::read(cache_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<(u32, Cache)>(&b).ok())
            .filter(|(version, _)| *version == CACHE_VERSION)
            .map(|(_, files)| files)
            .unwrap_or_default()
    } else {
        Cache::new()
    };
    let old = previous.map_or(&cold, |r| &r.files);
    let mut scan = Scan {
        ctl,
        previous: old,
        live: previous,
        changes,
        seen: BTreeSet::new(),
        result: Report::default(),
    };
    for root in roots {
        scan.visit(root);
    }
    let mut result = scan.result;
    // No filesystem or package changes on a periodic check. Keep the immutable
    // type map and all compiled channel plans, without traversing dependencies.
    if !scan.changes.full && !scan.changes.revalidate {
        if let Some(prev) = previous.filter(|r| {
            r.issues.is_empty() && r.sources == result.sources && r.files == result.files
        }) {
            result.valid = prev.valid.clone();
            return result;
        }
    }
    let mut types = BTreeMap::new();
    for (ty, path) in &result.sources {
        let text = result
            .files
            .get(path)
            .and_then(|f| f.blocks.get(ty))
            .or_else(|| previous?.valid.get(ty))
            .expect("registered definition");
        types.insert(ty.clone(), text.clone());
    }
    let mut defs = Definitions {
        directory: Arc::new(types),
        ..manual.clone()
    };
    let mut invalid = vec![];
    for (i, (ty, path)) in result.sources.iter().enumerate() {
        if ctl.cancelled() {
            return Report::default();
        }
        ctl.report(i, result.sources.len());
        if let Err(e) = defs.validate_type(ty) {
            result
                .issues
                .push(format!("{ty} · {} · {e}", path.display()));
            invalid.push(ty.clone());
        }
    }
    // Preserve a previously valid live layout on a malformed in-place edit.
    // A removed or renamed source deliberately drops its old binding.
    if let Some(prev) = previous {
        for ty in &invalid {
            if let Some(old) = prev
                .valid
                .get(ty)
                .filter(|_| prev.sources.get(ty) == result.sources.get(ty))
            {
                if defs.directory.get(ty) != Some(old) {
                    Arc::make_mut(&mut defs.directory).insert(ty.clone(), old.clone());
                }
            }
        }
    }
    for ty in invalid {
        if defs.validate_type(&ty).is_ok() {
            result
                .issues
                .push(format!("{ty} · 更新失败，仍使用上一次有效定义"));
        } else {
            Arc::make_mut(&mut defs.directory).remove(&ty);
        }
    }
    result.valid = defs.directory;
    if !ctl.cancelled() && *old != result.files {
        let save = serde_json::to_string(&(CACHE_VERSION, &result.files))
            .map_err(|e| e.to_string())
            .and_then(|json| config::save_atomic(cache_path, &json));
        if let Err(err) = save {
            result.issues.push(format!("目录缓存写入失败 · {err}"));
        }
    }
    result
}
