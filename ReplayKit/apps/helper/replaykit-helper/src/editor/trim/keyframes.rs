// local file edits on clips: precise and fast trims, composed video/audio/layer/look/subtitle renders, screenshots, keyframe cache, and clipboard copy. both trim modes leave the source untouched by default; overwrite mode atomically replaces the source via a temp file + atomic replace so a crashed ffmpeg can never leave the original half-written
use crate::clips::util as clip_util;
use crate::config;
use crate::editor::job_coordinator;
use crate::editor::trim_keyframes::{self, KeyframeScanResult};
use crate::editor::video_plan::SourceInfo;
use crate::locales;
use crate::log;
use crate::storage::compression;
use crate::storage::file_util::{self};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::*;

pub(super) struct TrimKeyframeCacheEntry {
    sig: String,
    at: Instant,
    result: KeyframeScanResult,
}

pub(super) struct TrimKeyframeJob {
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    result: Mutex<Option<KeyframeScanResult>>,
}

pub(super) fn keyframe_cache() -> &'static Mutex<HashMap<String, TrimKeyframeCacheEntry>> {
    static C: OnceLock<Mutex<HashMap<String, TrimKeyframeCacheEntry>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn keyframe_jobs() -> &'static Mutex<HashMap<String, Arc<TrimKeyframeJob>>> {
    static J: OnceLock<Mutex<HashMap<String, Arc<TrimKeyframeJob>>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn keyframe_file(cache_key: &str, cache_sig: &str) -> PathBuf {
    let input = format!("{cache_key}|{cache_sig}|keyframes");
    let digest = clip_util::sha1_digest(input.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    file_util::clip_cache_kind_dir("keyframes").join(format!("{hex}.json"))
}

pub(super) fn write_keyframe_file(cache_key: &str, cache_sig: &str, result: &KeyframeScanResult) {
    if !result.ok || result.keyframes.is_empty() {
        return;
    }
    let path = keyframe_file(cache_key, cache_sig);
    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log::write(&format!("keyframe cache not written: {e}"));
        return;
    }
    file_util::clip_cache_prune(&path);
    let body = json!({
        "sig": cache_sig,
        "name": result.name,
        "method": result.method,
        "probeMs": result.probe_ms,
        "keyframes": result.keyframes,
    });
    if let Err(e) = config::write_utf8(&path, &body.to_string()) {
        log::write(&format!("keyframe cache not written: {e}"));
    }
}

pub(super) fn read_keyframe_file(cache_key: &str, cache_sig: &str) -> Option<KeyframeScanResult> {
    let path = keyframe_file(cache_key, cache_sig);
    if !path.is_file() {
        return None;
    }
    let text = fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    if parsed.get("sig").and_then(Value::as_str) != Some(cache_sig) {
        return None;
    }
    let list: Vec<f64> = parsed
        .get("keyframes")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_f64)
        .collect();
    if list.is_empty() {
        return None;
    }
    file_util::clip_cache_touch(&path);
    let count = list.len();
    Some(KeyframeScanResult {
        ok: true,
        pending: false,
        name: parsed.get("name").and_then(Value::as_str).map(str::to_string),
        keyframes: list,
        count,
        cached: false,
        method: parsed.get("method").and_then(Value::as_str).map(str::to_string),
        probe_ms: parsed.get("probeMs").and_then(Value::as_i64).unwrap_or(0) as i32,
        retry_ms: 0,
        message: None,
    })
}

pub(super) fn save_trim_keyframe_cache(
    cache_key: &str,
    cache_sig: &str,
    result: &KeyframeScanResult,
    persist: bool,
) {
    {
        let mut map = keyframe_cache().lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            cache_key.to_string(),
            TrimKeyframeCacheEntry {
                sig: cache_sig.to_string(),
                at: Instant::now(),
                result: result.clone(),
            },
        );
        if map.len() > 64 {
            let remove_count = map.len() - 64;
            let mut entries: Vec<(String, Instant)> =
                map.iter().map(|(k, v)| (k.clone(), v.at)).collect();
            entries.sort_by_key(|(_, t)| *t);
            for (k, _) in entries.into_iter().take(remove_count) {
                map.remove(&k);
            }
        }
    }
    if persist {
        write_keyframe_file(cache_key, cache_sig, result);
    }
}

