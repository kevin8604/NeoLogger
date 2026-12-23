//! Latest request wins. Two readers bound concurrent CPU work and share
//! immutable document buffers with the UI. Cancelling drops queued snapshots.
use eframe::egui;
use neolog_core::session::ScanControl;
use std::{
    collections::VecDeque,
    sync::{mpsc, Arc, Condvar, Mutex, OnceLock},
    time::Duration,
};
pub const LARGE: usize = 16_384;
type Work = Box<dyn FnOnce() + Send>;
type Queue = (Mutex<VecDeque<(Arc<ScanControl>, Work)>>, Condvar);
fn queue() -> &'static Queue {
    static Q: OnceLock<Queue> = OnceLock::new();
    static START: std::sync::Once = std::sync::Once::new();
    let q = Q.get_or_init(Default::default);
    START.call_once(|| {
        for _ in 0..2 {
            std::thread::spawn(move || loop {
                let (token, task) = {
                    let guard = q.0.lock().unwrap();
                    q.1.wait_while(guard, |g| g.is_empty())
                        .unwrap()
                        .pop_front()
                        .unwrap()
                };
                if !token.cancelled() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                }
            });
        }
    });
    q
}
pub struct Job<T> {
    pub control: Arc<ScanControl>,
    result: mpsc::Receiver<T>,
}
impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.control.cancel();
        let q = queue();
        if let Ok(mut jobs) = q.0.try_lock() {
            jobs.retain(|(c, _)| !c.cancelled());
        }
    }
}
impl<T: Send + 'static> Job<T> {
    pub fn start(f: impl FnOnce(Arc<ScanControl>) -> T + Send + 'static) -> Self {
        let control = Arc::new(ScanControl::default());
        let cancel = control.clone();
        let (send, result) = mpsc::channel();
        let q = queue();
        q.0.lock().unwrap().push_back((
            control.clone(),
            Box::new(move || {
                let data = f(cancel.clone());
                if !cancel.cancelled() {
                    let _ = send.send(data);
                }
            }),
        ));
        q.1.notify_one();
        Self { control, result }
    }
    pub fn poll(&self, ctx: &egui::Context) -> Option<Result<T, String>> {
        match self.result.try_recv() {
            Ok(data) => Some(Ok(data)),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(16));
                None
            }
            Err(_) => Some(Err("后台任务已中止".into())),
        }
    }
    pub fn label(&self, title: &str) -> String {
        let (done, total) = self.control.progress();
        if total > 0 {
            format!("{title} {done}/{total}")
        } else {
            title.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_request_interrupts_old_scan_and_delivers_new_result() {
        let (entered_tx, entered) = mpsc::channel();
        let (exit_tx, exit) = mpsc::channel();
        let timeout = Duration::from_secs(10);
        let old = Job::start(move |token| {
            entered_tx.send(()).unwrap();
            while !token.cancelled() {
                std::thread::yield_now();
            }
            exit_tx.send(()).unwrap();
        });
        entered.recv_timeout(timeout).unwrap();
        drop(old);
        let new = Job::start(|_| 42);
        exit.recv_timeout(timeout).unwrap();
        assert_eq!(new.result.recv_timeout(timeout).unwrap(), 42);
    }
}
