//! One background reader, so selecting a directory never starts one decoder per bag.
use neolog_core::LogDoc;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::thread::JoinHandle;

pub enum Destination {
    Tabs,
    Directory(PathBuf, Vec<String>),
    Follow,
}

pub struct Batch {
    pub destination: Destination,
    pub paths: Vec<PathBuf>,
}

#[derive(Default)]
struct Progress {
    cancel: AtomicBool,
    current: AtomicUsize,
    percent: AtomicUsize,
    bytes: AtomicUsize,
    total: AtomicUsize,
}

pub type Loaded = Vec<(PathBuf, std::io::Result<LogDoc>)>;

struct Running {
    job: Batch,
    progress: Arc<Progress>,
    worker: JoinHandle<Loaded>,
    started: std::time::Instant,
}

#[derive(Default)]
pub struct Loader {
    queue: VecDeque<Batch>,
    running: Option<Running>,
}

impl Loader {
    pub fn needs_start(&self) -> bool {
        self.running.is_none() && !self.queue.is_empty()
    }

    pub fn pending(&self, path: &Path) -> bool {
        self.queue
            .iter()
            .chain(self.running.iter().map(|r| &r.job))
            .any(|job| job.paths.iter().any(|p| p == path))
    }

    pub fn enqueue(&mut self, paths: Vec<PathBuf>, destination: Destination) {
        if paths.is_empty() {
            return;
        }
        self.queue.push_back(Batch { paths, destination });
    }

    pub fn status(&self) -> Option<String> {
        let r = self.running.as_ref()?;
        let i = r.progress.current.load(Ordering::Relaxed);
        let name = r.job.paths.get(i)?.file_name()?.to_string_lossy();
        let bytes = r.progress.bytes.load(Ordering::Relaxed);
        let total = r.progress.total.load(Ordering::Relaxed);
        let rate = bytes as f64 / r.started.elapsed().as_secs_f64().max(0.1) / 1048576.;
        let extra = if total > 0 && r.job.paths.len() == 1 {
            format!(
                " · {:.1}/{:.1} MiB · {rate:.1} MiB/s",
                bytes as f64 / 1048576.,
                total as f64 / 1048576.
            )
        } else {
            String::new()
        };
        Some(format!(
            "索引 {} / {} · {} · {}%{extra}",
            i + 1,
            r.job.paths.len(),
            name,
            r.progress.percent.load(Ordering::Relaxed)
        ))
    }

    pub fn fraction(&self) -> Option<f32> {
        let r = self.running.as_ref()?;
        Some(
            (r.progress.current.load(Ordering::Relaxed) as f32
                + r.progress.percent.load(Ordering::Relaxed) as f32 / 100.)
                / r.job.paths.len().max(1) as f32,
        )
    }
    pub fn cancel(&self) {
        if let Some(r) = &self.running {
            r.progress.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn poll(
        &mut self,
        ctx: &eframe::egui::Context,
        plugins: &neolog_core::PluginRegistry,
        follow: bool,
    ) -> Option<Result<(Destination, Loaded), String>> {
        if self.running.is_none() {
            let job = self.queue.pop_front()?;
            let progress = Arc::new(Progress::default());
            let state = progress.clone();
            let paths = job.paths.clone();
            let plugins = plugins.clone();
            let worker = std::thread::spawn(move || {
                let mut docs = Vec::new();
                for (i, path) in paths.into_iter().enumerate() {
                    if state.cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    state.current.store(i, Ordering::Relaxed);
                    state.percent.store(0, Ordering::Relaxed);
                    let mut report = |offset: u64, size: u64| {
                        state.bytes.store(offset as usize, Ordering::Relaxed);
                        state.total.store(size as usize, Ordering::Relaxed);
                        state.percent.store(
                            (offset.saturating_mul(100) / size.max(1)) as usize,
                            Ordering::Relaxed,
                        );
                        !state.cancel.load(Ordering::Relaxed)
                    };
                    let entries = match LogDoc::archive_entries(&path) {
                        Ok(entries) => entries,
                        Err(e) => {
                            docs.push((path, Err(e)));
                            continue;
                        }
                    };
                    for member in entries {
                        if state.cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let doc = if LogDoc::compressed(&path) {
                            LogDoc::open_member(0, &path, member.as_deref(), None, &mut report)
                        } else if follow {
                            LogDoc::open_follow_progress(0, &path, None, &mut report)
                        } else {
                            LogDoc::open_progress(0, &path, None, &mut report)
                        };
                        let doc = doc.and_then(|mut doc| {
                            if !neolog_core::Session::prepare_document(
                                &mut doc,
                                &plugins,
                                |at, total| {
                                    state.percent.store(
                                        at.saturating_mul(100) / total.max(1),
                                        Ordering::Relaxed,
                                    );
                                    !state.cancel.load(Ordering::Relaxed)
                                },
                            ) {
                                return Err(std::io::ErrorKind::Interrupted.into());
                            }
                            Ok(doc)
                        });
                        docs.push((path.clone(), doc));
                    }
                }
                docs
            });
            self.running = Some(Running {
                started: std::time::Instant::now(),
                job,
                progress,
                worker,
            });
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(80));
        if !self.running.as_ref()?.worker.is_finished() {
            return None;
        }
        let r = self.running.take()?;
        if r.progress.cancel.load(Ordering::Relaxed) {
            return Some(Err("已取消本批加载".into()));
        }
        Some(
            r.worker
                .join()
                .map(|docs| (r.job.destination, docs))
                .map_err(|_| "后台读取失败".into()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_reader_stages_documents_in_selection_order() {
        let dir = std::env::temp_dir().join(format!("neo-reader-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bag = dir.join("test.MCAP");
        let missing = dir.join("missing.mcap");
        std::fs::write(&bag, b"\x89MCAP0\r\n").unwrap();
        let mut loader = Loader::default();
        let ctx = eframe::egui::Context::default();
        loader.enqueue(vec![bag.clone(), missing.clone()], Destination::Tabs);
        assert!(loader.pending(&bag));
        assert!(loader.needs_start());
        let wait = std::time::Instant::now();
        let result = loop {
            if let Some(done) = loader.poll(
                &ctx,
                &neolog_core::PluginRegistry::new(neolog_plugins::builtin_plugins()),
                false,
            ) {
                break done;
            }
            assert!(wait.elapsed() < std::time::Duration::from_secs(10));
            std::thread::yield_now();
        };
        let (_, docs) = result.unwrap();
        assert_eq!(docs[0].0, bag);
        assert!(docs[0].1.as_ref().unwrap().bag().is_some());
        assert_eq!(docs[1].0, missing);
        assert!(docs[1].1.is_err());
        assert!(!loader.pending(&bag));
        assert!(!loader.needs_start());
        drop(docs);
        std::fs::remove_file(bag).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
