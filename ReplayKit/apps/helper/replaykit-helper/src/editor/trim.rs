// local file edits on clips: precise and fast trims, composed video/audio/layer/look/subtitle renders, screenshots, keyframe cache, and clipboard copy. both trim modes leave the source untouched by default; overwrite mode atomically replaces the source via a temp file + atomic replace so a crashed ffmpeg can never leave the original half-written
use crate::clips::{clip_audio_tracks, screenshots, util as clip_util};
use crate::config;
use crate::editor::audio_imports;
use crate::editor::audio_plan::{self, AudioPlan, AudioRendering};
use crate::editor::drafts;
use crate::editor::frame;
use crate::editor::job_coordinator;
use crate::editor::layer_plan::LayerPlan;
use crate::editor::limits;
use crate::editor::subtitle_burn::SubtitleBurn;
use crate::editor::trim_keyframes::{self, KeyframeScanResult};
use crate::editor::trim_seek;
use crate::editor::video_look::VideoLook;
use crate::editor::video_plan::{self, SourceInfo, VideoPlan};
use crate::games::clip_games;
use crate::locales;
use crate::log;
use crate::settings::schema;
use crate::shared::gpu_encoder;
use crate::state::constants;
use crate::storage::compression;
use crate::storage::file_util::{self, JobUpdate};
use crate::win32;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

const TRIM_KEYFRAME_WORKER_TIMEOUT_MS: u64 = 300_000;

pub const RENDER_HEIGHTS: &[i32] = &[0, 720, 1080, 1440, 2160];
pub const RENDER_RATES: &[i32] = &[0, 24, 30, 60, 120, 144];
// the names of the audio tracks of a clip recorded with separate audio tracks: the mix first, then the tracks in the order obs writes them
pub const AUDIO_TRACK_LABELS: [&str; 4] = ["All audio", "PC audio", "Discord", "Microphone"];
// the label of the one audio stream of a clip without separate tracks
pub const SINGLE_TRACK_LABEL: &str = "Audio";
const NUMBERED_TRACK_LABEL: &str = "Track ";

#[derive(Clone, Debug, Default)]
pub struct TrimResult {
    pub ok: bool,
    pub cancelled: bool,
    pub message: Option<String>,
    pub name: Option<String>,
    pub source_name: Option<String>,
    pub mode: Option<String>,
    pub precise: bool,
    pub remove_audio: bool,
    pub start_sec: f64,
    pub end_sec: f64,
    pub duration_sec: f64,
}

// the render settings of the editor: the short side of the picture in pixels, the frame rate and the video bitrate in kbps, each 0 to keep what the video has
#[derive(Clone, Copy, Debug, Default)]
pub struct RenderOptions {
    pub height: i32,
    pub fps: i32,
    pub bitrate_kbps: i32,
}

impl RenderOptions {
    pub fn any(&self) -> bool {
        self.height > 0 || self.fps > 0 || self.bitrate_kbps > 0
    }

    pub fn is_valid(&self) -> bool {
        RENDER_HEIGHTS.contains(&self.height)
            && RENDER_RATES.contains(&self.fps)
            && (0..=200_000).contains(&self.bitrate_kbps)
    }

    // the size a frame of width x height comes out at: its short side at height, the long side following the shape, both even
    pub fn size(&self, width: i32, height: i32) -> (i32, i32) {
        if self.height <= 0 || width <= 0 || height <= 0 {
            return (width, height);
        }
        let k = self.height as f64 / width.min(height) as f64;
        let w = ((width as f64 * k / 2.0).round_ties_even() as i32 * 2).max(2);
        let h = ((height as f64 * k / 2.0).round_ties_even() as i32 * 2).max(2);
        (w, h)
    }

    // the last step of the picture: scaled to its size and brought to its frame rate; None when both are kept
    pub fn filter(&self, width: i32, height: i32) -> Option<String> {
        let mut steps = Vec::new();
        if self.height > 0 && width > 0 && height > 0 {
            let (w, h) = self.size(width, height);
            if w != width || h != height {
                steps.push(format!("scale={w}:{h}:flags=lanczos,setsar=1"));
            }
        }
        if self.fps > 0 {
            steps.push(format!("fps={}", self.fps));
        }
        if steps.is_empty() {
            None
        } else {
            Some(steps.join(","))
        }
    }
}

// the video encoder of a save that makes the video again: its ffmpeg name, the arguments that go with it and whether it runs on the graphics card
#[derive(Clone, Debug)]
pub(crate) struct EditEncoder {
    pub name: String,
    pub args: Vec<String>,
    pub hardware: bool,
}

impl EditEncoder {
    // a bitrate picked in the render settings replaces the constant quality the encoder works to by default with that rate, held there by the rate control
    pub fn set_bitrate(&mut self, kbps: i32) {
        let rate = format!("{kbps}k");
        let buffer = format!("{}k", kbps * 2);
        for flag in ["-crf", "-cq", "-b:v"] {
            if let Some(pos) = self.args.iter().position(|a| a == flag) {
                let end = (pos + 2).min(self.args.len());
                self.args.drain(pos..end);
            }
        }
        self.args
            .extend(["-b:v".into(), rate.clone(), "-maxrate".into(), rate, "-bufsize".into(), buffer]);
    }
}

// libx264 is what these saves always used, and it stays the answer whenever the card cannot do better
fn software_edit_encoder() -> EditEncoder {
    EditEncoder {
        name: "libx264".into(),
        args: vec![
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "fast".into(),
            "-crf".into(),
            "14".into(),
        ],
        hardware: false,
    }
}

// the codec comes from the recording codec set in replaykit, resolved by the same table the recorder uses; an nvidia card encodes it when the bundled ffmpeg has really started that encoder in the capability probe, and every other case is libx264 as before, so a pc without a usable nvidia card saves exactly as it always did
fn pick_edit_encoder(ext: &str) -> EditEncoder {
    if !schema::get_trim_gpu_encode() {
        log::write("Trim encoder: libx264, graphics card encoding is switched off");
        return software_edit_encoder();
    }
    let gpu = gpu_encoder::primary_gpu();
    let pref = schema::get_codec_preference();
    let choice = gpu_encoder::pick_encoder(gpu.as_ref(), &pref, 22, "balanced");
    if choice.backend != "nvenc" {
        log::write(&format!(
            "Trim encoder: libx264, the recording encoder is {} and only nvenc is used for saves",
            choice.label
        ));
        return software_edit_encoder();
    }
    let name = if choice.codec == "h265" {
        "hevc_nvenc"
    } else {
        "h264_nvenc"
    };
    let caps = compression::get_helper_capabilities(false);
    let available = caps
        .get("encoders")
        .and_then(|e| e.get(name))
        .and_then(Value::as_bool)
        == Some(true);
    if !available {
        log::write(&format!(
            "Trim encoder: libx264, {name} did not start in the capability probe"
        ));
        return software_edit_encoder();
    }
    let mut args: Vec<String> = vec![
        "-c:v".into(),
        name.into(),
        "-preset".into(),
        "p4".into(),
        "-tune".into(),
        "hq".into(),
        "-rc".into(),
        "vbr".into(),
        "-cq".into(),
        "16".into(),
        "-b:v".into(),
        "0".into(),
        "-spatial-aq".into(),
        "1".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
    ];
    if choice.codec == "h265" {
        // apple players only accept hevc in mp4 and mov under the hvc1 tag while ffmpeg writes hev1 by default; matroska has no such tag
        if ext.eq_ignore_ascii_case(".mp4") || ext.eq_ignore_ascii_case(".mov") {
            args.extend(["-tag:v".into(), "hvc1".into()]);
        }
    } else {
        args.extend(["-profile:v".into(), "high".into()]);
    }
    let gpu_label = gpu
        .as_ref()
        .map(|g| g.name.as_str())
        .unwrap_or("the graphics card");
    log::write(&format!(
        "Trim encoder: {name} on {gpu_label}, recording codec {}",
        choice.codec
    ));
    EditEncoder {
        name: name.into(),
        args,
        hardware: true,
    }
}

