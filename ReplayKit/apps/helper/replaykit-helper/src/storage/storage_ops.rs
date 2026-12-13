// the numbers and actions behind the storage card of the clean layout: what the clips take, what is only temporary, the limit that was set, and the two ways to get space back (compressing the biggest clips, deleting the oldest ones after a review)
use crate::config;
use crate::done_popups;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::state::{constants, state};
use crate::storage::compress_overwrite;
use crate::storage::compression::{self, CompressMarker};
use crate::storage::compression_history;
use crate::storage::file_util::{self, ClipPath};
use crate::win32;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::PCWSTR;

pub const LOW_SPACE_BYTES: i64 = 5 * 1024 * 1024 * 1024;
const BYTES_PER_GB: i64 = 1024 * 1024 * 1024;
const MIN_LEFTOVER_AGE_SECS: u64 = 600;
const MIN_COMPRESS_BYTES: i64 = 50 * 1024 * 1024;
const OFFERED_CLIPS: usize = 10;
const MAX_BATCH_CLIPS: usize = 50;

#[derive(Default)]
struct SizeCache {
    at: Option<Instant>,
    temp_bytes: i64,
    thumb_bytes: i64,
}

fn size_cache() -> &'static Mutex<SizeCache> {
    static C: OnceLock<Mutex<SizeCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(SizeCache::default()))
}

// 1024-based explorer formatting: "352 MB", "99.7 GB", "1.25 TB"
pub fn format_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return String::new();
    }
    let mut v = bytes as f64;
    if v < 1024.0 {
        return format!("{bytes} B");
    }
    v /= 1024.0;
    if v < 1024.0 {
        return format!("{} KB", v.round() as i64);
    }
    v /= 1024.0;
    if v < 1024.0 {
        return if v >= 100.0 {
            format!("{} MB", v.round() as i64)
        } else {
            format!("{} MB", file_util::fmt_num(v, 1))
        };
    }
    v /= 1024.0;
    if v < 1024.0 {
        return format!("{} GB", file_util::fmt_num(v, 1));
    }
    v /= 1024.0;
    format!("{} TB", file_util::fmt_num(v, 2))
}

fn disk_space_for(path: &Path) -> Option<(i64, i64, String)> {
    let full = file_util::full_path(path);
    let root = file_util::path_root(&full);
    if root.is_empty() {
        return None;
    }
    let query_root = if root.ends_with('\\') {
        root.clone()
    } else {
        format!("{root}\\")
    };
    let w = win32::to_wide(&query_root);
    let mut free_avail = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(w.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total),
            Some(&mut total_free),
        )
        .ok()?;
    }
    let drive = root.trim_end_matches('\\').to_string();
    Some((
        free_avail.min(i64::MAX as u64) as i64,
        total.min(i64::MAX as u64) as i64,
        drive,
    ))
}

fn leftover_files() -> Vec<PathBuf> {
    let now = SystemTime::now();
    file_util::enumerate_stale_temp_files()
        .into_iter()
        .filter(|p| {
            fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age.as_secs() >= MIN_LEFTOVER_AGE_SECS)
        })
        .collect()
}

fn size_of_files(files: &[PathBuf]) -> i64 {
    files
        .iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len() as i64))
        .sum()
}

fn size_of_folder(dir: &Path) -> i64 {
    fn walk(d: &Path) -> i64 {
        let Ok(entries) = fs::read_dir(d) else { return 0 };
        let mut total = 0i64;
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                total += walk(&p);
            } else if let Ok(m) = e.metadata() {
                total += m.len() as i64;
            }
        }
        total
    }
    if dir.is_dir() { walk(dir) } else { 0 }
}

fn refresh_folder_sizes(fresh: bool) -> (i64, i64) {
    if !fresh {
        let g = size_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = g.at
            && at.elapsed() < Duration::from_secs(60)
        {
            return (g.temp_bytes, g.thumb_bytes);
        }
    }
    let temp_bytes = size_of_files(&leftover_files()) + file_util::clip_cache_total_bytes();
    let thumb_bytes = size_of_folder(&constants::thumb_dir());
    let mut g = size_cache().lock().unwrap_or_else(|e| e.into_inner());
    g.temp_bytes = temp_bytes;
    g.thumb_bytes = thumb_bytes;
    g.at = Some(Instant::now());
    (temp_bytes, thumb_bytes)
}

