// coordinates clip jobs, editor sessions, the compression queue, and reader/changer locks so a clip is never modified while another job or open editor relies on it
use crate::locales;
use crate::log;
use crate::state::{constants, state};
use crate::storage::file_util::{self, JobUpdate};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

struct EditorSession {
    id: String,
    revision: i64,
    paths: HashSet<String>,
}

struct ReservationInner {
    id: String,
    instant: bool,
    cancel: Arc<AtomicBool>,
    state: Mutex<ResState>,
}

struct JobEntry {
    inner: Arc<ReservationInner>,
    paths: Vec<String>,
}

#[derive(Default)]
struct ResState {
    started: bool,
    finished: bool,
    committed: bool,
}

#[derive(Default)]
struct CoordinatorState {
    jobs: HashMap<String, JobEntry>,
    editors: HashMap<String, EditorSession>,
    compression_queue: HashSet<String>,
    readers: HashMap<String, usize>,
    changing: HashSet<String>,
}

struct Coordinator {
    state: Mutex<CoordinatorState>,
    cv: Condvar,
}

fn coord() -> &'static Coordinator {
    static C: OnceLock<Coordinator> = OnceLock::new();
    C.get_or_init(|| Coordinator {
        state: Mutex::new(CoordinatorState::default()),
        cv: Condvar::new(),
    })
}

fn norm_key(path: &Path) -> String {
    file_util::full_path(path).to_string_lossy().to_ascii_lowercase()
}

pub struct SourceReader {
    key: Option<String>,
}

impl Drop for SourceReader {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = g.readers.get_mut(&key) {
            if *count <= 1 {
                g.readers.remove(&key);
            } else {
                *count -= 1;
            }
        }
        coord().cv.notify_all();
    }
}

