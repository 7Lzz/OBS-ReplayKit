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
    paths: Vec<String>,
    instant: bool,
    cancel: Arc<AtomicBool>,
    state: Mutex<ResState>,
}

#[derive(Default)]
struct ResState {
    started: bool,
    finished: bool,
    committed: bool,
}

#[derive(Default)]
struct CoordinatorState {
    jobs: HashMap<String, Arc<ReservationInner>>,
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
        let mut g = coord().state.lock().unwrap();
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
    let mut g = coord().state.lock().unwrap();
    while g.changing.contains(&key) {
        g = coord().cv.wait(g).unwrap();
    }
    *g.readers.entry(key.clone()).or_insert(0) += 1;
    SourceReader { key: Some(key) }
}

struct ChangeGuard<'a> {
    guard: std::sync::MutexGuard<'a, CoordinatorState>,
    key: String,
}

impl Drop for ChangeGuard<'_> {
    fn drop(&mut self) {
        self.guard.changing.remove(&self.key);
        coord().cv.notify_all();
    }
}

pub fn change_source<F>(path: &Path, change: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let key = norm_key(path);
    let mut g = coord().state.lock().unwrap();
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
        let (next, _) = coord().cv.wait_timeout(g, rem).unwrap();
        g = next;
    }
    let _guard = ChangeGuard { guard: g, key };
    change()
}

pub fn register_editor(view: &str, id: &str) {
    let mut g = coord().state.lock().unwrap();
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
    let mut g = coord().state.lock().unwrap();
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
    let g = coord().state.lock().unwrap();
    g.editors.values().any(|e| e.paths.contains(&key))
}

pub fn has_open_editor() -> bool {
    let g = coord().state.lock().unwrap();
    g.editors.values().any(|e| !e.paths.is_empty())
}

pub fn remove_unused_import<F: FnOnce() -> bool>(remove: F) -> bool {
    let g = coord().state.lock().unwrap();
    if g.editors.values().any(|e| !e.paths.is_empty()) {
        return false;
    }
    remove()
}

pub fn rename_editor_source(from: &Path, to: &Path, view: Option<&str>) {
    let Some(view) = view else { return };
    let from_k = norm_key(from);
    let to_k = norm_key(to);
    let mut g = coord().state.lock().unwrap();
    if let Some(ed) = g.editors.get_mut(view)
        && ed.paths.remove(&from_k)
    {
        ed.paths.insert(to_k);
    }
}

pub fn queue_compression(paths: &[PathBuf]) -> Result<(), String> {
    let keys: Vec<String> = paths.iter().map(|p| norm_key(p)).collect();
    let mut g = coord().state.lock().unwrap();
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
    coord().state.lock().unwrap().compression_queue.clear();
}

pub fn try_move(from: &Path, to: &Path) -> Result<bool, String> {
    let from_full = file_util::full_path(from);
    let to_full = file_util::full_path(to);
    let from_k = norm_key(&from_full);
    let to_k = norm_key(&to_full);
    let g = coord().state.lock().unwrap();
    if g.compression_queue.contains(&from_k)
        || g.editors.values().any(|e| e.paths.contains(&from_k))
        || g.jobs
            .values()
            .any(|j| j.paths.iter().any(|p| p == &from_k || p == &to_k))
    {
        return Ok(false);
    }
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

    pub fn start<T, W, C>(&self, work: W, complete: C)
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        C: FnOnce(T) + Send + 'static,
    {
        let inner = self.inner.clone();
        {
            let mut st = inner.state.lock().unwrap();
            if st.started || st.finished || inner.cancel.load(Ordering::Relaxed) {
                return;
            }
            st.started = true;
        }
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            match res {
                Ok(val) => {
                    let comp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| complete(val)));
                    if let Err(_) = comp {
                        log::write_crash_report("clip_completion", "clip completion panicked", false);
                        file_util::set_upload_state(
                            &inner.id,
                            JobUpdate {
                                state: Some("error"),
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
                            error: Some("internal error"),
                            phase: Some("error"),
                            ..Default::default()
                        },
                    );
                }
            }
            finish_inner(&inner);
        });
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let should_finish = {
            let st = self.inner.state.lock().unwrap();
            !st.started
        };
        if should_finish {
            finish_inner(&self.inner);
        }
    }
}

fn finish_inner(inner: &Arc<ReservationInner>) {
    {
        let mut st = inner.state.lock().unwrap();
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
                error: Some("Cancelled"),
                phase: Some("cancelled"),
                percent: Some(0),
                ..Default::default()
            },
        );
    }
    {
        let mut us = state().upload_state.lock().unwrap();
        if let Some(rec) = us.jobs.get_mut(&inner.id) {
            rec.active = false;
            if rec.state == "preparing" {
                rec.state = "idle".into();
            }
            rec.updated_at = file_util::now_unix_ms();
        }
    }
    coord().state.lock().unwrap().jobs.remove(&inner.id);
}

pub fn try_reserve(
    request_id: &str,
    name: &str,
    path: &Path,
    kind: &str,
    destination: Option<&Path>,
    editor_view: Option<&str>,
) -> Result<Reservation, String> {
    let mut paths = vec![norm_key(path)];
    if let Some(d) = destination {
        paths.push(norm_key(d));
    }
    let mut g = coord().state.lock().unwrap();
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
    if g.jobs
        .values()
        .any(|j| j.paths.iter().any(|jp| paths.contains(jp)))
    {
        return Err(locales::message("clips.clipHasOperationRunning", &[]));
    }
    let instant = kind == "delete" || kind == "rename";
    let running = g.jobs.values().filter(|j| !j.instant).count();
    if !instant && running >= constants::MAX_CONCURRENT_VIDEO_JOBS {
        return Err(locales::message(
            "helper.alreadyRunningCountClipOperations",
            &[("count", running.to_string())],
        ));
    }
    let inner = Arc::new(ReservationInner {
        id: request_id.to_string(),
        paths,
        instant,
        cancel: Arc::new(AtomicBool::new(false)),
        state: Mutex::new(ResState::default()),
    });
    g.jobs.insert(request_id.to_string(), inner.clone());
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

pub fn cancel_flag(id: &str) -> Option<Arc<AtomicBool>> {
    coord()
        .state
        .lock()
        .unwrap()
        .jobs
        .get(id)
        .map(|j| j.cancel.clone())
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
        .unwrap()
        .jobs
        .get(id)
        .cloned()
        .ok_or_else(|| locales::message("helper.clipOperationIsNoLongerReserved", &[]))?;
    let mut st = inner.state.lock().unwrap();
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
    let Some(inner) = coord().state.lock().unwrap().jobs.get(id).cloned() else {
        return false;
    };
    let st = inner.state.lock().unwrap();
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