fn has_active_job() -> bool {
    file_util::active_upload_jobs_count() > 0
}

pub fn get_summary_payload(fresh: bool) -> Value {
    let clips = file_util::list_library_clips(None);
    let clip_bytes: i64 = clips
        .iter()
        .map(|c| c.get("size").and_then(Value::as_i64).unwrap_or(0))
        .sum();
    let (temp_bytes, thumb_bytes) = refresh_folder_sizes(fresh);

    let root = config::get_clip_dir();
    let (free_bytes, total_bytes, drive) = disk_space_for(&root).unwrap_or((-1, -1, String::new()));

    let compress = compress_snapshot();
    let limit_gb = file_util::setting_storage_limit_gb();
    let limit_bytes = limit_gb * BYTES_PER_GB;
    let over_bytes = if limit_bytes > 0 && clip_bytes > limit_bytes {
        clip_bytes - limit_bytes
    } else {
        0
    };
    let low = (0..LOW_SPACE_BYTES).contains(&free_bytes);
    let fraction = if limit_bytes > 0 {
        clip_bytes as f64 / limit_bytes as f64
    } else if total_bytes > 0 {
        clip_bytes as f64 / total_bytes as f64
    } else {
        0.0
    }
    .clamp(0.0, 1.0);

    let running = compress.get("running").and_then(Value::as_bool).unwrap_or(false);
    let total = compress.get("total").and_then(Value::as_i64).unwrap_or(0);
    let done = compress.get("done").and_then(Value::as_i64).unwrap_or(0);
    let failed = compress.get("failed").and_then(Value::as_i64).unwrap_or(0);
    let compress_text = if running {
        format!("{}/{total}", total.min(done + failed + 1))
    } else {
        String::new()
    };

    json!({
        "ok": true,
        "clipCount": clips.len(),
        "clipBytes": clip_bytes,
        "tempBytes": temp_bytes,
        "thumbBytes": thumb_bytes,
        "freeBytes": free_bytes,
        "totalBytes": total_bytes,
        "drive": drive,
        "clipDirExists": root.is_dir(),
        "limitGb": limit_gb,
        "limitBytes": limit_bytes,
        "overBytes": over_bytes,
        "state": if over_bytes > 0 { "over" } else if low { "low" } else { "ok" },
        "fraction": fraction,
        "usedText": format_bytes(clip_bytes),
        "limitText": if limit_bytes > 0 {
            locales::message("storage.ofSize", &[("size", format_bytes(limit_bytes))])
        } else {
            locales::message("storage.noLimit", &[])
        },
        "freeText": format_bytes(free_bytes),
        "tempText": format_bytes(temp_bytes),
        "thumbText": format_bytes(thumb_bytes),
        "overText": format_bytes(over_bytes),
        "busy": has_active_job(),
        "skipFavorites": file_util::setting_compress_skip_favorites(),
        "compressing": running,
        "compressPercent": compress.get("percent").and_then(Value::as_i64).unwrap_or(0),
        "compressText": compress_text,
    })
}

pub fn clear_temp() -> Value {
    let (mut freed, mut removed) = file_util::clip_cache_clear();
    if !has_active_job() {
        for file in leftover_files() {
            if let Ok(meta) = fs::metadata(&file)
                && fs::remove_file(&file).is_ok()
            {
                freed += meta.len() as i64;
                removed += 1;
            }
        }
    }
    let _ = refresh_folder_sizes(true);
    json!({
        "ok": true,
        "removed": removed,
        "freedBytes": freed,
        "freedText": format_bytes(freed),
    })
}

#[derive(Clone)]
struct SelectedClip {
    path: ClipPath,
    size: u64,
    write_ft: u64,
    version: String,
}

fn select_clip(name: &str, folder: &Path, size: u64) -> Result<SelectedClip, String> {
    let selected = file_util::resolve_safe_clip_path(name, Some(folder))
        .ok_or_else(|| locales::message("storage.theSelectedClipIsNoLonger", &[]))?;
    let meta = fs::metadata(&selected.full)
        .map_err(|_| locales::message("common.theSelectedClipChangedReviewThe", &[]))?;
    if !selected.full.is_file() || meta.len() != size {
        return Err(locales::message("common.theSelectedClipChangedReviewThe", &[]));
    }
    let version = file_util::file_version(&selected.full)
        .ok_or_else(|| locales::message("common.theSelectedClipChangedReviewThe", &[]))?;
    Ok(SelectedClip {
        path: selected,
        size,
        write_ft: meta.last_write_time(),
        version,
    })
}