pub fn read_source(path: &Path) -> SourceReader {
    let key = norm_key(path);
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    while g.changing.contains(&key) {
        g = coord().cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    *g.readers.entry(key.clone()).or_insert(0) += 1;
    SourceReader { key: Some(key) }
}

struct ChangeGuard {
    keys: Vec<String>,
}

impl Drop for ChangeGuard {
    fn drop(&mut self) {
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        for key in &self.keys {
            g.changing.remove(key);
        }
        coord().cv.notify_all();
    }
}

// marks key in g.changing and releases the global mutex before running change(), so slow disk retries on one clip never stall other clips or poison the coordinator
pub fn change_source<F>(path: &Path, change: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let key = norm_key(path);
    {
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.changing.insert(key.clone()) {
            return Err(locales::message("helper.thatClipIsAlreadyBeingChanged", &[]));
        }
        let start = Instant::now();
        while g.readers.contains_key(&key) {
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_secs(30) {
                g.changing.remove(&key);
                coord().cv.notify_all();
                return Err(locales::message("helper.theClipIsStillBeingPrepared", &[]));
            }
            let rem = Duration::from_secs(30) - elapsed;
            let (next, _) = coord()
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
    }
    let _guard = ChangeGuard { keys: vec![key] };
    change()
}

// background maintenance variant: skips cleanly (Ok(false)) whenever an open editor, active job, compression queue, or another changer owns the clip
pub fn change_source_if_idle<F>(path: &Path, change: F) -> Result<bool, String>
where
    F: FnOnce() -> Result<(), String>,
{
    let key = norm_key(path);
    {
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        let busy = g.changing.contains(&key)
            || g.compression_queue.contains(&key)
            || g.editors.values().any(|e| e.paths.contains(&key))
            || g.jobs.values().any(|j| j.paths.iter().any(|p| p == &key));
        if busy {
            return Ok(false);
        }
        g.changing.insert(key.clone());
        let start = Instant::now();
        while g.readers.contains_key(&key) {
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_secs(30) {
                g.changing.remove(&key);
                coord().cv.notify_all();
                return Ok(false);
            }
            let rem = Duration::from_secs(30) - elapsed;
            let (next, _) = coord()
                .cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
    }
    let _guard = ChangeGuard { keys: vec![key] };
    change()?;
    Ok(true)
}

pub fn has_active_jobs() -> bool {
    !coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .is_empty()
}

pub fn is_path_busy(path: &Path) -> bool {
    let key = norm_key(path);
    let g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    g.compression_queue.contains(&key)
        || g.editors.values().any(|e| e.paths.contains(&key))
        || g.jobs.values().any(|j| j.paths.iter().any(|p| p == &key))
}

pub fn register_editor(view: &str, id: &str) {
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    g.editors.insert(
        view.to_string(),
        EditorSession {
            id: id.to_string(),
            revision: 0,
            paths: HashSet::new(),
        },
    );
}

pub fn update_editor(
    view: &str,
    id: &str,
    revision: i64,
    paths: Option<&[PathBuf]>,
) -> Result<(), String> {
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    if !g.editors.contains_key(view) {
        g.editors.insert(
            view.to_string(),
            EditorSession {
                id: id.to_string(),
                revision: 0,
                paths: HashSet::new(),
            },
        );
    }
    let valid_rev = g
        .editors
        .get(view)
        .is_some_and(|e| e.id == id && revision > e.revision);
    if !valid_rev {
        return Err(locales::message("editor.editorSessionChanged", &[]));
    }
    if let Some(paths) = paths {
        let norm_paths: Vec<String> = paths.iter().map(|p| norm_key(p)).collect();
        let current_len = {
            let mut merged = g.editors.get(view).unwrap().paths.clone();
            for p in &norm_paths {
                merged.insert(p.clone());
            }
            merged.len()
        };
        if current_len > 128 {
            g.editors.get_mut(view).unwrap().revision = revision;
            return Err(locales::message("editor.tooManyEditorSources", &[]));
        }
        let busy = norm_paths.iter().any(|p| {
            g.compression_queue.contains(p)
                || g.changing.contains(p)
                || g.jobs.values().any(|j| j.paths.iter().any(|jp| jp == p))
        });
        g.editors.get_mut(view).unwrap().revision = revision;
        if busy {
            return Err(locales::message("clips.clipProcessingOpenAfter", &[]));
        }
        let ed = g.editors.get_mut(view).unwrap();
        for p in norm_paths {
            ed.paths.insert(p);
        }
    } else {
        let ed = g.editors.get_mut(view).unwrap();
        ed.revision = revision;
        ed.paths.clear();
    }
    Ok(())
}

pub fn is_editor_source(path: &Path) -> bool {
    let key = norm_key(path);
    let g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    g.editors.values().any(|e| e.paths.contains(&key))
}

pub fn has_open_editor() -> bool {
    let g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    g.editors.values().any(|e| !e.paths.is_empty())
}

pub fn remove_unused_import<F: FnOnce() -> bool>(remove: F) -> bool {
    {
        let g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.jobs.is_empty() || g.editors.values().any(|e| !e.paths.is_empty()) {
            return false;
        }
    }
    remove()
}

pub fn rename_editor_source(from: &Path, to: &Path, view: Option<&str>) {
    let Some(view) = view else { return };
    let from_k = norm_key(from);
    let to_k = norm_key(to);
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ed) = g.editors.get_mut(view)
        && ed.paths.remove(&from_k)
    {
        ed.paths.insert(to_k);
    }
}

pub fn queue_compression(paths: &[PathBuf]) -> Result<(), String> {
    let keys: Vec<String> = paths.iter().map(|p| norm_key(p)).collect();
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    if keys
        .iter()
        .any(|p| g.editors.values().any(|e| e.paths.contains(p)))
    {
        return Err(locales::message("clips.selectedClipOpenInEditor", &[]));
    }
    if keys
        .iter()
        .any(|p| g.jobs.values().any(|j| j.paths.iter().any(|jp| jp == p)))
    {
        return Err(locales::message("clips.selectedClipProcessing", &[]));
    }
    for k in keys {
        g.compression_queue.insert(k);
    }
    Ok(())
}

pub fn clear_compression_queue() {
    coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .compression_queue
        .clear();
}

pub fn try_move(from: &Path, to: &Path) -> Result<bool, String> {
    let from_full = file_util::full_path(from);
    let to_full = file_util::full_path(to);
    let from_k = norm_key(&from_full);
    let to_k = norm_key(&to_full);
    let mut keys = vec![from_k.clone()];
    if to_k != from_k {
        keys.push(to_k.clone());
    }
    {
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        let any_busy = keys.iter().any(|k| {
            g.compression_queue.contains(k)
                || g.readers.contains_key(k)
                || g.changing.contains(k)
                || g.editors.values().any(|e| e.paths.contains(k))
                || g.jobs.values().any(|j| j.paths.iter().any(|p| p == k))
        });
        if any_busy {
            return Ok(false);
        }
        for k in &keys {
            g.changing.insert(k.clone());
        }
    }
    let _guard = ChangeGuard { keys };
    fs::rename(&from_full, &to_full).map_err(|e| e.to_string())?;
    Ok(true)
}

pub struct Reservation {
    inner: Arc<ReservationInner>,
}

impl Reservation {
    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.inner.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancel.load(Ordering::Relaxed)
    }

    // extends this active reservation with secondary source files (added clips, media layers, audio imports) so concurrent deletes/renames/remuxes cannot touch them mid-render
    pub fn add_paths(&self, extra: &[PathBuf]) -> Result<(), String> {
        if extra.is_empty() {
            return Ok(());
        }
        let mut new_keys: Vec<String> = Vec::new();
        for p in extra {
            let k = norm_key(p);
            if !new_keys.contains(&k) {
                new_keys.push(k);
            }
        }
        let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(existing_paths) = g.jobs.get(&self.inner.id).map(|e| e.paths.clone()) else {
            return Err(locales::message("helper.clipOperationIsNoLongerReserved", &[]));
        };
        let to_add: Vec<String> = new_keys
            .into_iter()
            .filter(|k| !existing_paths.contains(k))
            .collect();
        if to_add.is_empty() {
            return Ok(());
        }
        if to_add
            .iter()
            .any(|k| g.compression_queue.contains(k) || g.changing.contains(k))
        {
            return Err(locales::message("clips.clipHasOperationRunning", &[]));
        }
        let conflicts = g.jobs.iter().any(|(id, entry)| {
            id != &self.inner.id && entry.paths.iter().any(|jp| to_add.contains(jp))
        });
        if conflicts {
            return Err(locales::message("clips.clipHasOperationRunning", &[]));
        }
        if let Some(entry) = g.jobs.get_mut(&self.inner.id) {
            entry.paths.extend(to_add);
        }
        Ok(())
    }

    pub fn start<T, W, C>(&self, work: W, complete: C) -> bool
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        C: FnOnce(T) + Send + 'static,
    {
        let inner = self.inner.clone();
        {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.started || st.finished || inner.cancel.load(Ordering::Relaxed) {
                return false;
            }
            st.started = true;
        }
        std::thread::spawn(move || {
            struct FinishGuard<'a>(&'a Arc<ReservationInner>);
            impl Drop for FinishGuard<'_> {
                fn drop(&mut self) {
                    finish_inner(self.0);
                }
            }
            let _finish_guard = FinishGuard(&inner);
            // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            match res {
                Ok(val) => {
                    // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
                    let comp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| complete(val)));
                    if comp.is_err() {
                        log::write_crash_report("clip_completion", "clip completion panicked", false);
                        file_util::set_upload_state(
                            &inner.id,
                            JobUpdate {
                                state: Some("error"),
                                active: Some(false),
                                error: Some("internal error"),
                                phase: Some("error"),
                                ..Default::default()
                            },
                        );
                    }
                }
                Err(_) => {
                    log::write_crash_report("clip_worker", "clip worker panicked", false);
                    file_util::set_upload_state(
                        &inner.id,
                        JobUpdate {
                            state: Some("error"),
                            active: Some(false),
                            error: Some("internal error"),
                            phase: Some("error"),
                            ..Default::default()
                        },
                    );
                }
            }
        });
        true
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let should_finish = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            !st.started
        };
        if should_finish {
            finish_inner(&self.inner);
        }
    }
}

