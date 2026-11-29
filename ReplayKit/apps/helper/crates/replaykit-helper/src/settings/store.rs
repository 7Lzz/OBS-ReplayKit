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
        schema::write_settings(&normalized);
        Ok(())
    })
}