struct TrimPlan {
    victims: Vec<SelectedClip>,
    bytes: i64,
    over: i64,
    insufficient: bool,
    token: String,
    folder: PathBuf,
}

fn build_trim_plan() -> Result<TrimPlan, String> {
    let folder = file_util::full_path(&config::get_clip_dir());
    let mut plan = TrimPlan {
        victims: Vec::new(),
        bytes: 0,
        over: 0,
        insufficient: false,
        token: String::new(),
        folder: folder.clone(),
    };
    let limit_bytes = file_util::setting_storage_limit_gb() * BYTES_PER_GB;
    if limit_bytes <= 0 {
        return Ok(plan);
    }
    let clips = file_util::list_library_clips(Some(&folder));
    let total: i64 = clips
        .iter()
        .map(|c| c.get("size").and_then(Value::as_i64).unwrap_or(0))
        .sum();
    plan.over = (total - limit_bytes).max(0);
    if plan.over == 0 {
        return Ok(plan);
    }
    let favorites = file_util::favorite_names(&folder);
    let mut candidates: Vec<&Value> = clips
        .iter()
        .filter(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| !n.is_empty() && !favorites.contains(&n.to_ascii_lowercase()))
        })
        .collect();
    candidates.sort_by(|a, b| {
        let ma = a.get("mtime").and_then(Value::as_i64).unwrap_or(0);
        let mb = b.get("mtime").and_then(Value::as_i64).unwrap_or(0);
        ma.cmp(&mb).then_with(|| {
            let na = a.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let nb = b.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            na.cmp(&nb)
        })
    });
    for clip in candidates {
        if plan.bytes >= plan.over {
            break;
        }
        let name = clip.get("name").and_then(Value::as_str).unwrap_or("");
        let size = clip.get("size").and_then(Value::as_i64).unwrap_or(0).max(0) as u64;
        plan.victims.push(select_clip(name, &folder, size)?);
        plan.bytes += size as i64;
    }
    plan.insufficient = plan.bytes < plan.over;
    if !folder
        .to_string_lossy()
        .eq_ignore_ascii_case(&file_util::full_path(&config::get_clip_dir()).to_string_lossy())
    {
        return Err(locales::message("storage.theClipFolderChangedReviewThe", &[]));
    }
    let mut text = format!("{}|{limit_bytes}\n", folder.to_string_lossy().to_uppercase());
    let versions: Vec<&str> = plan.victims.iter().map(|v| v.version.as_str()).collect();
    text.push_str(&versions.join("\n"));
    plan.token = file_util::sha256_hex(text.as_bytes());
    Ok(plan)
}

pub fn get_trim_plan_payload() -> Result<Value, String> {
    let plan = build_trim_plan()?;
    Ok(json!({
        "ok": true,
        "count": plan.victims.len(),
        "bytes": plan.bytes,
        "bytesText": format_bytes(plan.bytes),
        "overBytes": plan.over,
        "insufficient": plan.insufficient,
        "token": plan.token,
    }))
}

pub fn apply_trim(token: &str) -> Result<Value, String> {
    if token.is_empty() {
        return Ok(json!({
            "ok": false,
            "message": locales::message("storage.reviewTheClipsToDeleteFirst", &[]),
        }));
    }
    let plan = build_trim_plan()?;
    if plan.victims.is_empty() || plan.token != token {
        return Ok(json!({
            "ok": false,
            "changed": true,
            "message": locales::message("storage.yourLibraryChangedWhileYouWere", &[]),
        }));
    }
    let mut deleted = 0;
    let mut failed = 0;
    let mut freed = 0i64;
    let mut warning = String::new();
    for victim in &plan.victims {
        let (status, warn) = file_util::delete_clip_verified(
            &victim.path,
            victim.size,
            victim.write_ft,
            &plan.folder,
            &victim.version,
        );
        if status == 200 {
            deleted += 1;
            freed += victim.size as i64;
            if !warn.is_empty() {
                warning = warn;
            }
        } else {
            failed += 1;
        }
    }
    let _ = refresh_folder_sizes(true);
    Ok(json!({
        "ok": true,
        "deleted": deleted,
        "failed": failed,
        "freedBytes": freed,
        "freedText": format_bytes(freed),
        "warning": warning,
    }))
}

