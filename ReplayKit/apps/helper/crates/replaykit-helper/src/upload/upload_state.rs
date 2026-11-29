// upload job status tracking, cancellation, job reservations and stale temp cleanup
use crate::locales;
use crate::state::{UploadJobRecord, constants, state};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn copy_upload_job_for_json(job: &UploadJobRecord) -> Value {
    json!({
        "state": job.state,
        "active": job.active,
        "clipName": job.clip_name,
        "startedAt": job.started_at,
        "updatedAt": job.updated_at,
        "url": job.url,
        "error": job.error,
        "message": job.message,
        "phase": job.phase,
        "percent": job.percent,
        "requestId": job.request_id,
        "kind": job.kind,
    })
}

#[derive(Default)]
pub struct UploadStatePatch<'a> {
    pub request_id: Option<&'a str>,
    pub state: Option<&'a str>,
    pub active: Option<bool>,
    pub clip_name: Option<&'a str>,
    pub started_at: Option<i64>,
    pub url: Option<&'a str>,
    pub error: Option<&'a str>,
    pub message: Option<&'a str>,
    pub phase: Option<&'a str>,
    pub percent: Option<i32>,
    pub kind: Option<&'a str>,
    pub cancel_requested: Option<bool>,
}

fn apply_fields(target: &mut UploadJobRecord, patch: &UploadStatePatch<'_>) {
    if let Some(v) = patch.state {
        target.state = v.to_string();
    }
    if let Some(v) = patch.active {
        target.active = v;
    }
    if let Some(v) = patch.clip_name {
        target.clip_name = v.to_string();
    }
    if let Some(v) = patch.started_at {
        target.started_at = v;
    }
    if let Some(v) = patch.url {
        target.url = v.to_string();
    }
    if let Some(v) = patch.error {
        target.error = v.to_string();
    }
    if let Some(v) = patch.message {
        target.message = v.to_string();
    }
    if let Some(v) = patch.phase {
        target.phase = v.to_string();
    }
    if let Some(v) = patch.percent {
        target.percent = v;
    }
    if let Some(v) = patch.kind {
        target.kind = v.to_string();
    }
    if let Some(v) = patch.cancel_requested {
        target.cancel_requested = v;
    }
}

pub fn set_upload_state(patch: UploadStatePatch<'_>) {
    let mut data = state().upload_state.lock().unwrap();
    let now_ms = Utc::now().timestamp_millis();
    let effective_id = match patch.request_id {
        Some(id) if !id.trim().is_empty() => id.to_string(),
        _ => data.upload.request_id.clone(),
    };

    let updated_record = if !effective_id.trim().is_empty() {
        let entry = data.jobs.entry(effective_id.clone()).or_insert_with(|| UploadJobRecord {
            request_id: effective_id.clone(),
            ..Default::default()
        });
        apply_fields(entry, &patch);
        entry.request_id = effective_id.clone();
        if entry.started_at == 0 {
            entry.started_at = now_ms;
        }
        entry.updated_at = now_ms;
        entry.clone()
    } else {
        apply_fields(&mut data.upload, &patch);
        data.upload.updated_at = now_ms;
        data.upload.clone()
    };

    let cutoff = now_ms - (10 * 60 * 1000);
    data.jobs
        .retain(|_, job| job.active || job.updated_at == 0 || job.updated_at >= cutoff);

    let chosen = data
        .jobs
        .values()
        .filter(|j| j.active)
        .max_by_key(|j| j.updated_at)
        .cloned();
    data.upload = match chosen {
        Some(active_job) => active_job,
        None => updated_record,
    };
}

pub fn get_upload_status_snapshot() -> Value {
    let data = state().upload_state.lock().unwrap();
    let mut jobs_list: Vec<&UploadJobRecord> = data.jobs.values().collect();
    jobs_list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let active_count = jobs_list.iter().filter(|j| j.active).count();
    let jobs_json: Vec<Value> = jobs_list.into_iter().map(copy_upload_job_for_json).collect();

    let mut current = copy_upload_job_for_json(&data.upload);
    if let Some(obj) = current.as_object_mut() {
        obj.insert("jobs".into(), Value::Array(jobs_json));
        obj.insert("activeJobs".into(), json!(active_count));
        obj.insert("maxConcurrentJobs".into(), json!(constants::MAX_CONCURRENT_VIDEO_JOBS));
    }
    current
}

