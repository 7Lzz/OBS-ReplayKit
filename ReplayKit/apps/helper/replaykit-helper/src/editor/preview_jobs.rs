// bounded 2-slot background worker pool for editor preview generation with 10s error retention and a 64-entry map cap
use crate::editor::job_coordinator;
use crate::log;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static SLOTS_IN_USE: AtomicUsize = AtomicUsize::new(0);
const MAX_SLOTS: usize = 2;

struct PreviewJob {
    running: bool,
    error: Option<String>,
    finished_at: Instant,
}

pub struct PreviewJobs {
    jobs: Arc<Mutex<HashMap<String, PreviewJob>>>,
}

impl PreviewJobs {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn ensure<F>(&self, key: &str, source: PathBuf, work: F) -> Option<String>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        jobs.retain(|_, j| j.running || now.saturating_duration_since(j.finished_at) < Duration::from_secs(10));
        if let Some(existing) = jobs.get(key) {
            return if existing.running {
                None
            } else {
                existing.error.clone()
            };
        }
        // describe is polled by the editor; saturated requests stay pending without allocating queued workers
        loop {
            let cur = SLOTS_IN_USE.load(Ordering::Acquire);
            if cur >= MAX_SLOTS {
                return None;
            }
            if SLOTS_IN_USE
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
        if jobs.len() >= 64 {
            let mut finished: Vec<(String, Instant)> = jobs
                .iter()
                .filter(|(_, j)| !j.running)
                .map(|(k, j)| (k.clone(), j.finished_at))
                .collect();
            finished.sort_by_key(|(_, t)| *t);
            let drop_n = jobs.len().saturating_sub(63);
            for (k, _) in finished.into_iter().take(drop_n) {
                jobs.remove(&k);
            }
        }
        jobs.insert(
            key.to_string(),
            PreviewJob {
                running: true,
                error: None,
                finished_at: now,
            },
        );
        let jobs_ref = self.jobs.clone();
        let key_owned = key.to_string();
        std::thread::spawn(move || {
            struct SlotDrop {
                jobs_ref: Arc<Mutex<HashMap<String, PreviewJob>>>,
                key: String,
                finished: bool,
            }
            impl Drop for SlotDrop {
                fn drop(&mut self) {
                    if !self.finished {
                        let mut g = self.jobs_ref.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(j) = g.get_mut(&self.key) {
                            j.running = false;
                            j.error.get_or_insert_with(|| "internal error".to_string());
                            j.finished_at = Instant::now();
                        }
                    }
                    SLOTS_IN_USE.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let mut slot_guard = SlotDrop {
                jobs_ref: Arc::clone(&jobs_ref),
                key: key_owned.clone(),
                finished: false,
            };
            // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
            let err = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _reader = job_coordinator::read_source(&source);
                work()
            })) {
                Ok(Ok(())) => None,
                Ok(Err(e)) => {
                    log::write(&format!("Preview job: {e}"));
                    Some(e)
                }
                Err(_) => {
                    log::write_crash_report("preview_jobs", "preview worker panicked", false);
                    Some("internal error".to_string())
                }
            };
            let mut g = jobs_ref.lock().unwrap_or_else(|e| e.into_inner());
            if err.is_none() {
                g.remove(&key_owned);
            } else if let Some(j) = g.get_mut(&key_owned) {
                j.running = false;
                j.error = err;
                j.finished_at = Instant::now();
            }
            slot_guard.finished = true;
        });
        None
    }
}

impl Default for PreviewJobs {
    fn default() -> Self {
        Self::new()
    }
}