fn can_compress(mode: &str, compressed_mode: &str) -> bool {
    compressed_mode != "slow" && (mode == "smaller" || compressed_mode != "fast")
}

struct VerifiedMarker {
    version: String,
    marker: CompressMarker,
}

fn marker_cache() -> &'static Mutex<HashMap<String, VerifiedMarker>> {
    static M: OnceLock<Mutex<HashMap<String, VerifiedMarker>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn verify_marker(selected: &SelectedClip, fresh: bool) -> Result<CompressMarker, String> {
    let key = selected.path.full.to_string_lossy().to_ascii_lowercase();
    if !fresh {
        let cache = marker_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.get(&key)
            && cached.version == selected.version
        {
            return Ok(cached.marker.clone());
        }
    }
    let marker = compression::get_compress_marker(&selected.path.full);
    if !marker.ok {
        return Err(locales::message("storage.theClipCompressionHistoryCouldNot", &[]));
    }
    if file_util::file_version(&selected.path.full).as_deref() != Some(&selected.version) {
        return Err(locales::message("storage.theClipChangedWhileItsCompression", &[]));
    }
    let mut cache = marker_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 256 {
        cache.clear();
    }
    cache.insert(
        key,
        VerifiedMarker {
            version: selected.version.clone(),
            marker: marker.clone(),
        },
    );
    Ok(marker)
}

pub fn get_compress_candidates(include_favorites: bool, limit_raw: i32) -> Result<Value, String> {
    let limit = if limit_raw <= 0 {
        OFFERED_CLIPS
    } else {
        (limit_raw as usize).min(MAX_BATCH_CLIPS)
    };
    let folder = file_util::full_path(&config::get_clip_dir());
    let everything = file_util::list_library_clips(Some(&folder));
    let mode = file_util::setting_storage_compression_type();
    let history = compression_history::get_estimate(&mode)?;
    let saved_fraction = history.saved_fraction;
    let favorites = if include_favorites {
        HashSet::new()
    } else {
        file_util::favorite_names(&folder)
    };

    let mut candidates: Vec<&Value> = everything
        .iter()
        .filter(|c| {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            let size = c.get("size").and_then(Value::as_i64).unwrap_or(0);
            !name.is_empty()
                && !favorites.contains(&name.to_ascii_lowercase())
                && size >= MIN_COMPRESS_BYTES
        })
        .collect();
    candidates.sort_by(|a, b| {
        let sa = a.get("size").and_then(Value::as_i64).unwrap_or(0);
        let sb = b.get("size").and_then(Value::as_i64).unwrap_or(0);
        sb.cmp(&sa)
    });

    if compression::ffprobe_exe().is_none_or(|p| !p.is_file()) {
        return Err(locales::message("storage.ffprobeMissing", &[]));
    }

    let mut eligible_bytes = 0i64;
    let mut offered = Vec::new();
    let mut scanned = 0usize;
    let mut unchecked = 0usize;

    for c in &candidates {
        if offered.len() >= limit {
            break;
        }
        scanned += 1;
        let name = c.get("name").and_then(Value::as_str).unwrap_or("");
        let size = c.get("size").and_then(Value::as_i64).unwrap_or(0);
        let selected = match select_clip(name, &folder, size as u64) {
            Ok(s) => s,
            Err(_) => {
                unchecked += 1;
                continue;
            }
        };
        if crate::editor::job_coordinator::is_editor_source(&selected.path.full) {
            continue;
        }
        let marker = match verify_marker(&selected, false) {
            Ok(m) => m,
            Err(_) => {
                unchecked += 1;
                continue;
            }
        };
        if !can_compress(&mode, &marker.mode) {
            continue;
        }
        eligible_bytes += size;
        let estimate = (size as f64 * saved_fraction) as i64;
        offered.push(json!({
            "name": name,
            "version": selected.version,
            "size": size,
            "sizeText": format_bytes(size),
            "compressed": marker.mode,
            "estimateBytes": estimate,
        }));
    }

    Ok(json!({
        "ok": true,
        "clips": offered,
        "eligible": offered.len(),
        "eligibleBytes": eligible_bytes,
        "hasMore": scanned < candidates.len() && offered.len() < MAX_BATCH_CLIPS,
        "unchecked": unchecked,
        "mode": mode,
        "eligibleText": format_bytes(eligible_bytes),
        "favoritesIncluded": include_favorites,
        "limit": limit,
        "savedFraction": saved_fraction,
        "estimateSamples": history.samples,
        "estimateFromHistory": history.samples > 0,
    }))
}