fn finish_inner(inner: &Arc<ReservationInner>) {
    {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.finished {
            return;
        }
        st.finished = true;
    }
    if inner.cancel.load(Ordering::Relaxed) {
        file_util::set_upload_state(
            &inner.id,
            JobUpdate {
                state: Some("error"),
                active: Some(false),
                error: Some("Cancelled"),
                phase: Some("cancelled"),
                percent: Some(0),
                ..Default::default()
            },
        );
    }
    {
        let mut us = state().upload_state.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = file_util::now_unix_ms();
        let mut finished_copy = None;
        if let Some(rec) = us.jobs.get_mut(&inner.id) {
            let was_active = rec.active;
            rec.active = false;
            if rec.state == "preparing" || rec.state == "cancelling" {
                rec.state = if rec.cancel_requested { "error".into() } else { "idle".into() };
                if rec.cancel_requested && rec.error.is_empty() {
                    rec.error = "Cancelled".into();
                    rec.phase = "cancelled".into();
                }
            } else if was_active
                && matches!(
                    rec.state.as_str(),
                    "compressing" | "uploading" | "trimming" | "exporting"
                )
            {
                // worker exited or panicked without transitioning out of an in-progress state
                rec.state = "error".into();
                if rec.error.is_empty() {
                    rec.error = if rec.cancel_requested {
                        "Cancelled".into()
                    } else {
                        "internal error".into()
                    };
                }
                rec.phase = if rec.cancel_requested {
                    "cancelled".into()
                } else {
                    "error".into()
                };
            }
            rec.updated_at = now_ms;
            finished_copy = Some(rec.clone());
        }
        let chosen = us
            .jobs
            .values()
            .filter(|j| j.active)
            .max_by_key(|j| j.updated_at)
            .cloned();
        if let Some(active_job) = chosen {
            us.upload = active_job;
        } else if let Some(done_job) = finished_copy {
            us.upload = done_job;
        } else if us.upload.request_id == inner.id {
            us.upload.active = false;
            if us.upload.state == "preparing" {
                us.upload.state = "idle".into();
            }
            us.upload.updated_at = now_ms;
        }
    }
    coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .remove(&inner.id);
}

