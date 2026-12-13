// re-entrant settings gate so nested read, save, and write calls on one thread never deadlock
use crate::settings::schema;
use serde_json::Value;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::{self, ThreadId};

struct ReentrantState {
    owner: Option<ThreadId>,
    depth: usize,
}

struct ReentrantLock {
    state: Mutex<ReentrantState>,
    cv: Condvar,
}

impl ReentrantLock {
    fn new() -> Self {
        Self {
            state: Mutex::new(ReentrantState {
                owner: None,
                depth: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> ReentrantGuard<'_> {
        let me = thread::current().id();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(owner) = guard.owner {
            if owner == me {
                guard.depth += 1;
                return ReentrantGuard { lock: self };
            }
            guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.owner = Some(me);
        guard.depth = 1;
        ReentrantGuard { lock: self }
    }
}

pub struct ReentrantGuard<'a> {
    lock: &'a ReentrantLock,
}

impl Drop for ReentrantGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.lock.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.depth > 1 {
            guard.depth -= 1;
        } else {
            guard.depth = 0;
            guard.owner = None;
            self.lock.cv.notify_one();
        }
    }
}

// acquire before OBS apply/preview locks; keep a save and its live application ordered.
fn gate() -> &'static ReentrantLock {
    static GATE: OnceLock<ReentrantLock> = OnceLock::new();
    GATE.get_or_init(ReentrantLock::new)
}

fn save_apply_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

// serialize read-modify-apply operations without holding gate() across slow OBS IPC;
// always acquire before gate()
pub fn with_save_apply_lock<T, F: FnOnce() -> T>(f: F) -> T {
    let _guard = save_apply_lock().lock().unwrap_or_else(|e| e.into_inner());
    f()
}

pub fn lock_gate() -> ReentrantGuard<'static> {
    gate().lock()
}

pub fn with_gate<T, F: FnOnce() -> T>(f: F) -> T {
    let _guard = lock_gate();
    f()
}

pub fn update<F: FnOnce(&mut Value)>(change: F) -> Result<(), String> {
    with_gate(|| {
        let mut settings = schema::read_settings_checked()?;
        change(&mut settings);
        let normalized = schema::normalize_checked(&settings)?;
        schema::write_settings(&normalized)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant};

    #[test]
    fn reentrant_gate_allows_nested_same_thread_calls() {
        let val = with_gate(|| with_gate(|| 42));
        assert_eq!(val, 42);
    }

    #[test]
    fn gate_is_not_blocked_during_slow_apply() {
        let (entered_apply_tx, entered_apply_rx) = mpsc::channel();
        let (release_apply_tx, release_apply_rx) = mpsc::channel();

        let apply_handle = thread::spawn(move || {
            with_save_apply_lock(|| {
                with_gate(|| {
                    // simulate quick settings write under gate()
                });
                let _ = entered_apply_tx.send(());
                let _ = release_apply_rx.recv_timeout(Duration::from_secs(2));
            });
        });

        entered_apply_rx.recv_timeout(Duration::from_secs(2)).expect("entered apply phase");
        let start = Instant::now();
        let read_ok = with_gate(|| true);
        let elapsed = start.elapsed();
        assert!(read_ok);
        assert!(
            elapsed < Duration::from_millis(80),
            "with_gate stalled during slow apply: {elapsed:?}"
        );

        let _ = release_apply_tx.send(());
        apply_handle.join().unwrap();
    }

    #[test]
    fn save_apply_lock_serializes_concurrent_updates_without_losing_changes() {
        let shared = Arc::new(Mutex::new(0usize));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let shared_c = Arc::clone(&shared);
            let in_flight_c = Arc::clone(&in_flight);
            handles.push(thread::spawn(move || {
                with_save_apply_lock(|| {
                    let prev = in_flight_c.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(prev, 0, "save_apply_lock allowed concurrent apply");
                    let cur = with_gate(|| *shared_c.lock().unwrap_or_else(|e| e.into_inner()));
                    thread::sleep(Duration::from_millis(5));
                    with_gate(|| {
                        *shared_c.lock().unwrap_or_else(|e| e.into_inner()) = cur + 1;
                    });
                    in_flight_c.fetch_sub(1, Ordering::SeqCst);
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(*shared.lock().unwrap_or_else(|e| e.into_inner()), 8);
    }

    #[test]
    fn save_apply_lock_and_gate_contention_preserves_order_and_reader_liveness() {
        let state_val = Arc::new(Mutex::new(0usize));
        let stop_readers = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_reads = Arc::new(AtomicUsize::new(0));
        let mut reader_handles = Vec::new();
        for _ in 0..4 {
            let stop_c = Arc::clone(&stop_readers);
            let reads_c = Arc::clone(&reader_reads);
            let val_c = Arc::clone(&state_val);
            reader_handles.push(thread::spawn(move || {
                while !stop_c.load(Ordering::Relaxed) {
                    let v = with_gate(|| *val_c.lock().unwrap_or_else(|e| e.into_inner()));
                    assert!(v <= 60);
                    reads_c.fetch_add(1, Ordering::Relaxed);
                    thread::yield_now();
                }
            }));
        }

        let mut writer_handles = Vec::new();
        for _ in 0..6 {
            let val_c = Arc::clone(&state_val);
            writer_handles.push(thread::spawn(move || {
                for _ in 0..10 {
                    with_save_apply_lock(|| {
                        let next = with_gate(|| {
                            let mut g = val_c.lock().unwrap_or_else(|e| e.into_inner());
                            *g += 1;
                            *g
                        });
                        // simulate slow OBS IPC outside gate()
                        thread::sleep(Duration::from_millis(2));
                        let observed = with_gate(|| *val_c.lock().unwrap_or_else(|e| e.into_inner()));
                        assert_eq!(observed, next, "save_apply_lock must prevent interleaved writes");
                    });
                }
            }));
        }
        for h in writer_handles {
            h.join().unwrap();
        }
        stop_readers.store(true, Ordering::Relaxed);
        for h in reader_handles {
            h.join().unwrap();
        }
        assert_eq!(*state_val.lock().unwrap_or_else(|e| e.into_inner()), 60);
        assert!(reader_reads.load(Ordering::Relaxed) > 0);
    }
}