pub fn numbered_audio_track_label(index: usize) -> String {
    format!("{NUMBERED_TRACK_LABEL}{}", index + 1)
}

pub fn audio_track_label(index: usize) -> String {
    if index < AUDIO_TRACK_LABELS.len() {
        AUDIO_TRACK_LABELS[index].to_string()
    } else {
        numbered_audio_track_label(index)
    }
}

// the name a page shows for a track label, in the current language; the label itself stays the english data the clip files carry, and a name of its own (Discord, or one a file came with) is shown as it is
pub fn audio_track_name(label: &str) -> String {
    if label == AUDIO_TRACK_LABELS[0] {
        return locales::message("editor.allAudio", &[]);
    }
    if label == AUDIO_TRACK_LABELS[1] {
        return locales::message("editor.trackPcAudio", &[]);
    }
    if label == AUDIO_TRACK_LABELS[3] {
        return locales::message("common.microphone", &[]);
    }
    if label == SINGLE_TRACK_LABEL {
        return locales::message("common.audio", &[]);
    }
    if let Some(rest) = label.strip_prefix(NUMBERED_TRACK_LABEL)
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = rest.parse::<i32>()
    {
        return locales::message("editor.trackNumber", &[("number", num.to_string())]);
    }
    label.to_string()
}

pub fn trim_result_to_json(r: &TrimResult) -> Value {
    let mut obj = Map::new();
    obj.insert("ok".into(), Value::Bool(r.ok));
    if !r.ok {
        obj.insert(
            "message".into(),
            r.message.clone().map(Value::String).unwrap_or(Value::Null),
        );
        if r.cancelled {
            obj.insert("cancelled".into(), Value::Bool(true));
        }
        return Value::Object(obj);
    }
    if let Some(ref name) = r.name {
        obj.insert("name".into(), Value::String(name.clone()));
    }
    if let Some(ref src) = r.source_name {
        obj.insert("sourceName".into(), Value::String(src.clone()));
        obj.insert(
            "mode".into(),
            r.mode.clone().map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert("precise".into(), Value::Bool(r.precise));
        obj.insert("removeAudio".into(), Value::Bool(r.remove_audio));
        obj.insert("startSec".into(), json!(r.start_sec));
        obj.insert("endSec".into(), json!(r.end_sec));
        obj.insert("durationSec".into(), json!(r.duration_sec));
    }
    Value::Object(obj)
}

pub fn keyframe_result_to_json(r: &KeyframeScanResult) -> Value {
    let mut obj = Map::new();
    obj.insert("ok".into(), Value::Bool(r.ok));
    if r.pending {
        obj.insert("pending".into(), Value::Bool(true));
    }
    obj.insert(
        "message".into(),
        Value::String(r.message.clone().unwrap_or_default()),
    );
    obj.insert("keyframes".into(), json!(r.keyframes));
    if r.ok {
        obj.insert(
            "name".into(),
            r.name.clone().map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert("count".into(), json!(r.count));
        obj.insert("cached".into(), Value::Bool(r.cached));
        obj.insert("probeMs".into(), json!(r.probe_ms));
    }
    if r.retry_ms != 0 {
        obj.insert("retryMs".into(), json!(r.retry_ms));
    }
    Value::Object(obj)
}

// keyframe cache and background worker registry

struct TrimKeyframeCacheEntry {
    sig: String,
    at: Instant,
    result: KeyframeScanResult,
}

struct TrimKeyframeJob {
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    result: Mutex<Option<KeyframeScanResult>>,
}

fn keyframe_cache() -> &'static Mutex<HashMap<String, TrimKeyframeCacheEntry>> {
    static C: OnceLock<Mutex<HashMap<String, TrimKeyframeCacheEntry>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn keyframe_jobs() -> &'static Mutex<HashMap<String, Arc<TrimKeyframeJob>>> {
    static J: OnceLock<Mutex<HashMap<String, Arc<TrimKeyframeJob>>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(HashMap::new()))
}