pub(super) fn get_trim_keyframe_cache(cache_key: &str, cache_sig: &str) -> Option<KeyframeScanResult> {
    {
        let map = keyframe_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(cache_key)
            && entry.sig == cache_sig
            && (entry.result.ok || entry.at.elapsed() < Duration::from_secs(10))
        {
            let mut r = entry.result.clone();
            r.cached = true;
            r.pending = false;
            return Some(r);
        }
    }
    let stored = read_keyframe_file(cache_key, cache_sig)?;
    save_trim_keyframe_cache(cache_key, cache_sig, &stored, false);
    let mut r = stored;
    r.cached = true;
    r.pending = false;
    Some(r)
}

pub(super) fn poll_keyframe_job(job: &TrimKeyframeJob) -> KeyframeScanResult {
    if let Some(mut res) = job.result.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        res.pending = false;
        return res;
    }
    if job.started_at.elapsed() > Duration::from_millis(TRIM_KEYFRAME_WORKER_TIMEOUT_MS) {
        job.cancel.store(true, Ordering::Relaxed);
        return KeyframeScanResult {
            ok: false,
            pending: false,
            message: Some(locales::message("editor.keyframeScanTimedOutUsingNormal", &[])),
            ..Default::default()
        };
    }
    KeyframeScanResult {
        ok: false,
        pending: true,
        message: Some(locales::message("editor.keyframeSnapPointsAreStillLoading", &[])),
        retry_ms: 500,
        ..Default::default()
    }
}

pub fn get_clip_keyframe_times(source_name: &str) -> KeyframeScanResult {
    let Some(source) = file_util::resolve_safe_clip_path(source_name, None) else {
        return KeyframeScanResult {
            ok: false,
            message: Some(locales::message("common.sourceClipNotFound", &[])),
            ..Default::default()
        };
    };
    let Ok(meta) = fs::metadata(&source.full) else {
        return KeyframeScanResult {
            ok: false,
            message: Some(locales::message("common.sourceClipNotFound", &[])),
            ..Default::default()
        };
    };
    if !source.full.is_file() {
        return KeyframeScanResult {
            ok: false,
            message: Some(locales::message("common.sourceClipNotFound", &[])),
            ..Default::default()
        };
    }

    let cache_key = file_util::cache_identity(&source.full).to_ascii_lowercase();
    let ticks = file_util::filetime_to_dotnet_ticks(meta.last_write_time());
    let cache_sig = format!("{}:{ticks}", meta.len());
    if let Some(cached) = get_trim_keyframe_cache(&cache_key, &cache_sig) {
        return cached;
    }

    let job_key = format!("{cache_key}|{cache_sig}");
    let existing_job: Option<Arc<TrimKeyframeJob>> = {
        let mut jobs = keyframe_jobs().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.get(&job_key) {
            Some(job.clone())
        } else {
            if jobs.len() >= 2 {
                return KeyframeScanResult {
                    ok: false,
                    pending: true,
                    message: Some(locales::message("editor.keyframeScansAreBusy", &[])),
                    retry_ms: 500,
                    ..Default::default()
                };
            }
            let ffprobe = compression::ffprobe_exe()
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if ffprobe.is_empty() {
                return KeyframeScanResult {
                    ok: false,
                    message: Some(locales::message("editor.fastTrimSnapPointsUnavailable", &[])),
                    ..Default::default()
                };
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let job = Arc::new(TrimKeyframeJob {
                started_at: Instant::now(),
                cancel: cancel.clone(),
                result: Mutex::new(None),
            });
            jobs.insert(job_key.clone(), job.clone());

            let job_bg = job.clone();
            let jk = job_key.clone();
            let ck = cache_key.clone();
            let cs = cache_sig.clone();
            let src_full = source.full.clone();
            let src_name = source.name.clone();
            std::thread::spawn(move || {
                struct KeyframeCleanupGuard {
                    job: Arc<TrimKeyframeJob>,
                    job_key: String,
                    done: bool,
                }
                impl Drop for KeyframeCleanupGuard {
                    fn drop(&mut self) {
                        if !self.done {
                            let mut r = self.job.result.lock().unwrap_or_else(|e| e.into_inner());
                            if r.is_none() {
                                *r = Some(KeyframeScanResult {
                                    ok: false,
                                    message: Some(locales::message(
                                        "editor.couldNotReadKeyframesError",
                                        &[("error", locales::message("setup.unknownError", &[]))],
                                    )),
                                    ..Default::default()
                                });
                            }
                        }
                        keyframe_jobs().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.job_key);
                    }
                }
                let mut guard = KeyframeCleanupGuard {
                    job: job_bg.clone(),
                    job_key: jk.clone(),
                    done: false,
                };
                // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
                let mut res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    trim_keyframes::run(&ffprobe, &src_full, &src_name, &cancel)
                })) {
                    Ok(r) => r,
                    Err(_) => {
                        log::write_crash_report("keyframe_worker", "keyframe worker panicked", false);
                        KeyframeScanResult {
                            ok: false,
                            message: Some(locales::message(
                                "editor.couldNotReadKeyframesError",
                                &[("error", locales::message("setup.unknownError", &[]))],
                            )),
                            ..Default::default()
                        }
                    }
                };
                if res.name.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    res.name = Some(src_name);
                }
                save_trim_keyframe_cache(&ck, &cs, &res, true);
                *job_bg.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                guard.done = true;
            });
            None
        }
    };

    match existing_job {
        None => KeyframeScanResult {
            ok: false,
            pending: true,
            message: Some(locales::message("editor.keyframeSnapPointsAreLoading", &[])),
            retry_ms: 500,
            ..Default::default()
        },
        Some(job) => poll_keyframe_job(&job),
    }
}