struct CompressBatch {
    mode: String,
    clips: Vec<SelectedClip>,
    total_bytes: i64,
    finished_bytes: i64,
    done: i32,
    failed: i32,
    saved_bytes: i64,
    current: String,
    current_request_id: Option<String>,
    current_bytes: i64,
    current_percent: i32,
    running: bool,
    cancelled: bool,
    error: String,
    warning: String,
    id: i64,
    finished_at: Option<Instant>,
}

fn compress_wake() -> &'static Condvar {
    static CV: OnceLock<Condvar> = OnceLock::new();
    CV.get_or_init(Condvar::new)
}

fn compress_state() -> &'static Mutex<Option<Arc<Mutex<CompressBatch>>>> {
    static B: OnceLock<Mutex<Option<Arc<Mutex<CompressBatch>>>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(None))
}

pub fn start_compress(selections: Option<&Vec<Value>>, expected_mode: Option<&str>) -> Value {
    let Some(selections) = selections.filter(|s| !s.is_empty()) else {
        return json!({ "ok": false, "message": locales::message("storage.pickAtLeastOneClip", &[]) });
    };
    if selections.len() > MAX_BATCH_CLIPS {
        return json!({
            "ok": false,
            "message": locales::message("storage.selectUpToCountClipsAt", &[("count", MAX_BATCH_CLIPS.to_string())]),
        });
    }
    let mode = file_util::setting_storage_compression_type();
    if expected_mode != Some(mode.as_str()) {
        return json!({
            "ok": false,
            "changed": true,
            "message": locales::message("storage.theStorageCompressionTypeChangedReview", &[]),
        });
    }
    let folder = file_util::full_path(&config::get_clip_dir());
    if compression::ffprobe_exe().is_none_or(|p| !p.is_file()) {
        return json!({
            "ok": false,
            "message": locales::message("storage.theClipCompressionHistoryCouldNot2", &[]),
        });
    }

    let mut known: HashMap<String, Value> = HashMap::new();
    for clip in file_util::list_library_clips(Some(&folder)) {
        if let Some(name) = clip.get("name").and_then(Value::as_str)
            && !name.is_empty()
        {
            known.insert(name.to_ascii_lowercase(), clip);
        }
    }

    let mut batch = CompressBatch {
        mode: mode.clone(),
        clips: Vec::new(),
        total_bytes: 0,
        finished_bytes: 0,
        done: 0,
        failed: 0,
        saved_bytes: 0,
        current: String::new(),
        current_request_id: None,
        current_bytes: 0,
        current_percent: 0,
        running: false,
        cancelled: false,
        error: String::new(),
        warning: String::new(),
        id: file_util::now_dotnet_ticks(),
        finished_at: None,
    };

    for token in selections {
        let Some(choice) = token.as_object() else {
            return json!({ "ok": false, "changed": true, "message": locales::message("storage.theSelectedClipsChangedReviewThe", &[]) });
        };
        let name = choice.get("name").and_then(Value::as_str).unwrap_or("");
        let version = choice.get("version").and_then(Value::as_str).unwrap_or("");
        let dup = batch.clips.iter().any(|c| c.path.name.eq_ignore_ascii_case(name));
        let Some(clip) = known.get(&name.to_ascii_lowercase()) else {
            return json!({ "ok": false, "changed": true, "message": locales::message("storage.theSelectedClipsChangedReviewThe", &[]) });
        };
        if name.is_empty() || version.len() != 64 || dup {
            return json!({ "ok": false, "changed": true, "message": locales::message("storage.theSelectedClipsChangedReviewThe", &[]) });
        }
        let size = clip.get("size").and_then(Value::as_i64).unwrap_or(0);
        let clip_name = clip.get("name").and_then(Value::as_str).unwrap_or(name);
        let selected = match select_clip(clip_name, &folder, size.max(0) as u64) {
            Ok(s) => s,
            Err(_) => {
                return json!({ "ok": false, "changed": true, "message": locales::message("storage.aSelectedClipCouldNotBe", &[]) });
            }
        };
        if selected.version != version {
            return json!({ "ok": false, "changed": true, "message": locales::message("storage.theSelectedClipsChangedReviewThe", &[]) });
        }
        let marker = match verify_marker(&selected, true) {
            Ok(m) => m,
            Err(_) => {
                return json!({ "ok": false, "changed": true, "message": locales::message("storage.aSelectedClipCouldNotBe", &[]) });
            }
        };
        if size < MIN_COMPRESS_BYTES || !can_compress(&mode, &marker.mode) {
            return json!({ "ok": false, "changed": true, "message": locales::message("storage.aSelectedClipIsNoLonger", &[]) });
        }
        batch.clips.push(selected);
        batch.total_bytes += size;
    }

    if batch.clips.is_empty() {
        return json!({ "ok": false, "message": locales::message("storage.noneOfThoseClipsAreEligible", &[]) });
    }
    if !folder
        .to_string_lossy()
        .eq_ignore_ascii_case(&file_util::full_path(&config::get_clip_dir()).to_string_lossy())
    {
        return json!({ "ok": false, "message": locales::message("storage.theClipFolderChangedSelectThe", &[]) });
    }

    let count = batch.clips.len();
    let batch_arc = {
        let mut slot = compress_state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref cur) = *slot
            && cur.lock().unwrap_or_else(|e| e.into_inner()).running
        {
            return json!({ "ok": false, "message": locales::message("storage.aCompressionIsAlreadyRunning", &[]) });
        }
        if has_active_job() {
            return json!({ "ok": false, "message": locales::message("storage.waitForTheRunningUploadTrim", &[]) });
        }
        let paths: Vec<PathBuf> = batch.clips.iter().map(|c| c.path.full.clone()).collect();
        if let Err(err) = crate::editor::job_coordinator::queue_compression(&paths) {
            return json!({ "ok": false, "changed": true, "message": err });
        }
        batch.running = true;
        let arc = Arc::new(Mutex::new(batch));
        *slot = Some(arc.clone());
        arc
    };

    std::thread::spawn(move || run_compress(batch_arc));
    json!({ "ok": true, "count": count, "mode": mode })
}