fn keyframe_file(cache_key: &str, cache_sig: &str) -> PathBuf {
    let input = format!("{cache_key}|{cache_sig}|keyframes");
    let digest = clip_util::sha1_digest(input.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    file_util::clip_cache_kind_dir("keyframes").join(format!("{hex}.json"))
}

fn write_keyframe_file(cache_key: &str, cache_sig: &str, result: &KeyframeScanResult) {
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

fn read_keyframe_file(cache_key: &str, cache_sig: &str) -> Option<KeyframeScanResult> {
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

fn save_trim_keyframe_cache(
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

fn get_trim_keyframe_cache(cache_key: &str, cache_sig: &str) -> Option<KeyframeScanResult> {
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

fn poll_keyframe_job(job: &TrimKeyframeJob) -> KeyframeScanResult {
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
                keyframe_jobs().lock().unwrap_or_else(|e| e.into_inner()).remove(&jk);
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

fn frame_rate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(\d{1,6})/(\d{1,6})\z").unwrap())
}

// a frame rate the way ffprobe writes it, a ratio of two whole numbers; None when it is not one or is not a rate a video has
fn valid_frame_rate(raw: Option<&str>) -> Option<String> {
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
    if width < 16 || height < 16 || !(duration > 0.0) {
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
fn speed_filter(video_speed: f64) -> String {
    format!("setpts=(PTS-STARTPTS)/{}", file_util::fmt_num(video_speed, 6))
}

// the filters the video of a plain or planned save goes through: its speed first, then whatever is drawn over it; None when there are none
fn video_chain(video_speed: f64, video_tail: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    if (video_speed - 1.0).abs() > 1e-6 {
        parts.push(speed_filter(video_speed));
    }
    if let Some(tail) = video_tail {
        parts.push(tail.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

// the audio part of a trim command that has no plan: a clip with one audio track is left to ffmpeg as before and a clip with several keeps them all; a video at another speed takes its audio along, which cannot be a stream copy
pub(crate) fn add_audio_args(
    argv: &mut Vec<String>,
    audio_count: usize,
    remove_audio: bool,
    video_speed: f64,
) {
    if remove_audio {
        argv.push("-an".into());
        return;
    }
    if audio_count > 1 {
        argv.extend(["-map".into(), "0:v:0".into(), "-map".into(), "0:a".into()]);
    }
    if audio_count > 0 && (video_speed - 1.0).abs() > 1e-6 {
        let tempo = audio_plan::tempo_chain(video_speed);
        let chain = tempo.strip_prefix(',').unwrap_or(&tempo).to_string();
        argv.extend([
            "-af".into(),
            chain,
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "160k".into(),
        ]);
        return;
    }
    argv.extend(["-c:a".into(), "copy".into()]);
}

// the audio part of a trim command that has a plan: the audio is cut together by the filter graph from a second read of the source, which is not seeked, so the plan can use any time of the source; the video comes from the first read, and when it plays at another speed its filter is part of the same graph
pub(crate) fn add_plan_args(
    argv: &mut Vec<String>,
    rendering: Option<&AudioRendering>,
    video_speed: f64,
    video_tail: Option<&str>,
) {
    let chain = video_chain(video_speed, video_tail);
    let Some(rendering) = rendering else {
        argv.extend(["-map".into(), "0:v:0".into()]);
        if let Some(c) = chain {
            argv.extend(["-vf".into(), c]);
        }
        argv.push("-an".into());
        return;
    };
    let graph = match &chain {
        Some(c) => format!("[0:v:0]{c}[vout];{}", rendering.graph),
        None => rendering.graph.clone(),
    };
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        if chain.is_some() {
            "[vout]".into()
        } else {
            "0:v:0".into()
        },
    ]);
    for map in &rendering.maps {
        argv.extend(["-map".into(), map.clone()]);
    }
    argv.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]);
    for (k, name) in rendering.names.iter().enumerate() {
        argv.extend([format!("-metadata:s:a:{k}"), format!("handler_name={name}")]);
    }
}

pub(crate) fn plan_reads(
    composed: bool,
    audio_count: usize,
    source_path: &Path,
    import_args: &[String],
) -> Vec<String> {
    let mut reads = Vec::new();
    if !composed && audio_count > 0 {
        reads.extend(["-i".into(), source_path.to_string_lossy().into_owned()]);
    }
    reads.extend(import_args.iter().cloned());
    reads
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_graph(
    look: Option<&str>,
    layers: Option<&LayerPlan>,
    first_layer_input: usize,
    width: i32,
    height: i32,
    subtitles: Option<&str>,
    frame_flt: Option<&str>,
    output: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let mut steps = Vec::new();
    let mut label = "[vout]".to_string();
    if let Some(f) = frame_flt {
        steps.push(format!("{label}{f}[vframe]"));
        label = "[vframe]".into();
    }
    if let Some(lk) = look {
        steps.push(format!("{label}{lk}[vlook]"));
        label = "[vlook]".into();
    }
    if let Some(ly) = layers {
        steps.push(ly.graph(first_layer_input, &label, "[vlayers]", width, height)?);
        label = "[vlayers]".into();
    }
    if let Some(sub) = subtitles {
        steps.push(format!("{label}{sub}[vfinal]"));
        label = "[vfinal]".into();
    }
    if let Some(out) = output {
        steps.push(format!("{label}{out}[vrender]"));
        label = "[vrender]".into();
    }
    let graph = if steps.is_empty() {
        None
    } else {
        Some(steps.join(";"))
    };
    Ok((graph, label))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn screenshot_args(
    plan: &VideoPlan,
    info: &SourceInfo,
    mut speed: f64,
    frame_time: f64,
    source_path: &Path,
    look: Option<&str>,
    layers: Option<&LayerPlan>,
    subtitles: Option<&str>,
    frame_flt: Option<&str>,
    aspect: &str,
) -> Result<Vec<String>, String> {
    let n = |x: f64| file_util::fmt_num(x, 6);
    let rate = info.frame_rate();
    let t = frame_time - plan.start;
    let mut argv: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    let mut inputs = 0usize;
    let video = if let Some(piece) = plan.piece_at(frame_time, speed) {
        speed = piece.rate(speed);
        let a = piece.at.max(plan.start);
        let src_a = piece.src_start + (a - piece.at) * speed;
        let k = (((frame_time - a) * rate + 1e-6).floor() - (0.5 * rate).ceil()).max(0.0);
        let seek_at = a + k / rate;
        let seek_src = src_a + (seek_at - a) * speed;
        let p_str = piece
            .path
            .as_deref()
            .unwrap_or(source_path)
            .to_string_lossy()
            .into_owned();
        argv.extend(["-ss".into(), n(seek_src), "-i".into(), p_str]);
        inputs = 1;
        let stretch = if (speed - 1.0).abs() > 1e-6 {
            format!("setpts=(PTS-STARTPTS)/{}", n(speed))
        } else {
            "setpts=PTS-STARTPTS".to_string()
        };
        let piece_look = match &piece.look {
            Some(lk) => format!(",{}", lk.filter(info.width, info.height)?),
            None => String::new(),
        };
        let fit_str = if piece.path.is_none() {
            String::new()
        } else {
            video_plan::fit(info)
        };
        format!(
            "[0:v:0]{stretch}{fit_str}{piece_look},fps={},setsar=1,format=yuv420p,setpts=PTS+{}/TB[vout]",
            info.fps,
            n(seek_at - plan.start)
        )
    } else {
        format!(
            "color=c=black:s={}x{}:r={}:d={},setsar=1,format=yuv420p,setpts=PTS+{}/TB[vout]",
            info.width,
            info.height,
            info.fps,
            n(2.0 / rate),
            n(t)
        )
    };
    let shown_owned = layers.map(|l| l.at_frame(t)).filter(|l| l.count() > 0);
    if let Some(ref shown) = shown_owned {
        argv.extend(shown.inputs());
    }
    let (sw, sh) = if frame_flt.is_some() {
        frame::size(aspect, info.width, info.height)?
    } else {
        (info.width, info.height)
    };
    let (finish, label) = finish_graph(
        look,
        shown_owned.as_ref(),
        inputs,
        sw,
        sh,
        subtitles,
        frame_flt,
        None,
    )?;
    let mut graph = video;
    if let Some(fin) = finish {
        graph.push(';');
        graph.push_str(&fin);
    }
    graph.push(';');
    graph.push_str(&format!(
        "{label}trim=start={}[shot]",
        n((t - 0.5 / rate).max(0.0))
    ));
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        "[shot]".into(),
        "-an".into(),
    ]);
    Ok(argv)
}

fn add_composed_args(
    argv: &mut Vec<String>,
    mut video_graph: String,
    rendering: Option<&AudioRendering>,
    finish: Option<&str>,
    final_label: &str,
) {
    if let Some(fin) = finish {
        video_graph.push(';');
        video_graph.push_str(fin);
    }
    let graph = match rendering {
        Some(r) => format!("{video_graph};{}", r.graph),
        None => video_graph,
    };
    argv.extend([
        "-filter_complex".into(),
        graph,
        "-map".into(),
        final_label.to_string(),
    ]);
    let Some(rendering) = rendering else {
        argv.push("-an".into());
        return;
    };
    for map in &rendering.maps {
        argv.extend(["-map".into(), map.clone()]);
    }
    argv.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]);
    for (k, name) in rendering.names.iter().enumerate() {
        argv.extend([format!("-metadata:s:a:{k}"), format!("handler_name={name}")]);
    }
}

struct DirCleanupGuard(Option<PathBuf>);

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take()
            && dir.exists()
            && let Err(e) = fs::remove_dir_all(&dir)
        {
            log::write(&format!("Trim subtitles cleanup: {e}"));
        }
    }
}

fn fail_trim(message: String) -> TrimResult {
    TrimResult {
        ok: false,
        message: Some(message),
        ..Default::default()
    }
}

// builds ffmpeg argv for a fast stream-copy trim
pub(crate) fn build_fast_trim_argv(
    source_path: &Path,
    start_str: &str,
    dur_str: &str,
    has_plan: bool,
    audio_count: usize,
    remove_audio: bool,
    video_speed: f64,
    import_args: &[String],
    planned: Option<&AudioRendering>,
    out_path: &Path,
) -> Vec<String> {
    let mut argv = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        start_str.to_string(),
        "-i".into(),
        source_path.to_string_lossy().into_owned(),
    ];
    if has_plan {
        argv.extend(plan_reads(false, audio_count, source_path, import_args));
    }
    argv.extend(["-t".into(), dur_str.to_string(), "-c:v".into(), "copy".into()]);
    if has_plan {
        add_plan_args(&mut argv, planned, video_speed, None);
    } else {
        add_audio_args(&mut argv, audio_count, remove_audio, 1.0);
    }
    argv.extend([
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-y".into(),
        out_path.to_string_lossy().into_owned(),
    ]);
    argv
}

// builds ffmpeg argv for a plain precise cut with optional keyframe read seek
pub(crate) fn build_plain_precise_head(
    source_path: &Path,
    start_str: &str,
    dur_str: &str,
    seek_us: Option<i64>,
) -> Vec<String> {
    let src = source_path.to_string_lossy().into_owned();
    match seek_us {
        None => vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            src,
            "-ss".into(),
            start_str.to_string(),
            "-t".into(),
            dur_str.to_string(),
        ],
        Some(us) => {
            let cut_us = video_plan::parse_micros(start_str);
            vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-ss".into(),
                video_plan::format_micros(us),
                "-i".into(),
                src,
                "-ss".into(),
                video_plan::format_micros(cut_us - us),
                "-t".into(),
                dur_str.to_string(),
            ]
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn invoke_clip_trim(
    source_name: &str,
    start_sec: f64,
    end_sec: f64,
    mode_raw: &str,
    mut precise: bool,
    mut remove_audio: bool,
    mut audio_edit: Option<&Value>,
    video_speed: f64,
    video_edit: Option<&Value>,
    subtitle_edit: Option<&Value>,
    look_edit: Option<&Value>,
    layer_edit: Option<&Value>,
    aspect: &str,
    mut frame_time: f64,
    render: RenderOptions,
    picture_scale: f64,
    picture_rotation: f64,
) -> TrimResult {
    if !render.is_valid() {
        return fail_trim(locales::message("editor.badRenderSettings", &[]));
    }
    if !frame::is_valid(aspect) {
        return fail_trim(locales::message("editor.unknownAspectRatio", &[]));
    }
    let screenshot = mode_raw.eq_ignore_ascii_case("screenshot");
    if picture_scale.is_nan()
        || picture_rotation.is_nan()
        || !(limits::PICTURE_SCALE_MIN..=limits::PICTURE_SCALE_MAX).contains(&picture_scale)
        || !(-180.0..=180.0).contains(&picture_rotation)
    {
        return fail_trim(locales::message("editor.invalidVideoTransform", &[]));
    }
    let transformed = picture_scale != 1.0 || picture_rotation != 0.0;
    let framed = aspect != "original" || transformed;
    if screenshot {
        if !frame_time.is_finite() || frame_time < 0.0 || video_edit.is_none() {
            return fail_trim(locales::message("editor.badScreenshotTimeOrVideoEdit", &[]));
        }
        remove_audio = true;
        audio_edit = None;
    }
    if !video_speed.is_finite() || !limits::video_speed_valid(video_speed) {
        return fail_trim(locales::message("editor.badSpeed", &[]));
    }
    let retimed = (video_speed - 1.0).abs() > 1e-6;
    let mut composed = video_edit.is_some();
    let subtitled = subtitle_edit.is_some();
    let looked = look_edit.is_some();
    let layered = layer_edit.is_some();
    if layered && !composed {
        return fail_trim(locales::message("editor.layersNeedTheVideoOfThe", &[]));
    }
    if retimed || composed || subtitled || looked || layered || framed || screenshot || render.any() {
        precise = true;
    }
    if !start_sec.is_finite() || !end_sec.is_finite() || end_sec > 604_800.0 {
        return fail_trim(locales::message("editor.badStartEnd", &[]));
    }
    if start_sec < 0.0 {
        return fail_trim(locales::message("editor.startMustBe0", &[]));
    }
    if end_sec <= start_sec {
        return fail_trim(locales::message("editor.endMustBeGreaterThanStart", &[]));
    }
    let duration = end_sec - start_sec;
    if duration < limits::CLIP_SECONDS_MIN {
        return fail_trim(locales::message(
            "editor.trimMustBeAtLeast0",
            &[("seconds", file_util::fmt_num(limits::CLIP_SECONDS_MIN, 3))],
        ));
    }

    let mode = if mode_raw.is_empty() {
        "copy".to_string()
    } else {
        mode_raw.to_ascii_lowercase()
    };
    if mode != "copy" && mode != "overwrite" && mode != "screenshot" {
        return fail_trim(locales::message("editor.unknownTrimMode", &[("mode", mode)]));
    }
    let overwrite = mode == "overwrite";

    let Some(source) = file_util::resolve_safe_clip_path(source_name, None) else {
        return fail_trim(locales::message("common.sourceClipNotFound", &[]));
    };
    if !source.full.is_file() {
        return fail_trim(locales::message("common.sourceClipNotFound", &[]));
    }

    let request_id = file_util::new_request_id();
    let reservation = match job_coordinator::try_reserve(
        &request_id,
        &source.name,
        &source.full,
        "trim",
        None,
        None,
    ) {
        Ok(r) => r,
        Err(busy) => return fail_trim(busy),
    };
    let cancel = reservation.cancel_flag();

    let tools = compression::get_tool_paths();
    let ffmpeg = tools
        .get("ffmpeg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ffprobe_path = tools
        .get("ffprobe")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ffmpeg.trim().is_empty() || !Path::new(&ffmpeg).is_file() {
        return fail_trim(locales::message("editor.ffmpegIsMissingOrUnavailableUse", &[]));
    }

    let ext = if screenshot {
        ".png".to_string()
    } else {
        Path::new(&source.name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default()
    };

    let mut original_size = 0u64;
    let mut orig_times: Option<(u64, u64)> = None;
    if overwrite && let Ok(meta) = fs::metadata(&source.full) {
        original_size = meta.len();
        orig_times = Some((meta.creation_time(), meta.last_write_time()));
    }

    let source_capture = clip_games::read(&source.full);
    let (out_name, temp_path, final_path): (String, PathBuf, PathBuf) = if overwrite {
        let _ = fs::create_dir_all(constants::scratch_dir());
        let tmp = constants::scratch_dir()
            .join(format!("replaykit_trim_{}{ext}", Uuid::new_v4().simple()));
        (source.name.clone(), tmp, source.full.clone())
    } else {
        let src_dir = source.full.parent().unwrap_or_else(|| Path::new("."));
        let output_folder = if screenshot {
            let root = file_util::library_root(src_dir);
            match file_util::screenshots_folder(Some(&root), true) {
                Ok(dir) => dir,
                Err(e) => return fail_trim(e),
            }
        } else {
            src_dir.to_path_buf()
        };
        let suffix = if screenshot {
            "screenshot"
        } else if precise {
            "trimmed"
        } else {
            "trimmed (fast)"
        };
        let out_n = if screenshot {
            let png_name = Path::new(&source.name)
                .with_extension("png")
                .to_string_lossy()
                .into_owned();
            get_suffixed_output_name(
                &png_name,
                suffix,
                &output_folder,
                screenshots::MAX_NAME_LENGTH,
                false,
            )
        } else {
            get_suffixed_output_name(&source.name, suffix, &output_folder, usize::MAX, true)
        };
        let Some(out_n) = out_n else {
            return fail_trim(locales::message("editor.tooManyExistingTrimOutputs", &[]));
        };
        let fin = output_folder.join(&out_n);
        let tmp = output_folder.join(format!(
            "_replaykit_trim_copy_{}{ext}",
            Uuid::new_v4().simple()
        ));
        (out_n, tmp, fin)
    };
    let out_path = temp_path.clone();
    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            if self.0.exists() {
                let _ = fs::remove_file(&self.0);
            }
        }
    }
    let _temp_guard = TempFileGuard(temp_path.clone());
    if cancel.load(Ordering::Relaxed) {
        return TrimResult {
            ok: false,
            cancelled: true,
            message: Some("Cancelled".into()),
            ..Default::default()
        };
    }

    let brings_in = audio_edit
        .and_then(|v| v.get("imports"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let mut audio_count = 0usize;
    if !screenshot && !remove_audio {
        let Some(audio) = clip_audio_tracks::read_audio_labels(&source.full) else {
            return fail_trim(if brings_in {
                locales::message("editor.audioCannotBeAddedToThis3", &[])
            } else {
                locales::message("editor.theAudioOfThisClipWas", &[])
            });
        };
        audio_count = audio.len();
    }

    let mut planned: Option<AudioRendering> = None;
    let has_plan = audio_edit.is_some() && !remove_audio && (audio_count > 0 || brings_in);
    let mut import_args: Vec<String> = Vec::new();
    let mut window_start = start_sec / video_speed;
    let mut window_end = end_sec / video_speed;
    let mut video_plan_opt: Option<VideoPlan> = None;
    let mut source_info: Option<SourceInfo> = None;
    let mut direct_video = false;
    let mut direct_read_start = 0.0;
    let mut direct_start = 0.0;
    let mut direct_end = 0.0;

    if composed {
        if audio_count > 0 && !remove_audio && audio_edit.is_none() {
            return fail_trim(locales::message("editor.theAudioOfThisClipWas", &[]));
        }
        let Some(info) = probe_video(&source.full) else {
            return fail_trim(locales::message("editor.theVideoOfTheClipCould", &[]));
        };
        let vp = match VideoPlan::parse(video_edit.unwrap(), video_speed, info.duration) {
            Ok(p) => p,
            Err(e) => return fail_trim(e),
        };
        window_start = vp.start;
        window_end = vp.end;
        if !layered
            && !screenshot
            && video_speed == 1.0
            && info.pixel_format == "yuv420p"
            && info.sample_aspect == "1:1"
            && info.constant_frame_rate
            && let Some((ds, de)) = vp.try_direct_range()
            && (ds - start_sec).abs() <= 0.000501
            && (de - end_sec).abs() <= 0.000501
        {
            composed = false;
            direct_video = true;
            direct_start = ds;
            direct_end = de;
            direct_read_start = (ds - 1.0).max(0.0);
        }
        source_info = Some(info);
        video_plan_opt = Some(vp);
    }

    let mut composed_seek: Option<i64> = None;
    if composed
        && !screenshot
        && let Some(ref vp) = video_plan_opt
        && let Some((span_first, span_last)) = vp.source_span(video_speed)
    {
        composed_seek = trim_seek::find(
            &ffprobe_path,
            &source.full,
            (span_first * 1_000_000.0).round() as i64,
            (span_last * 1_000_000.0).round() as i64,
            Some(&cancel),
        );
    }
    if cancel.load(Ordering::Relaxed) {
        return TrimResult {
            ok: false,
            cancelled: true,
            message: Some("Cancelled".into()),
            ..Default::default()
        };
    }
    let audio_apart = !composed || composed_seek.is_some();

    if screenshot && (frame_time < window_start || frame_time >= window_end) {
        return fail_trim(locales::message("editor.theScreenshotTimeIsOutsideThe", &[]));
    }
    if screenshot {
        let fps = source_info.as_ref().unwrap().frame_rate();
        let last = (((window_end - window_start) * fps).ceil() - 1.0).max(0.0);
        frame_time = window_start + ((frame_time - window_start) * fps).floor().min(last) / fps;
    }

    let mut frame_filter: Option<String> = None;
    let mut frame_w = source_info.as_ref().map(|i| i.width).unwrap_or(0);
    let mut frame_h = source_info.as_ref().map(|i| i.height).unwrap_or(0);
    if framed {
        if source_info.is_none() {
            source_info = probe_video(&source.full);
        }
        let Some(ref info) = source_info else {
            return fail_trim(locales::message("editor.theVideoOfTheClipCould", &[]));
        };
        let mut ff = match frame::filter(aspect, info.width, info.height) {
            Ok(f) => f,
            Err(e) => return fail_trim(e),
        };
        if transformed {
            let scale = file_util::fmt_num(picture_scale, 6);
            let angle = file_util::fmt_num(picture_rotation * std::f64::consts::PI / 180.0, 8);
            let (w, h) = (info.width, info.height);
            let mut picture = format!("scale=max(2\\,trunc(iw*{scale}/2)*2):max(2\\,trunc(ih*{scale}/2)*2)");
            if picture_rotation != 0.0 {
                picture.push_str(&format!(
                    ",rotate={angle}:ow=ceil(rotw({angle})/2)*2:oh=ceil(roth({angle})/2)*2:c=black"
                ));
            }
            picture.push_str(&format!(
                ",pad=max(iw\\,{w}):max(ih\\,{h}):(ow-iw)/2:(oh-ih)/2:black,crop={w}:{h}:(iw-ow)/2:(ih-oh)/2"
            ));
            ff = match ff {
                None => Some(picture),
                Some(existing) => Some(format!("{picture},{existing}")),
            };
        }
        frame_filter = ff;
        match frame::size(aspect, info.width, info.height) {
            Ok((w, h)) => {
                frame_w = w;
                frame_h = h;
            }
            Err(e) => return fail_trim(e),
        }
    }

    if has_plan {
        let plan = match AudioPlan::parse(audio_edit.unwrap(), audio_count as i32) {
            Ok(p) => p,
            Err(e) => return fail_trim(e),
        };
        let mut import_inputs: HashMap<i32, usize> = HashMap::new();
        let mut next_input = if !audio_apart {
            1
        } else if audio_count > 0 {
            2
        } else {
            1
        };
        for import in &plan.imports {
            let Some(import_file) = audio_imports::path_for(&import.id) else {
                return fail_trim(locales::message("editor.anAudioFileAddedInThe", &[]));
            };
            import_args.extend(["-i".into(), import_file.to_string_lossy().into_owned()]);
            import_inputs.insert(import.src, next_input);
            next_input += 1;
        }
        let sample_rates = file_util::mp4_audio_sample_rates(&source.full);
        planned = plan.build(
            window_start,
            window_end,
            if audio_apart { 1 } else { 0 },
            &sample_rates,
            &import_inputs,
        );
    }

    let mut subtitle_guard = DirCleanupGuard(None);
    let mut video_tail: Option<String> = None;
    let mut subtitle_filter: Option<String> = None;
    let mut layer_plan: Option<LayerPlan> = None;
    if layered {
        match LayerPlan::parse(layer_edit.unwrap(), window_end - window_start) {
            Ok(lp) => layer_plan = Some(lp),
            Err(e) => return fail_trim(e),
        }
    }

    let mut look_filter: Option<String> = None;
    let mut look_temporal = false;
    if looked {
        let look_plan = match VideoLook::parse(look_edit.unwrap()) {
            Ok(l) => l,
            Err(e) => return fail_trim(e),
        };
        look_temporal = look_plan.temporal();
        if source_info.is_none() {
            source_info = probe_video(&source.full);
        }
        let Some(ref info) = source_info else {
            return fail_trim(locales::message("editor.theVideoOfTheClipCould", &[]));
        };
        if !framed {
            frame_w = info.width;
            frame_h = info.height;
        }
        match look_plan.filter(frame_w, frame_h) {
            Ok(f) => look_filter = Some(f),
            Err(e) => return fail_trim(e),
        }
    }

    if subtitled {
        let out_dur = if video_plan_opt.is_some() {
            window_end - window_start
        } else {
            duration / video_speed
        };
        let mut burn = match SubtitleBurn::parse(subtitle_edit.unwrap(), out_dur) {
            Ok(b) => b,
            Err(e) => return fail_trim(e),
        };
        if burn.count() > 0 {
            if !framed {
                let sz = source_info.clone().or_else(|| probe_video(&source.full));
                if let Some(s) = sz {
                    frame_w = s.width;
                    frame_h = s.height;
                }
            }
            let dir = constants::scratch_dir().join(format!("subs-{}", Uuid::new_v4().simple()));
            if let Err(e) = fs::create_dir_all(&dir) {
                return fail_trim(e.to_string());
            }
            subtitle_guard.0 = Some(dir.clone());
            let source_timed = if !composed && !direct_video && !has_plan && !retimed {
                start_sec
            } else {
                0.0
            };
            if let Err(e) = burn.write(&dir, frame_w, frame_h, source_timed) {
                return fail_trim(e);
            }
            let flt = burn.filter();
            video_tail = Some(flt.clone());
            subtitle_filter = Some(flt);
        }
    }

    if let Some(ref lf) = look_filter {
        video_tail = match video_tail {
            Some(vt) => Some(format!("{lf},{vt}")),
            None => Some(lf.clone()),
        };
    }
    if !composed && let Some(ref ff) = frame_filter {
        video_tail = match video_tail {
            Some(vt) => Some(format!("{ff},{vt}")),
            None => Some(ff.clone()),
        };
    }

    let mut render_filter: Option<String> = None;
    if render.any() && !screenshot {
        if frame_w <= 0 || frame_h <= 0 {
            if source_info.is_none() {
                source_info = probe_video(&source.full);
            }
            let Some(ref info) = source_info else {
                return fail_trim(locales::message("editor.theVideoOfTheClipCould", &[]));
            };
            frame_w = info.width;
            frame_h = info.height;
        }
        render_filter = render.filter(frame_w, frame_h);
        if !composed && let Some(ref rf) = render_filter {
            video_tail = match video_tail {
                Some(vt) => Some(format!("{vt},{rf}")),
                None => Some(rf.clone()),
            };
        }
    }

    if direct_video {
        let info = source_info.as_ref().unwrap();
        let normalize = format!(
            "trim=start={}:end={},setpts=PTS-STARTPTS,fps={},setsar=1,format=yuv420p",
            file_util::fmt_num(direct_start - direct_read_start, 6),
            file_util::fmt_num(direct_end - direct_read_start, 6),
            info.fps
        );
        video_tail = match video_tail {
            Some(vt) => Some(format!("{normalize},{vt}")),
            None => Some(normalize),
        };
    }

    let start_str = format!("{start_sec:.3}");
    let dur_str = format!("{duration:.3}");
    let out_dur = if video_plan_opt.is_some() {
        window_end - window_start
    } else {
        duration / video_speed
    };
    let out_dur_str = format!("{out_dur:.3}");
    let out_path_str = out_path.to_string_lossy().into_owned();

    let mut argv: Vec<String>;
    let mut encoder: Option<EditEncoder> = None;

    if screenshot {
        let mut shot_argv = match screenshot_args(
            video_plan_opt.as_ref().unwrap(),
            source_info.as_ref().unwrap(),
            video_speed,
            frame_time,
            &source.full,
            look_filter.as_deref(),
            layer_plan.as_ref(),
            subtitle_filter.as_deref(),
            frame_filter.as_deref(),
            aspect,
        ) {
            Ok(a) => a,
            Err(e) => return fail_trim(e),
        };
        let enc = EditEncoder {
            name: "png".into(),
            args: vec!["-c:v".into(), "png".into()],
            hardware: false,
        };
        shot_argv.extend(enc.args.iter().cloned());
        shot_argv.extend([
            "-frames:v".into(),
            "1".into(),
            "-update".into(),
            "1".into(),
            "-y".into(),
            out_path_str.clone(),
        ]);
        encoder = Some(enc);
        argv = shot_argv;
    } else if precise {
        let mut first_layer_input = 0usize;
        let mut first_other_input = 0usize;
        if composed {
            let vp = video_plan_opt.as_ref().unwrap();
            argv = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            if let Some(seek_us) = composed_seek {
                argv.extend(["-ss".into(), video_plan::format_micros(seek_us)]);
            }
            argv.extend(["-i".into(), source.full.to_string_lossy().into_owned()]);
            argv.extend(plan_reads(
                !(audio_apart && has_plan),
                audio_count,
                &source.full,
                &import_args,
            ));
            if let Some(ref lp) = layer_plan {
                first_layer_input = argv.iter().filter(|a| a.as_str() == "-i").count();
                argv.extend(lp.inputs());
            }
            first_other_input = argv.iter().filter(|a| a.as_str() == "-i").count();
            for other in &vp.other_clips {
                argv.extend(["-i".into(), other.to_string_lossy().into_owned()]);
            }
            argv.extend(["-t".into(), out_dur_str.clone()]);
        } else if has_plan || direct_video {
            let read_start = if direct_video {
                file_util::fmt_num(direct_read_start, 6)
            } else {
                start_str.clone()
            };
            argv = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-ss".into(),
                read_start,
                "-i".into(),
                source.full.to_string_lossy().into_owned(),
            ];
            if has_plan {
                argv.extend(plan_reads(composed, audio_count, &source.full, &import_args));
            }
            argv.extend(["-t".into(), out_dur_str.clone()]);
        } else if retimed {
            argv = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-ss".into(),
                start_str.clone(),
                "-i".into(),
                source.full.to_string_lossy().into_owned(),
                "-t".into(),
                out_dur_str.clone(),
            ];
        } else {
            let cut_at_us = video_plan::parse_micros(&start_str);
            let dur_us = video_plan::parse_micros(&dur_str);
            let seek = if subtitle_filter.is_none() && render.fps == 0 && !look_temporal {
                trim_seek::find(
                    &ffprobe_path,
                    &source.full,
                    cut_at_us,
                    cut_at_us + dur_us,
                    Some(&cancel),
                )
            } else {
                None
            };
            argv = build_plain_precise_head(&source.full, &start_str, &dur_str, seek);
        }

        let mut enc = pick_edit_encoder(&ext);
        if render.bitrate_kbps > 0 {
            enc.set_bitrate(render.bitrate_kbps);
        }
        argv.extend(enc.args.iter().cloned());

        let src_bps = if render.bitrate_kbps > 0 {
            0
        } else if source_info.as_ref().is_some_and(|i| i.bitrate > 0) {
            source_info.as_ref().unwrap().bitrate
        } else {
            get_video_bitrate_per_sec(&source.full)
        };
        if render.bitrate_kbps > 0 {
            log::write(&format!("Trim rate: {}k from the render settings", render.bitrate_kbps));
        } else if src_bps > 0 {
            let kbps = ((src_bps as f64 / 1000.0).floor() as i64).max(200);
            argv.extend([
                "-maxrate".into(),
                format!("{kbps}k"),
                "-bufsize".into(),
                format!("{}k", kbps * 2),
            ]);
            log::write(&format!("Trim cap: source={src_bps} bps, maxrate={kbps}k"));
        } else {
            log::write("Trim cap: source bitrate unknown, leaving CRF unconstrained");
        }

        if composed {
            let vp = video_plan_opt.as_ref().unwrap();
            let info = source_info.as_ref().unwrap();
            let video_graph = match vp.build_graph(
                0,
                first_other_input,
                video_speed,
                info,
                composed_seek.unwrap_or(0),
            ) {
                Ok(g) => g,
                Err(e) => return fail_trim(e),
            };
            let w = if frame_w > 0 { frame_w } else { info.width };
            let h = if frame_h > 0 { frame_h } else { info.height };
            let (fin, final_label) = match finish_graph(
                look_filter.as_deref(),
                layer_plan.as_ref(),
                first_layer_input,
                w,
                h,
                subtitle_filter.as_deref(),
                frame_filter.as_deref(),
                render_filter.as_deref(),
            ) {
                Ok(pair) => pair,
                Err(e) => return fail_trim(e),
            };
            add_composed_args(
                &mut argv,
                video_graph,
                planned.as_ref(),
                fin.as_deref(),
                &final_label,
            );
        } else if has_plan {
            add_plan_args(&mut argv, planned.as_ref(), video_speed, video_tail.as_deref());
        } else {
            if let Some(chain) = video_chain(video_speed, video_tail.as_deref()) {
                argv.extend(["-vf".into(), chain]);
            }
            add_audio_args(&mut argv, audio_count, remove_audio, video_speed);
        }

        // a new encode is not the compressed file any more, so the hidden compress marker that ffmpeg would copy over from the source is left out
        argv.extend([
            "-metadata".into(),
            "comment=".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-movflags".into(),
            "+faststart".into(),
            "-y".into(),
            out_path_str.clone(),
        ]);
        encoder = Some(enc);
    } else {
        argv = build_fast_trim_argv(
            &source.full,
            &start_str,
            &dur_str,
            has_plan,
            audio_count,
            remove_audio,
            video_speed,
            &import_args,
            planned.as_ref(),
            &out_path,
        );
    }

    let output_us = ((if screenshot { 0.0 } else { out_dur }) * 1_000_000.0).max(1.0);
    let mut last_percent = 0i32;
    argv.splice(
        3..3,
        [
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-stats_period".into(),
            "0.25".into(),
        ],
    );
    file_util::set_upload_state(
        &request_id,
        JobUpdate {
            phase: Some("starting"),
            ..Default::default()
        },
    );
    log::write(&format!(
        "Trim ({mode}, precise={precise}, removeAudio={remove_audio}): {ffmpeg} {}",
        argv.join(" ")
    ));

    let run_res = compression::invoke_native_progress(
        &ffmpeg,
        &argv,
        |line| {
            if let Some(rest) = line.strip_prefix("out_time_us=")
                && let Ok(us) = rest.parse::<f64>()
                && us > 0.0
                && us.is_finite()
            {
                let pct = (2.0 + 94.0 * (us / output_us).min(1.0)).floor() as i32;
                if pct != last_percent {
                    last_percent = pct;
                    file_util::set_upload_state(
                        &request_id,
                        JobUpdate {
                            phase: Some("encoding"),
                            percent: Some(pct),
                            ..Default::default()
                        },
                    );
                }
            }
        },
        Some(&cancel),
        2 * 60 * 60 * 1000,
        subtitle_guard.0.as_deref(),
    );

    match run_res {
        Ok(res) if res.exit_code != 0 => {
            let combined = res.output.join("\n");
            let msg: String = if combined.chars().count() > 400 {
                format!("{}...", combined.chars().take(400).collect::<String>())
            } else {
                combined
            };
            let _ = fs::remove_file(&out_path);
            let hint = match encoder.as_ref() {
                Some(enc) if enc.hardware => format!(
                    " {}",
                    locales::message(
                        "editor.encodedByEncoderSettingsVideoEditor",
                        &[("encoder", enc.name.clone())],
                    )
                ),
                _ => String::new(),
            };
            return fail_trim(format!(
                "{}{hint}",
                locales::message(
                    "editor.ffmpegTrimFailedExitCodeError",
                    &[("code", res.exit_code.to_string()), ("error", msg)],
                )
            ));
        }
        Ok(_) => {}
        Err(e) if cancel.load(Ordering::Relaxed) || e == "Cancelled" => {
            let _ = fs::remove_file(&out_path);
            return TrimResult {
                ok: false,
                cancelled: true,
                message: Some("Cancelled".into()),
                ..Default::default()
            };
        }
        Err(e) => {
            let _ = fs::remove_file(&out_path);
            return fail_trim(locales::message("editor.trimFailedError", &[("error", e)]));
        }
    }

    let out_len = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
    if !out_path.is_file() || out_len == 0 {
        let _ = fs::remove_file(&out_path);
        return fail_trim(locales::message("editor.ffmpegOutputMissing", &[]));
    }

    file_util::set_upload_state(
        &request_id,
        JobUpdate {
            phase: Some("finishing"),
            percent: Some(98),
            ..Default::default()
        },
    );

    if !overwrite {
        if final_path.exists() {
            let _ = fs::remove_file(&temp_path);
            return fail_trim(locales::message("editor.aClipWithThatOutputName", &[]));
        }
        let commit_res = job_coordinator::commit(&request_id, || {
            if screenshot {
                let src_dir = source.full.parent().unwrap_or_else(|| Path::new("."));
                file_util::screenshots_folder(Some(&file_util::library_root(src_dir)), false)?;
            }
            // re-check inside commit so a concurrently created file is never silently clobbered
            if final_path.exists() {
                return Err(locales::message("editor.aClipWithThatOutputName", &[]));
            }
            fs::rename(&temp_path, &final_path).map_err(|e| e.to_string())
        });
        if let Err(e) = commit_res {
            let _ = fs::remove_file(&temp_path);
            if cancel.load(Ordering::Relaxed) || e == "Cancelled" {
                return TrimResult {
                    ok: false,
                    cancelled: true,
                    message: Some("Cancelled".into()),
                    ..Default::default()
                };
            }
            return fail_trim(locales::message(
                "editor.couldNotPublishTrimmedCopyError",
                &[("error", e)],
            ));
        }
    } else {
        let written_ft = orig_times.map(|(_, w)| w).unwrap_or(0);
        let prev_identity = match file_util::replace_clip_file(
            &request_id,
            &temp_path,
            &source.full,
            original_size,
            written_ft,
            None,
        ) {
            Ok(id) => {
                let _ = fs::remove_file(&temp_path);
                id
            }
            Err(e) => {
                let _ = fs::remove_file(&temp_path);
                if cancel.load(Ordering::Relaxed) || e == "Cancelled" {
                    return TrimResult {
                        ok: false,
                        cancelled: true,
                        message: Some("Cancelled".into()),
                        ..Default::default()
                    };
                }
                return fail_trim(locales::message(
                    "common.couldNotReplaceOriginalError",
                    &[("error", e)],
                ));
            }
        };
        if let Some((created_ft, written_ft)) = orig_times {
            match file_util::restore_file_times_utc(&source.full, created_ft, written_ft) {
                Ok(()) => log::write(&format!("Trim overwrite: timestamps restored on {}", source.name)),
                Err(e) => log::write(&format!("Trim overwrite: timestamp restore failed: {e}")),
            }
        }
        if !source.root.as_os_str().is_empty() {
            file_util::follow_link(&source.root, &source.full, prev_identity.as_deref());
        }
    }

    clip_games::rendered(
        &source.full,
        &final_path,
        video_plan_opt.as_ref(),
        start_sec,
        end_sec,
        video_speed,
        screenshot,
        frame_time,
        source_capture.as_ref(),
        layer_plan.as_ref(),
    );
    if overwrite {
        drafts::forget(&source.full);
    }
    if overwrite && precise {
        file_util::clear_compressed(&source.root, &source.name);
    }
    file_util::invalidate_clips_cache();

    TrimResult {
        ok: true,
        cancelled: false,
        message: None,
        name: Some(out_name),
        source_name: Some(source.name),
        mode: Some(mode),
        precise,
        remove_audio,
        start_sec,
        end_sec,
        duration_sec: if video_plan_opt.is_some() {
            window_end - window_start
        } else {
            duration
        },
    }
}

pub fn set_file_clipboard(source_name: &str) -> TrimResult {
    let Some(source) = file_util::resolve_safe_clip_path(source_name, None) else {
        return fail_trim(locales::message("common.sourceClipNotFound", &[]));
    };
    if !source.full.is_file() {
        return fail_trim(locales::message("common.sourceClipNotFound", &[]));
    }
    if win32::clipboard_set_file_drop(&[source.full]) {
        TrimResult {
            ok: true,
            name: Some(source.name),
            ..Default::default()
        }
    } else {
        fail_trim(locales::message(
            "common.clipboardCopyFailedError",
            &[("error", "OpenClipboard failed".into())],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_options_validation_size_and_filter() {
        let def = RenderOptions::default();
        assert!(!def.any());
        assert!(def.is_valid());
        assert_eq!(def.filter(1920, 1080), None);

        let hd = RenderOptions {
            height: 720,
            fps: 60,
            bitrate_kbps: 8000,
        };
        assert!(hd.any());
        assert!(hd.is_valid());
        assert_eq!(hd.size(1920, 1080), (1280, 720));
        assert_eq!(
            hd.filter(1920, 1080).as_deref(),
            Some("scale=1280:720:flags=lanczos,setsar=1,fps=60")
        );
        // portrait source scales short side (width) to 720
        assert_eq!(hd.size(1080, 1920), (720, 1280));

        let bad_height = RenderOptions {
            height: 480,
            fps: 60,
            bitrate_kbps: 0,
        };
        assert!(!bad_height.is_valid());

        let bad_fps = RenderOptions {
            height: 1080,
            fps: 75,
            bitrate_kbps: 0,
        };
        assert!(!bad_fps.is_valid());
    }

    #[test]
    fn edit_encoder_set_bitrate_replaces_crf_and_cq() {
        let mut sw = software_edit_encoder();
        sw.set_bitrate(5000);
        assert!(!sw.args.contains(&"-crf".to_string()));
        assert!(sw.args.windows(2).any(|w| w == ["-b:v", "5000k"]));
        assert!(sw.args.windows(2).any(|w| w == ["-maxrate", "5000k"]));
        assert!(sw.args.windows(2).any(|w| w == ["-bufsize", "10000k"]));
    }

    #[test]
    fn fast_trim_and_plain_precise_ffmpeg_args() {
        let src = Path::new(r"C:\Clips\demo.mp4");
        let out = Path::new(r"C:\Clips\out.mp4");

        let fast = build_fast_trim_argv(src, "1.500", "4.000", false, 2, false, 1.0, &[], None, out);
        assert_eq!(
            fast,
            vec![
                "-hide_banner", "-loglevel", "error",
                "-ss", "1.500", "-i", r"C:\Clips\demo.mp4",
                "-t", "4.000", "-c:v", "copy",
                "-map", "0:v:0", "-map", "0:a", "-c:a", "copy",
                "-avoid_negative_ts", "make_zero", "-y", r"C:\Clips\out.mp4",
            ]
        );

        let muted = build_fast_trim_argv(src, "0.000", "2.000", false, 1, true, 1.0, &[], None, out);
        assert!(muted.contains(&"-an".to_string()));
        assert!(!muted.contains(&"-c:a".to_string()));

        let no_seek = build_plain_precise_head(src, "5.250", "3.000", None);
        assert_eq!(
            no_seek,
            vec![
                "-hide_banner", "-loglevel", "error",
                "-i", r"C:\Clips\demo.mp4",
                "-ss", "5.250", "-t", "3.000",
            ]
        );

        let with_seek = build_plain_precise_head(src, "5.250", "3.000", Some(4_000_500));
        assert_eq!(
            with_seek,
            vec![
                "-hide_banner", "-loglevel", "error",
                "-ss", "4.0005", "-i", r"C:\Clips\demo.mp4",
                "-ss", "1.2495", "-t", "3.000",
            ]
        );
    }

    #[test]
    fn add_audio_args_retimes_with_atempo_chain() {
        let mut argv = Vec::new();
        add_audio_args(&mut argv, 1, false, 2.5);
        assert_eq!(argv, vec!["-af", "atempo=2.0,atempo=1.25", "-c:a", "aac", "-b:a", "160k"]);
    }

    #[test]
    fn finish_graph_chains_frame_look_subtitles_and_render() {
        let (graph, label) = finish_graph(
            Some("format=gbrp,hflip,format=gbrp"),
            None,
            1,
            1920,
            1080,
            Some("ass=subs.ass"),
            Some("crop=608:1080:(iw-ow)/2:(ih-oh)/2,setsar=1"),
            Some("fps=60"),
        )
        .unwrap();
        assert_eq!(label, "[vrender]");
        let g = graph.unwrap();
        assert!(g.starts_with("[vout]crop=608:1080:(iw-ow)/2:(ih-oh)/2,setsar=1[vframe];[vframe]format=gbrp,hflip,format=gbrp[vlook];[vlook]ass=subs.ass[vfinal];[vfinal]fps=60[vrender]"));
    }

    #[test]
    fn screenshot_args_builds_single_frame_graph() {
        let plan = VideoPlan::parse(
            &json!({
                "window": { "start": 0.0, "end": 5.0 },
                "pieces": [{ "at": 0.0, "srcStart": 2.0, "srcEnd": 7.0 }]
            }),
            1.0,
            10.0,
        )
        .unwrap();
        let info = SourceInfo {
            width: 1920,
            height: 1080,
            fps: "60/1".into(),
            duration: 10.0,
            pixel_format: "yuv420p".into(),
            sample_aspect: "1:1".into(),
            constant_frame_rate: true,
            bitrate: 8_000_000,
        };
        let argv = screenshot_args(
            &plan,
            &info,
            1.0,
            1.5,
            Path::new(r"C:\Clips\demo.mp4"),
            None,
            None,
            None,
            None,
            "original",
        )
        .unwrap();
        assert!(argv.contains(&"-ss".to_string()));
        assert!(argv.contains(&"-filter_complex".to_string()));
        assert!(argv.contains(&"[shot]".to_string()));
        assert!(argv.contains(&"-an".to_string()));
    }
}