// per-job reservation tracking for uploads, compress-uploads and delete-uploads
struct ActiveJobEntry {
    paths: Vec<String>,
    instant: bool,
    cancel: Arc<AtomicBool>,
    committed: bool,
}

fn active_jobs() -> &'static Mutex<HashMap<String, ActiveJobEntry>> {
    static JOBS: OnceLock<Mutex<HashMap<String, ActiveJobEntry>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub struct JobReservation {
    request_id: String,
    cancel: Arc<AtomicBool>,
    handed_off: bool,
}

impl JobReservation {
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    // marks the reservation as owned by a spawned background task which will call finish_job on completion
    pub fn into_async_guard(mut self) -> AsyncJobGuard {
        self.handed_off = true;
        AsyncJobGuard {
            request_id: self.request_id.clone(),
            cancel: Arc::clone(&self.cancel),
        }
    }
}

impl Drop for JobReservation {
    fn drop(&mut self) {
        if !self.handed_off {
            finish_job(&self.request_id, &self.cancel);
        }
    }
}

pub struct AsyncJobGuard {
    request_id: String,
    cancel: Arc<AtomicBool>,
}

impl AsyncJobGuard {
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn commit<F: FnOnce()>(&self, action: F) -> bool {
        let mut jobs = active_jobs().lock().unwrap();
        let Some(entry) = jobs.get_mut(&self.request_id) else {
            return false;
        };
        if entry.committed || entry.cancel.load(Ordering::Relaxed) {
            return false;
        }
        action();
        entry.committed = true;
        true
    }
}

impl Drop for AsyncJobGuard {
    fn drop(&mut self) {
        finish_job(&self.request_id, &self.cancel);
    }
}

fn finish_job(request_id: &str, cancel: &Arc<AtomicBool>) {
    if cancel.load(Ordering::Relaxed) {
        set_upload_state(UploadStatePatch {
            request_id: Some(request_id),
            state: Some("error"),
            error: Some("Cancelled"),
            phase: Some("cancelled"),
            percent: Some(0),
            ..Default::default()
        });
    }
    {
        let mut data = state().upload_state.lock().unwrap();
        if let Some(rec) = data.jobs.get_mut(request_id) {
            rec.active = false;
            if rec.state == "preparing" {
                rec.state = "idle".into();
            }
            rec.updated_at = Utc::now().timestamp_millis();
        }
        if data.upload.request_id == request_id {
            data.upload.active = false;
            if data.upload.state == "preparing" {
                data.upload.state = "idle".into();
            }
            data.upload.updated_at = Utc::now().timestamp_millis();
        }
    }
    active_jobs().lock().unwrap().remove(request_id);
}

pub fn try_reserve_job(
    request_id: &str,
    clip_name: &str,
    path: &Path,
    kind: &str,
) -> Result<JobReservation, String> {
    let norm = path.to_string_lossy().to_ascii_lowercase();
    let instant = kind == "delete" || kind == "rename";
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut jobs = active_jobs().lock().unwrap();
        if jobs.values().any(|j| j.paths.iter().any(|p| p == &norm)) {
            return Err(locales::message("clips.clipHasOperationRunning", &[]));
        }
        let running = jobs.values().filter(|j| !j.instant).count();
        if !instant && running >= constants::MAX_CONCURRENT_VIDEO_JOBS {
            return Err(locales::message(
                "helper.alreadyRunningCountClipOperations",
                &[("count", running.to_string())],
            ));
        }
        jobs.insert(
            request_id.to_string(),
            ActiveJobEntry {
                paths: vec![norm],
                instant,
                cancel: Arc::clone(&cancel),
                committed: false,
            },
        );
    }
    set_upload_state(UploadStatePatch {
        request_id: Some(request_id),
        state: Some("preparing"),
        active: Some(true),
        clip_name: Some(clip_name),
        kind: Some(kind),
        ..Default::default()
    });
    Ok(JobReservation {
        request_id: request_id.to_string(),
        cancel,
        handed_off: false,
    })
}