pub fn cancel_compress() -> Value {
    let active_req = {
        let slot = compress_state().lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref arc) = *slot else {
            return json!({ "ok": false, "message": locales::message("storage.nothingIsBeingCompressed", &[]) });
        };
        let mut b = arc.lock().unwrap_or_else(|e| e.into_inner());
        if !b.running {
            return json!({ "ok": false, "message": locales::message("storage.nothingIsBeingCompressed", &[]) });
        }
        b.cancelled = true;
        let req = b.current_request_id.clone();
        compress_wake().notify_all();
        req
    };
    if let Some(req_id) = active_req {
        let _ = file_util::cancel_upload_job(&req_id);
    }
    json!({ "ok": true })
}

fn compress_snapshot() -> Value {
    let slot = compress_state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(ref arc) = *slot else {
        return json!({
            "started": false,
            "running": false,
            "percent": 0,
            "total": 0,
            "done": 0,
            "failed": 0,
        });
    };
    let b = arc.lock().unwrap_or_else(|e| e.into_inner());
    let mut fraction = if b.total_bytes > 0 {
        (b.finished_bytes as f64 + b.current_bytes as f64 * (b.current_percent as f64 / 100.0))
            / b.total_bytes as f64
    } else {
        0.0
    };
    if !b.running && !b.cancelled && (b.done + b.failed) as usize >= b.clips.len() {
        fraction = 1.0;
    }
    let finished_ago = if b.running {
        -1
    } else {
        b.finished_at
            .map(|t| t.elapsed().as_secs() as i64)
            .unwrap_or(-1)
    };
    json!({
        "started": true,
        "running": b.running,
        "cancelled": b.cancelled,
        "id": b.id,
        "mode": b.mode,
        "finishedAgo": finished_ago,
        "total": b.clips.len(),
        "done": b.done,
        "failed": b.failed,
        "current": b.current,
        "percent": (fraction.clamp(0.0, 1.0) * 100.0).round() as i32,
        "savedBytes": b.saved_bytes,
        "savedText": format_bytes(b.saved_bytes),
        "error": b.error,
        "warning": b.warning,
    })
}

