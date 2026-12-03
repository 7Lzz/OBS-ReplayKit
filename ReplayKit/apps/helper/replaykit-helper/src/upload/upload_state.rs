// upload job status tracking, cancellation, job reservations and stale temp cleanup
use crate::editor::job_coordinator;
use crate::locales;
use crate::state::{UploadJobRecord, constants, state};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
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
    // once cancellation is requested, ignore late non-terminal progress updates that would flip state back from "cancelling"
    let cancelling = target.cancel_requested && patch.cancel_requested != Some(false);
    let finishing = patch.active == Some(false)
        || matches!(patch.state, Some("error" | "idle" | "done"));
    if let Some(v) = patch.state
        && (!cancelling || finishing || v == "cancelling") {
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
    if let Some(v) = patch.phase
        && (!cancelling || finishing || v == "cancelling" || v == "cancelled") {
            target.phase = v.to_string();
        }
    if let Some(v) = patch.percent
        && (!cancelling || finishing) {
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
    drop(data);
    crate::http::events::emit("jobs");
}

pub fn get_upload_status_snapshot() -> Value {
    let data = state().upload_state.lock().unwrap();
    let mut jobs_list: Vec<&UploadJobRecord> = data.jobs.values().collect();
    jobs_list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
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

// per-job reservations backed by the single job_coordinator so uploads, compressions, trims, renames and deletes share one concurrency cap, one path lock table, and one cancel path
pub struct JobReservation {
    res: job_coordinator::Reservation,
}

impl JobReservation {
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.res.cancel_flag()
    }

    pub fn is_cancelled(&self) -> bool {
        self.res.is_cancelled()
    }

    pub fn request_id(&self) -> &str {
        self.res.id()
    }

    // hands the reservation to a spawned background task whose Drop finishes the job
    pub fn into_async_guard(self) -> AsyncJobGuard {
        AsyncJobGuard { res: self.res }
    }
}

pub struct AsyncJobGuard {
    res: job_coordinator::Reservation,
}

impl AsyncJobGuard {
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.res.cancel_flag()
    }

    pub fn is_cancelled(&self) -> bool {
        self.res.is_cancelled()
    }

    pub fn commit<F: FnOnce()>(&self, action: F) -> bool {
        job_coordinator::commit(self.res.id(), || {
            action();
            Ok(())
        })
        .is_ok()
    }
}

pub fn try_reserve_job(
    request_id: &str,
    clip_name: &str,
    path: &Path,
    kind: &str,
) -> Result<JobReservation, String> {
    let res = job_coordinator::try_reserve(request_id, clip_name, path, kind, None, None)?;
    Ok(JobReservation { res })
}

pub fn cancel_job(request_id: &str) -> bool {
    if request_id.trim().is_empty() {
        return false;
    }
    job_coordinator::cancel(request_id)
}

pub fn is_cancel_requested(request_id: &str) -> bool {
    if job_coordinator::is_cancelled(request_id) {
        return true;
    }
    let data = state().upload_state.lock().unwrap();
    data.jobs
        .get(request_id)
        .map(|j| j.cancel_requested)
        .unwrap_or(data.upload.cancel_requested)
}

pub fn cancel_active_upload(clip_name: &str, request_id: &str) -> (bool, String) {
    let req_trim = request_id.trim();
    let clip_trim = clip_name.trim();
    let target_id = if !req_trim.is_empty() {
        Some(req_trim.to_string())
    } else {
        // snapshot candidates before touching job_coordinator so the two locks are never nested
        let (candidates, fallback) = {
            let data = state().upload_state.lock().unwrap();
            let list: Vec<(String, i64)> = if !clip_trim.is_empty() {
                data.jobs
                    .values()
                    .filter(|j| j.active && j.clip_name.eq_ignore_ascii_case(clip_trim))
                    .map(|j| (j.request_id.clone(), j.updated_at))
                    .collect()
            } else {
                data.jobs
                    .values()
                    .filter(|j| j.active)
                    .map(|j| (j.request_id.clone(), j.updated_at))
                    .collect()
            };
            let fb = if clip_trim.is_empty() && data.upload.active {
                Some(data.upload.request_id.clone())
            } else {
                None
            };
            (list, fb)
        };
        candidates
            .into_iter()
            .max_by_key(|(id, updated_at)| (job_coordinator::has_job(id), *updated_at))
            .map(|(id, _)| id)
            .or(fallback)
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

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static L: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    L.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