// probes the source video bitrate in bits/sec. used by the precise trim branch to cap libx264 output so an already-compressed source cannot inflate during re-encode (crf 14 alone faithfully reproduces blocking/banding from a low-bitrate input, costing more bits than the source carried). asks ffprobe for the v:0 bit_rate tag first, falling back to 90% of (filesize_bytes * 8) / duration_sec; returns 0 if both fail so callers skip the cap rather than guess.
pub fn get_video_bitrate_per_sec(path: &Path) -> i64 {
    let path_str = path.to_string_lossy().to_string();
    if let Some(ffprobe) = compression::ffprobe_exe().filter(|p| p.is_file()) {
        let ffprobe_str = ffprobe.to_string_lossy().to_string();
        match compression::invoke_native_capture(
            &ffprobe_str,
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=bit_rate",
                "-of",
                "default=nokey=1:noprint_wrappers=1",
                &path_str,
            ],
            None,
            30_000,
            false,
            None,
        ) {
            Ok(r) if r.exit_code == 0 && !r.output.is_empty() => {
                let raw = r.output.join("").trim().to_string();
                if let Ok(value) = raw.parse::<i64>()
                    && value > 0
                {
                    return value;
                }
            }
            Ok(_) => {}
            Err(e) => log::write(&format!("Get-VideoBitratePerSec ffprobe failed: {e}")),
        }
    }
    if let Some(ffmpeg) = compression::ffmpeg_exe().filter(|p| p.is_file()) {
        let ffmpeg_str = ffmpeg.to_string_lossy().to_string();
        let duration = compression::get_video_duration_sec(&ffmpeg_str, path);
        if duration > 0.0
            && let Ok(meta) = fs::metadata(path)
            && meta.len() > 0
        {
            return ((meta.len() as f64 * 8.0 / duration) * 0.9).floor() as i64;
        }
    }
    0
}