pub fn get_compress_payload() -> Value {
    let mut payload = compress_snapshot();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("ok".into(), Value::Bool(true));
    }
    payload
}

struct BatchCleanupGuard {
    batch: Arc<Mutex<CompressBatch>>,
}

impl Drop for BatchCleanupGuard {
    fn drop(&mut self) {
        let mut b = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        crate::editor::job_coordinator::clear_compression_queue();
        b.current.clear();
        b.current_request_id = None;
        b.current_percent = 0;
        b.running = false;
        b.finished_at = Some(Instant::now());
        compress_wake().notify_all();
    }
}

fn wait_batch_or_cancel(batch: &Arc<Mutex<CompressBatch>>, dur: Duration) -> bool {
    let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
    if b.cancelled {
        return true;
    }
    let (guard, _) = compress_wake()
        .wait_timeout(b, dur)
        .unwrap_or_else(|e| e.into_inner());
    b = guard;
    b.cancelled
}

fn run_compress(batch: Arc<Mutex<CompressBatch>>) {
    let _cleanup = BatchCleanupGuard { batch: batch.clone() };
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (entries, mode) = {
            let b = batch.lock().unwrap_or_else(|e| e.into_inner());
            (b.clips.clone(), b.mode.clone())
        };

        for entry in entries {
            {
                let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
                if b.cancelled {
                    break;
                }
                b.current = entry.path.name.clone();
                b.current_request_id = None;
                b.current_bytes = entry.size as i64;
                b.current_percent = 0;
            }
            let ok = compress_one(&batch, &entry, &mode);
            let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
            b.finished_bytes += entry.size as i64;
            if ok {
                b.done += 1;
            } else if !b.cancelled {
                b.failed += 1;
            }
            b.current.clear();
            b.current_request_id = None;
            b.current_percent = 0;
        }
    }));
    if res.is_err() {
        log::write_crash_report("compress_batch", "batch compression worker panicked", false);
        let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
        if b.error.is_empty() {
            b.error = "internal error".into();
        }
    }
    drop(_cleanup);
    file_util::invalidate_clips_cache();
    let _ = refresh_folder_sizes(true);
    announce_compress(&batch);
}

fn compress_one(batch: &Arc<Mutex<CompressBatch>>, entry: &SelectedClip, mode: &str) -> bool {
    let Some(selected) = file_util::resolve_safe_clip_path(&entry.path.name, Some(&entry.path.root)) else {
        return false;
    };
    if !selected
        .full
        .to_string_lossy()
        .eq_ignore_ascii_case(&entry.path.full.to_string_lossy())
        || !selected.full.is_file()
    {
        return false;
    }

    let mut started = Value::Null;
    for _ in 0..30 {
        if batch.lock().unwrap_or_else(|e| e.into_inner()).cancelled {
            return false;
        }
        started = compress_overwrite::start_compress_overwrite_file_for_batch(
            &selected,
            mode,
            0,
            Some(entry.size),
            Some(entry.write_ft),
            Some(entry.version.clone()),
        );
        if started.get("ok").and_then(Value::as_bool) == Some(true)
            || started.get("busy").and_then(Value::as_bool) != Some(true)
        {
            break;
        }
        if wait_batch_or_cancel(batch, Duration::from_secs(2)) {
            return false;
        }
    }

    if started.get("ok").and_then(Value::as_bool) != Some(true) {
        let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
        if !b.cancelled && started.get("cancelled").and_then(Value::as_bool) != Some(true) {
            let msg = started
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| locales::message("storage.compressionCouldNotStart", &[]));
            b.error = msg;
        }
        return false;
    }

    let request_id = started
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut cancel_sent = {
        let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
        b.current_request_id = Some(request_id.clone());
        b.cancelled
    };
    if cancel_sent {
        file_util::cancel_upload_job(&request_id);
    }
    let mut job_state = String::new();
    let mut job_error = String::new();
    let mut job_warning = String::new();
    let mut job_cancelled = false;

    loop {
        let (active, percent) = {
            let us = state().upload_state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = us.jobs.get(&request_id) {
                job_state = job.state.clone();
                job_error = job.error.clone();
                job_warning = job.message.clone();
                job_cancelled = job.cancel_requested || job.phase == "cancelled";
                (job.active, job.percent)
            } else {
                (false, 0)
            }
        };
        let cancel = {
            let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
            b.current_percent = percent.clamp(0, 100);
            b.cancelled
        };
        if !active {
            break;
        }
        if cancel && !cancel_sent {
            cancel_sent = true;
            file_util::cancel_upload_job(&request_id);
        }
        // once b.cancelled is set, wait_batch_or_cancel returns immediately; sleep briefly instead of spinning while ffmpeg exits
        if cancel {
            std::thread::sleep(Duration::from_millis(50));
        } else {
            let _ = wait_batch_or_cancel(batch, Duration::from_millis(250));
        }
    }

    if job_cancelled || (job_state != "done" && job_state != "idle") {
        let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
        if !job_cancelled && job_state == "error" && !b.cancelled && job_error != "Cancelled" {
            b.error = job_error;
        }
        return false;
    }

    let after = fs::metadata(&selected.full)
        .map(|m| m.len() as i64)
        .unwrap_or(entry.size as i64);
    let mut b = batch.lock().unwrap_or_else(|e| e.into_inner());
    b.saved_bytes += (entry.size as i64 - after).max(0);
    if !job_warning.is_empty() {
        b.warning = job_warning;
    }
    true
}