pub fn cancel_job(request_id: &str) -> bool {
    let mut jobs = active_jobs().lock().unwrap();
    let Some(entry) = jobs.get_mut(request_id) else {
        return false;
    };
    if entry.committed {
        return false;
    }
    entry.cancel.store(true, Ordering::Relaxed);
    drop(jobs);
    set_upload_state(UploadStatePatch {
        request_id: Some(request_id),
        state: Some("cancelling"),
        phase: Some("cancelling"),
        cancel_requested: Some(true),
        ..Default::default()
    });
    true
}

pub fn is_cancel_requested(request_id: &str) -> bool {
    let data = state().upload_state.lock().unwrap();
    data.jobs
        .get(request_id)
        .map(|j| j.cancel_requested)
        .unwrap_or(data.upload.cancel_requested)
}

pub fn cancel_active_upload(clip_name: &str, request_id: &str) -> (bool, String) {
    let target_id = {
        let data = state().upload_state.lock().unwrap();
        if !request_id.trim().is_empty() {
            data.jobs.get(request_id).map(|j| j.request_id.clone())
        } else if !clip_name.trim().is_empty() {
            data.jobs
                .values()
                .find(|j| j.active && j.clip_name.eq_ignore_ascii_case(clip_name))
                .map(|j| j.request_id.clone())
        } else if data.upload.active {
            Some(data.upload.request_id.clone())
        } else {
            None
        }
    };

    let Some(id) = target_id else {
        return (
            false,
            locales::message("share.operationHasAlreadyFinishedOrCommitted", &[]),
        );
    };
    if !cancel_job(&id) {
        return (
            false,
            locales::message("share.operationHasAlreadyFinishedOrCommitted", &[]),
        );
    }
    (true, locales::message("share.cancellationRequested", &[]))
}

fn safe_enumerate_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect()
}

pub fn enumerate_stale_temp_files(include_legacy_temp_root: bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let temp_base = std::env::temp_dir().to_string_lossy().to_ascii_lowercase();
    let compress_dir = constants::compress_tmp_dir();
    if compress_dir
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(&temp_base)
        && compress_dir.is_dir()
    {
        found.extend(safe_enumerate_files(&compress_dir));
    }

    let mut sweep_roots = vec![constants::scratch_dir()];
    if include_legacy_temp_root {
        sweep_roots.push(std::env::temp_dir());
    }
    for root in sweep_roots {
        if !root.is_dir() {
            continue;
        }
        for file in safe_enumerate_files(&root) {
            let name = file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.starts_with("streamable_upload_status_")
                || name.starts_with("replaykit_compress_")
                || name.starts_with("replaykit_trim_")
            {
                found.push(file);
            }
        }
    }

    let scratch = constants::scratch_dir();
    if scratch.is_dir() {
        let now = SystemTime::now();
        for file in safe_enumerate_files(&scratch) {
            let name = file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.ends_with(".tmp") {
                found.push(file);
            } else if name.starts_with("streamable_")
                && name.ends_with(".cookies.txt")
                && let Ok(meta) = fs::metadata(&file)
                && let Ok(mtime) = meta.modified()
                && now.duration_since(mtime).unwrap_or_default() > Duration::from_secs(3600)
            {
                found.push(file);
            }
        }
    }

    let mut seen = HashSet::new();
    found
        .into_iter()
        .filter(|p| seen.insert(p.to_string_lossy().to_ascii_lowercase()))
        .collect()
}

pub fn clear_stale_compressed_temp_files() {
    for file in enumerate_stale_temp_files(true) {
        let _ = fs::remove_file(&file);
    }
}