pub fn try_reserve(
    request_id: &str,
    name: &str,
    path: &Path,
    kind: &str,
    destination: Option<&Path>,
    editor_view: Option<&str>,
) -> Result<Reservation, String> {
    try_reserve_inner(request_id, name, path, kind, destination, editor_view, false)
}

pub fn try_reserve_for_batch(
    request_id: &str,
    name: &str,
    path: &Path,
    kind: &str,
) -> Result<Reservation, String> {
    try_reserve_inner(request_id, name, path, kind, None, None, true)
}

fn try_reserve_inner(
    request_id: &str,
    name: &str,
    path: &Path,
    kind: &str,
    destination: Option<&Path>,
    editor_view: Option<&str>,
    allow_queued: bool,
) -> Result<Reservation, String> {
    let mut paths = vec![norm_key(path)];
    if let Some(d) = destination {
        paths.push(norm_key(d));
    }
    let mut g = coord().state.lock().unwrap_or_else(|e| e.into_inner());
    if kind.starts_with("compress")
        && paths
            .iter()
            .any(|p| g.editors.values().any(|e| e.paths.contains(p)))
    {
        return Err(locales::message("clips.clipOpenCloseBeforeCompressing", &[]));
    }
    if kind == "delete" && g.editors.values().any(|e| e.paths.contains(&paths[0])) {
        return Err(locales::message("clips.clipOpenCloseBeforeDeleting", &[]));
    }
    if kind == "rename"
        && g.editors
            .iter()
            .any(|(k, e)| Some(k.as_str()) != editor_view && e.paths.contains(&paths[0]))
    {
        return Err(locales::message("clips.clipOpenCloseBeforeRenaming", &[]));
    }
    if !allow_queued && paths.iter().any(|p| g.compression_queue.contains(p)) {
        return Err(locales::message("clips.clipHasOperationRunning", &[]));
    }
    if paths.iter().any(|p| g.changing.contains(p)) {
        return Err(locales::message("clips.clipHasOperationRunning", &[]));
    }
    if g.jobs
        .values()
        .any(|j| j.paths.iter().any(|jp| paths.contains(jp)))
    {
        return Err(locales::message("clips.clipHasOperationRunning", &[]));
    }
    let instant = kind == "delete" || kind == "rename" || kind == "delete-upload";
    let running = g.jobs.values().filter(|j| !j.inner.instant).count();
    if !instant && running >= constants::MAX_CONCURRENT_VIDEO_JOBS {
        return Err(locales::message(
            "helper.alreadyRunningCountClipOperations",
            &[("count", running.to_string())],
        ));
    }
    let inner = Arc::new(ReservationInner {
        id: request_id.to_string(),
        instant,
        cancel: Arc::new(AtomicBool::new(false)),
        state: Mutex::new(ResState::default()),
    });
    g.jobs.insert(
        request_id.to_string(),
        JobEntry {
            inner: inner.clone(),
            paths,
        },
    );
    drop(g);
    file_util::set_upload_state(
        request_id,
        JobUpdate {
            state: Some("preparing"),
            active: Some(true),
            clip_name: Some(name),
            kind: Some(kind),
            ..Default::default()
        },
    );
    Ok(Reservation { inner })
}