fn announce_compress(batch: &Arc<Mutex<CompressBatch>>) {
    let (done, failed, saved, cancelled, error, warning) = {
        let b = batch.lock().unwrap_or_else(|e| e.into_inner());
        (b.done, b.failed, b.saved_bytes, b.cancelled, b.error.clone(), b.warning.clone())
    };
    let failed_text = if failed <= 0 {
        String::new()
    } else if error.is_empty() {
        locales::message("storage.compressFailed", &[("count", failed.to_string())])
    } else {
        locales::message(
            "storage.compressFailedWithError",
            &[("count", failed.to_string()), ("error", error.clone())],
        )
    };
    let nothing = done == 0 && failed > 0;
    let title = if nothing {
        locales::message("storage.compressionDidNotFinish", &[])
    } else if cancelled {
        locales::message("storage.compressionStopped", &[])
    } else {
        locales::message("storage.compressionFinished", &[])
    };
    let mut body = if nothing {
        if error.is_empty() {
            locales::message("storage.theClipsCouldNotBeCompressed", &[])
        } else {
            error
        }
    } else {
        let base = if cancelled {
            locales::message(
                "storage.compressedFreedStopped",
                &[("count", done.to_string()), ("size", format_bytes(saved))],
            )
        } else {
            locales::message(
                "storage.compressedFreed",
                &[("count", done.to_string()), ("size", format_bytes(saved))],
            )
        };
        if failed_text.is_empty() {
            base
        } else {
            format!("{base} {failed_text}")
        }
    };
    if !warning.is_empty() {
        body.push(' ');
        body.push_str(&warning);
    }
    let popup = if nothing {
        json!({
            "icon": "warning",
            "text": locales::message("storage.nothingWasCompressed", &[]),
            "detail": body,
        })
    } else {
        let detail = format!(
            "{} {} {}",
            locales::message("storage.compressed", &[("count", done.to_string())]),
            failed_text,
            warning
        )
        .trim()
        .to_string();
        json!({
            "icon": "check",
            "text": locales::message("storage.spaceFreed", &[]),
            "big": format_bytes(saved),
            "detail": detail,
        })
    };
    let kind = if nothing { "warning" } else { "done" };
    if !done_popups::show(kind, &title, Some(popup)) {
        let nkind = if nothing { "warning" } else { "info" };
        let _ = notifications::add(nkind, "compress-batch", &title, &body, "", None);
    }
    log::write(&format!("Storage.AnnounceCompress: done={done} failed={failed} saved={saved}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_like_explorer() {
        assert_eq!(format_bytes(-1), "");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(50 * 1024 * 1024), "50 MB");
        assert_eq!(format_bytes(352 * 1024 * 1024), "352 MB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5 GB");
    }
}