// picks a non-colliding "<base> (<suffix>).<ext>" or "<base> (<suffix> n).<ext>" filename in folder
pub fn get_suffixed_output_name(
    source_name: &str,
    suffix: &str,
    folder: &Path,
    max_name_length: usize,
    check_library: bool,
) -> Option<String> {
    let p = Path::new(source_name);
    let base_name = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let root = check_library.then(|| file_util::library_root(folder));

    for i in 1..=99 {
        let ending = if i == 1 {
            format!(" ({suffix}){ext}")
        } else {
            format!(" ({suffix} {i}){ext}")
        };
        let ending_u16 = ending.encode_utf16().count();
        if max_name_length <= ending_u16 {
            return None;
        }
        let max_stem_u16 = max_name_length - ending_u16;
        let mut stem = String::new();
        let mut used_u16 = 0usize;
        for ch in base_name.chars() {
            let cu = ch.len_utf16();
            if used_u16 + cu > max_stem_u16 {
                break;
            }
            stem.push(ch);
            used_u16 += cu;
        }
        if stem.is_empty() {
            return None;
        }
        let candidate = format!("{stem}{ending}");
        let exists_local = folder.join(&candidate).exists();
        let exists_lib = root
            .as_ref()
            .is_some_and(|r| file_util::name_taken(&candidate, r));
        if !exists_local && !exists_lib {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn frame_rate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(\d{1,6})/(\d{1,6})\z").unwrap())
}

// a frame rate the way ffprobe writes it, a ratio of two whole numbers; None when it is not one or is not a rate a video has
pub(super) fn valid_frame_rate(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let caps = frame_rate_re().captures(raw)?;
    let num: f64 = caps[1].parse().ok()?;
    let den: f64 = caps[2].parse().ok()?;
    if num <= 0.0 || den <= 0.0 {
        return None;
    }
    let rate = num / den;
    if (1.0..=240.0).contains(&rate) {
        Some(raw.to_string())
    } else {
        None
    }
}

// what ffprobe says about the video of a clip, which the black parts of a saved copy have to match; None when it cannot be read
pub fn probe_video(path: &Path) -> Option<SourceInfo> {
    let ffprobe = compression::ffprobe_exe().filter(|p| p.is_file())?;
    let ffprobe_str = ffprobe.to_string_lossy().to_string();
    let path_str = path.to_string_lossy().to_string();
    let _reader = job_coordinator::read_source(path);
    let r = match compression::invoke_native_capture(
        &ffprobe_str,
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate,pix_fmt,sample_aspect_ratio,bit_rate:stream_side_data=rotation:format=duration",
            "-of",
            "json",
            &path_str,
        ],
        None,
        30_000,
        false,
        None,
    ) {
        Ok(res) => res,
        Err(e) => {
            log::write(&format!("ProbeVideo failed: {e}"));
            return None;
        }
    };
    if r.exit_code != 0 {
        return None;
    }
    let json: Value = serde_json::from_str(&r.output.join("\n")).ok()?;
    let stream = json.get("streams")?.as_array()?.first()?.as_object()?;
    let mut width = stream.get("width").and_then(Value::as_i64).unwrap_or(0) as i32;
    let mut height = stream.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
    let mut aspect = stream
        .get("sample_aspect_ratio")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let rotation = stream
        .get("side_data_list")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter().find_map(|item| {
                item.get("rotation")
                    .filter(|t| t.is_number())
                    .and_then(Value::as_f64)
            })
        })
        .unwrap_or(0.0);
    if (rotation % 180.0).abs() == 90.0 {
        std::mem::swap(&mut width, &mut height);
        let parts: Vec<&str> = aspect.split(':').collect();
        if parts.len() == 2 {
            aspect = format!("{}:{}", parts[1], parts[0]);
        }
    }
    let avg_fps = valid_frame_rate(stream.get("avg_frame_rate").and_then(Value::as_str));
    let r_fps = valid_frame_rate(stream.get("r_frame_rate").and_then(Value::as_str));
    let fps = avg_fps.clone().or_else(|| r_fps.clone())?;
    let duration = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    if width < 16 || height < 16 || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let bitrate = stream
        .get("bit_rate")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    Some(SourceInfo {
        width,
        height,
        fps,
        duration,
        pixel_format: stream
            .get("pix_fmt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        sample_aspect: aspect,
        constant_frame_rate: avg_fps == r_fps,
        bitrate,
    })
}

// the video of a saved copy that plays at another speed: every frame keeps its place relative to the start and the timestamps are stretched, which needs the video to be re-encoded