pub fn has_job(id: &str) -> bool {
    coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .contains_key(id)
}

pub fn cancel_flag(id: &str) -> Option<Arc<AtomicBool>> {
    coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .get(id)
        .map(|j| j.inner.cancel.clone())
}

pub fn is_cancelled(id: &str) -> bool {
    cancel_flag(id).is_some_and(|c| c.load(Ordering::Relaxed))
}

pub fn commit<F>(id: &str, action: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let inner = coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .get(id)
        .map(|j| j.inner.clone())
        .ok_or_else(|| locales::message("helper.clipOperationIsNoLongerReserved", &[]))?;
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if st.finished || st.committed {
        return Err(locales::message("helper.operationAlreadyCompleted", &[]));
    }
    if inner.cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    action()?;
    st.committed = true;
    Ok(())
}

pub fn cancel(id: &str) -> bool {
    let Some(inner) = coord()
        .state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .get(id)
        .map(|j| j.inner.clone())
    else {
        return false;
    };
    let st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if st.finished || st.committed {
        return false;
    }
    inner.cancel.store(true, Ordering::Relaxed);
    drop(st);
    file_util::set_upload_state(
        id,
        JobUpdate {
            state: Some("cancelling"),
            phase: Some("cancelling"),
            cancel_requested: Some(true),
            ..Default::default()
        },
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upload::upload_state;
    use std::sync::Barrier;

    // serialized with upload_state::test_lock because tests share the process-global coordinator and upload_state
    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        upload_state::test_lock()
    }

    #[test]
    fn compress_overwrite_cancels_via_cancel_active_upload_by_name_and_id() {
        let _g = test_lock();
        let path = PathBuf::from(r"C:\Temp\rk_test_clip_cancel_1.mp4");
        let id = file_util::new_request_id();
        let res = try_reserve(&id, "rk_test_clip_cancel_1.mp4", &path, "compress-overwrite", None, None).unwrap();
        let entered = Arc::new(Barrier::new(2));
        let entered_w = entered.clone();
        let cancel_flag = res.cancel_flag();

        assert!(res.start(
            move || {
                entered_w.wait();
                let deadline = Instant::now() + Duration::from_secs(3);
                while !cancel_flag.load(Ordering::Relaxed) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                cancel_flag.load(Ordering::Relaxed)
            },
            |_| {},
        ));
        entered.wait();

        // cancel by clip name (the exact path /cancel-upload?file=... takes)
        let (ok, _) = upload_state::cancel_active_upload("rk_test_clip_cancel_1.mp4", "");
        assert!(ok, "cancel_active_upload must cancel a compress-overwrite job");

        // wait for worker teardown
        let deadline = Instant::now() + Duration::from_secs(3);
        while has_job(&id) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!has_job(&id), "job must leave coordinator after cancel");

        let snap = upload_state::get_upload_status_snapshot();
        assert_eq!(snap.get("active").and_then(serde_json::Value::as_bool), Some(false));
        assert_eq!(snap.get("activeJobs").and_then(serde_json::Value::as_u64), Some(0));

        // immediately starting a new job on the same clip must succeed
        let id2 = file_util::new_request_id();
        let res2 = try_reserve(&id2, "rk_test_clip_cancel_1.mp4", &path, "compress-overwrite", None, None).unwrap();
        let (ok2, _) = upload_state::cancel_active_upload("", &id2);
        assert!(ok2, "cancel by requestId during preparing must succeed");
        assert!(!res2.start(|| {}, |_| {}), "start after cancel must return false");
        drop(res2);
        assert!(!has_job(&id2));
        let snap2 = upload_state::get_upload_status_snapshot();
        assert_eq!(snap2.get("active").and_then(serde_json::Value::as_bool), Some(false));
    }

    #[test]
    fn late_progress_cannot_overwrite_cancelling_state() {
        let _g = test_lock();
        let path = PathBuf::from(r"C:\Temp\rk_test_clip_cancel_2.mp4");
        let id = file_util::new_request_id();
        let res = try_reserve(&id, "rk_test_clip_cancel_2.mp4", &path, "compress-overwrite", None, None).unwrap();
        assert!(cancel(&id));
        file_util::set_upload_state(
            &id,
            JobUpdate {
                state: Some("compressing"),
                phase: Some("compressing"),
                percent: Some(42),
                ..Default::default()
            },
        );
        {
            let us = state().upload_state.lock().unwrap();
            let rec = us.jobs.get(&id).unwrap();
            assert_eq!(rec.state, "cancelling");
            assert_eq!(rec.phase, "cancelling");
        }
        drop(res);
        let snap = upload_state::get_upload_status_snapshot();
        assert_eq!(snap.get("active").and_then(serde_json::Value::as_bool), Some(false));
    }

    #[test]
    fn upload_and_compress_share_one_coordinator_lock() {
        let _g = test_lock();
        let path = PathBuf::from(r"C:\Temp\rk_test_clip_shared_lock.mp4");
        let id1 = file_util::new_request_id();
        let _r1 = try_reserve(&id1, "rk_test_clip_shared_lock.mp4", &path, "compress-overwrite", None, None).unwrap();

        let id2 = file_util::new_request_id();
        let conflict = upload_state::try_reserve_job(&id2, "rk_test_clip_shared_lock.mp4", &path, "upload");
        assert!(conflict.is_err(), "upload must conflict with active compress-overwrite on same clip");
    }

    #[test]
    fn rapid_start_cancel_panic_storm_leaves_no_stuck_jobs() {
        let _g = test_lock();
        for i in 0..25 {
            let name = format!("rk_storm_{i}.mp4");
            let path = PathBuf::from(format!(r"C:\Temp\{name}"));
            let id = file_util::new_request_id();
            let res = try_reserve(&id, &name, &path, "compress-overwrite", None, None).unwrap();
            let cf = res.cancel_flag();
            if i % 3 == 0 {
                // cancel before start
                assert!(upload_state::cancel_active_upload(&name, "").0);
                assert!(!res.start(|| {}, |_| {}));
                drop(res);
            } else if i % 3 == 1 {
                // panic inside worker
                assert!(res.start(|| -> () { panic!("simulated worker panic") }, |_| {}));
            } else {
                // cancel mid-flight
                let started = res.start(
                    move || {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !cf.load(Ordering::Relaxed) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    },
                    |_| {},
                );
                assert!(started);
                let _ = upload_state::cancel_active_upload(&name, &id);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while has_job(&id) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!has_job(&id), "iteration {i} left job stuck in coordinator");
        }
        let snap = upload_state::get_upload_status_snapshot();
        assert_eq!(snap.get("activeJobs").and_then(serde_json::Value::as_u64), Some(0));
        assert_eq!(snap.get("active").and_then(serde_json::Value::as_bool), Some(false));
    }

    #[test]
    fn change_source_if_idle_skips_open_editor_and_secondary_paths_block_conflicts() {
        let _g = test_lock();
        let primary = PathBuf::from(r"C:\Temp\rk_test_primary.mp4");
        let secondary = PathBuf::from(r"C:\Temp\rk_test_secondary.mp4");
        register_editor("test-view", "sess-1");
        update_editor("test-view", "sess-1", 1, Some(std::slice::from_ref(&primary))).unwrap();

        let mut ran = false;
        let ok = change_source_if_idle(&primary, || {
            ran = true;
            Ok(())
        })
        .unwrap();
        assert!(!ok && !ran, "must skip clip open in editor");

        update_editor("test-view", "sess-1", 2, None).unwrap();
        let ok2 = change_source_if_idle(&primary, || {
            ran = true;
            Ok(())
        })
        .unwrap();
        assert!(ok2 && ran, "must run once editor closes clip");

        let id1 = file_util::new_request_id();
        let res = try_reserve(&id1, "rk_test_primary.mp4", &primary, "trim", None, None).unwrap();
        res.add_paths(std::slice::from_ref(&secondary)).unwrap();
        let id2 = file_util::new_request_id();
        assert!(
            try_reserve(&id2, "rk_test_secondary.mp4", &secondary, "delete", None, None).is_err(),
            "secondary render path must block concurrent delete"
        );
        drop(res);
        assert!(try_reserve(&id2, "rk_test_secondary.mp4", &secondary, "delete", None, None).is_ok());
    }
}
