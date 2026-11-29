// where the last stretch of gameplay a clip is cut from is kept: obs holds it in memory as its replay buffer, or the plugin records it to disk in short pieces and this joins the newest of them into the clip
use crate::clips::{library, saved_clip_audio, util};
use crate::config;
use crate::games;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_request::{self, ObsResult};
use crate::pipe_client;
use crate::settings::schema;
use crate::shared_values::TEMP_LAYOUT_CLIP_BUFFER_FOLDER;
use crate::state::{constants, state};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Win32::System::SystemInformation::GetPhysicallyInstalledSystemMemory;

pub const DISK: &str = "disk";
pub const MEMORY: &str = "memory";
const MAX_SEGMENTS: usize = 500;
// a save nobody ever ends stops counting as running, the longest a join may take and then some
const SAVE_FORGET_MS: i64 = 150_000;

// the save that runs or the last one that ended, so a clips page that opens or comes back while a clip is saved still shows its card, and learns the name of the clip it waits for; the plugin numbers its saves, so a start that arrives after its save already ended cannot open it again
#[derive(Default)]
struct BufferState {
    disk_active: bool,
    retained_disk_pieces: bool,
    disk_state_at: Option<Instant>,
    disk_state_stamp: u64,
    disk_state_known: bool,
    save_id: i64,
    ended_save_id: i64,
    save_started_at: i64,
    save_ended_at: i64,
    saved_name: String,
}

fn buf_state() -> &'static Mutex<BufferState> {
    static ST: OnceLock<Mutex<BufferState>> = OnceLock::new();
    ST.get_or_init(|| {
        Mutex::new(BufferState {
            save_id: -1,
            ended_save_id: -1,
            ..Default::default()
        })
    })
}

fn save_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn disk_dir() -> PathBuf {
    constants::scratch_dir().join(TEMP_LAYOUT_CLIP_BUFFER_FOLDER)
}

// the memory sticks that are in the machine, not what windows has left after reserving some, so a 16 gb machine reads as 16; 0 when windows does not say
pub fn system_memory_gb() -> i32 {
    static GB: OnceLock<i32> = OnceLock::new();
    *GB.get_or_init(|| {
        let mut kb = 0u64;
        if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.is_ok() && kb > 0 {
            ((kb as f64) / (1024.0 * 1024.0)).round() as i32
        } else {
            0
        }
    })
}

// disk unless memory was picked; the recommended choice of older builds now reads as disk
pub fn effective_mode(settings: &Map<String, Value>) -> &'static str {
    if settings.get("recordingBuffer").and_then(Value::as_str) == Some(MEMORY) {
        MEMORY
    } else {
        DISK
    }
}

pub fn options() -> Value {
    json!([
        {
            "value": DISK,
            "label": locales::message("wizard.disk", &[]),
            "blurb": locales::message("settings.bufferDiskBlurb", &[]),
        },
        {
            "value": MEMORY,
            "label": locales::message("wizard.memory", &[]),
            "blurb": locales::message("settings.bufferMemoryBlurb", &[]),
        }
    ])
}

// the plugin says whenever its disk buffer starts, stops or stalls, and with every settings read
pub fn report_disk_state(active: bool, retained: bool, stamp: &str) {
    let sample = if stamp.is_empty() {
        0u64
    } else {
        match stamp.parse::<u64>() {
            Ok(v) if v > 0 => v,
            _ => return,
        }
    };
    let mut g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if g.disk_state_stamp != 0 {
        let ignore = if sample == 0 {
            g.disk_state_at
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(5))
        } else {
            sample <= g.disk_state_stamp
        };
        if ignore {
            return;
        }
    }
    g.disk_active = active;
    g.retained_disk_pieces = retained;
    g.disk_state_stamp = sample;
    g.disk_state_at = Some(now);
    g.disk_state_known = true;
}

// the state came from the plugin on the other end of the pipe, so it means nothing once that end is gone, and the next obs numbers its reports from the start again
pub fn forget_disk_state() {
    let mut g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
    g.disk_state_known = false;
    g.disk_state_stamp = 0;
    g.disk_state_at = None;
}

fn answer(request_type: &str, active: bool) -> ObsResult {
    ObsResult {
        ok: true,
        unavailable: false,
        message: String::new(),
        request_type: request_type.to_string(),
        code: 100,
        data: Some(json!({ "outputActive": active })),
    }
}

fn plugin_gone(request_type: &str) -> ObsResult {
    ObsResult {
        ok: false,
        unavailable: true,
        message: locales::message("clips.replaykitSObsPluginIsNot", &[]),
        request_type: request_type.to_string(),
        code: 0,
        data: None,
    }
}

// the replay buffer requests the helper sends to obs; None when obs should answer them itself
pub fn try_invoke(request_type: &str) -> Option<ObsResult> {
    if !matches!(
        request_type,
        "GetReplayBufferStatus"
            | "StartReplayBuffer"
            | "StopReplayBuffer"
            | "ToggleReplayBuffer"
            | "SaveReplayBuffer"
    ) {
        return None;
    }
    let settings = schema::read_settings();
    let mode = settings
        .as_object()
        .map(effective_mode)
        .unwrap_or(DISK);
    if mode != DISK {
        if request_type != "SaveReplayBuffer" {
            return None;
        }
        let mut status = obs_request::invoke("GetReplayBufferStatus", None, 3000);
        if !status.ok {
            status.request_type = request_type.to_string();
            return Some(status);
        }
        let active = status
            .data
            .as_ref()
            .and_then(|d| d.get("outputActive"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !active {
            return Some(ObsResult {
                ok: false,
                unavailable: false,
                request_type: request_type.to_string(),
                code: 501,
                message: locales::message("clips.clippingIsOff", &[]),
                data: None,
            });
        }
        if pipe_client::send_clip_save() {
            return Some(answer(request_type, true));
        }
        log::write("Native capture tagging unavailable; OBS handles the replay save directly.");
        return None;
    }

    let connected = state().ipc_connected.load(Ordering::Relaxed);
    let (active, can_save) = {
        let g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
        // the plugin reports every change itself, so what it said holds for as long as it is connected
        let fresh = connected && g.disk_state_known;
        (fresh && g.disk_active, fresh && (g.disk_active || g.retained_disk_pieces))
    };

    match request_type {
        "GetReplayBufferStatus" => Some(answer(request_type, active)),
        "StartReplayBuffer" => Some(if pipe_client::send_clip_buffer("on") {
            answer(request_type, true)
        } else {
            plugin_gone(request_type)
        }),
        "StopReplayBuffer" => Some(if pipe_client::send_clip_buffer("off") {
            answer(request_type, false)
        } else {
            plugin_gone(request_type)
        }),
        "ToggleReplayBuffer" => Some(if pipe_client::send_clip_buffer("toggle") {
            answer(request_type, !active)
        } else {
            plugin_gone(request_type)
        }),
        _ => {
            if !can_save {
                return Some(ObsResult {
                    ok: false,
                    unavailable: false,
                    request_type: request_type.to_string(),
                    code: 501,
                    message: locales::message("clips.clippingIsOff", &[]),
                    data: None,
                });
            }
            Some(if pipe_client::send_clip_save() {
                answer(request_type, active)
            } else {
                plugin_gone(request_type)
            })
        }
    }
}

pub fn save_status() -> Value {
    let now = util::now_unix_ms();
    let g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
    let active = g.save_started_at > 0 && g.save_ended_at == 0 && now - g.save_started_at < SAVE_FORGET_MS;
    json!({
        "active": active,
        "startedAt": g.save_started_at,
        "endedAt": g.save_ended_at,
        "name": g.saved_name,
    })
}

// the plugin says so on the clip press, before it has the pieces together
pub fn mark_save_started(id: i64) {
    let mut g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
    if id == g.ended_save_id || (id == g.save_id && g.save_ended_at == 0) {
        return;
    }
    g.save_id = id;
    g.save_started_at = util::now_unix_ms();
    g.save_ended_at = 0;
    g.saved_name.clear();
}

pub fn mark_save_ended(id: i64, name: &str) {
    let mut g = buf_state().lock().unwrap_or_else(|e| e.into_inner());
    if id == g.ended_save_id || id != g.save_id {
        return;
    }
    g.ended_save_id = id;
    g.save_ended_at = util::now_unix_ms();
    g.saved_name = name.to_string();
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

pub fn save_segments(body: &Value) -> Value {
    let id = body.get("id").and_then(Value::as_i64).unwrap_or(0);
    mark_save_started(id);
    let result = save_segments_core(body, id);
    // a save that failed ends here; one that worked already ended the moment its file was in place
    mark_save_ended(id, "");
    // the save sound already went out on the press, so a clip that did not make it says so where it stays seen
    let busy_msg = locales::message("clips.clipAlreadyBeingSaved", &[]);
    if result.get("ok").and_then(Value::as_bool) != Some(true)
        && result.get("message").and_then(Value::as_str) != Some(busy_msg.as_str())
    {
        let msg = result
            .get("message")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| locales::message("clips.theClipCouldNotBeSaved", &[]));
        let _ = notifications::add(
            "warning",
            "",
            &locales::message("clips.aClipWasNotSaved", &[]),
            &msg,
            "",
            None,
        );
    }
    result
}

// joins the newest pieces the plugin recorded into one clip of the asked length, in the clip folder under the name obs would have given it; the pieces stay where they are, since they are still the buffer
fn save_segments_core(body: &Value, id: i64) -> Value {
    let Some(segments) = body.get("segments").and_then(Value::as_array) else {
        return fail(locales::message("clips.thereIsNoBufferedVideoTo", &[]));
    };
    if segments.is_empty() || segments.len() > MAX_SEGMENTS {
        return fail(locales::message("clips.thereIsNoBufferedVideoTo", &[]));
    }
    let seconds = body.get("seconds").and_then(Value::as_i64).unwrap_or(0) as i32;
    if !(1..=3600).contains(&seconds) {
        return fail(locales::message("clips.theClipLengthIsNotValid", &[]));
    }
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    let plain_name = Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name.is_empty()
        || name.len() > 200
        || name != plain_name
        || util::has_invalid_filename_char(name)
        || !constants::is_allowed_ext(&ext)
    {
        return fail(locales::message("clips.theClipNameIsNotValid", &[]));
    }
    let discord_closed = ext == ".mp4" && saved_clip_audio::discord_closed();
    // the game folder the clip goes in, empty for the clip folder itself; its name is the one the clip name starts with
    let folder = body.get("folder").and_then(Value::as_str).unwrap_or("");
    if !folder.is_empty()
        && (!library::is_game_folder_name(folder) || !library::named_after_folder(name, folder))
    {
        return fail(locales::message("clips.theGameFolderIsNotValid", &[]));
    }

    let ddir = disk_dir();
    let _ = fs::create_dir_all(&ddir);
    // the temp folder can be named in its short 8.3 form on one side and its long form on the other
    let root_long = util::long_path(&util::full_path(&ddir));
    let root_prefix = format!(
        "{}\\",
        root_long.to_string_lossy().trim_end_matches('\\')
    )
    .to_ascii_lowercase();

    let mut files: Vec<PathBuf> = Vec::with_capacity(segments.len());
    for item in segments {
        let Some(raw) = item.as_str() else {
            return fail(locales::message("clips.aBufferedPieceHasABad", &[]));
        };
        if raw.trim().is_empty() {
            return fail(locales::message("clips.aBufferedPieceHasABad", &[]));
        }
        let path = util::long_path(&util::full_path(Path::new(raw)));
        let path_low = path.to_string_lossy().to_ascii_lowercase();
        let is_mp4 = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
        if !path_low.starts_with(&root_prefix) || !is_mp4 || !path.is_file() {
            return fail(locales::message("clips.aBufferedPieceIsMissing", &[]));
        }
        files.push(path);
    }

    let clip_dir = config::get_clip_dir();
    // a folder that was deleted or moved away is made again, as applying the settings does; only one on a drive that is gone fails
    if !clip_dir.as_os_str().is_empty() && !clip_dir.is_dir() {
        match fs::create_dir_all(&clip_dir) {
            Ok(()) => log::write(&format!(
                "clip folder was missing, made it again: {}",
                clip_dir.display()
            )),
            Err(e) => log::write(&format!("clip folder could not be made: {e}")),
        }
    }
    if clip_dir.as_os_str().is_empty() || !clip_dir.is_dir() {
        return fail(locales::message(
            "clips.theClipFolderClipdirWasNot",
            &[("clipDir", clip_dir.to_string_lossy().to_string())],
        ));
    }
    let (Some(ffmpeg), Some(ffprobe)) = (util::resolve_ffmpeg(), util::resolve_ffprobe()) else {
        return fail(locales::message("clips.ffmpegMissingClipNotSaved", &[]));
    };

    let Ok(_guard) = save_gate().try_lock() else {
        return fail(locales::message("clips.clipAlreadyBeingSaved", &[]));
    };

    // the newest piece was closed a moment ago, and its process may still be writing the end of the file
    if let Some(last) = files.last() {
        util::wait_until_closed(last, 5000);
    }

    let mut lengths: Vec<f64> = Vec::with_capacity(files.len());
    for f in &files {
        let len = probe_seconds(&ffprobe, f, 15_000);
        if len < 0.0 {
            return fail(locales::message("clips.aBufferedPieceCouldNotBe", &[]));
        }
        lengths.push(len);
    }
    let codec = probe_video_codec(&ffprobe, files.last().unwrap());

    // the clip starts the clip length before the end: whole pieces in front of that are left out, and the first piece kept is entered part way. a seek on the joined input is ignored, so the start is put on the piece itself
    let total_len: f64 = lengths.iter().sum();
    let mut start = (total_len - seconds as f64).max(0.0);
    let mut first = 0usize;
    while first + 1 < files.len() && start >= lengths[first] {
        start -= lengths[first];
        first += 1;
    }

    let mut entries = String::new();
    for (i, f) in files.iter().enumerate().skip(first) {
        let escaped = f
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "'\\''");
        entries.push_str(&format!("file '{escaped}'\n"));
        if i == first && start > 0.05 {
            entries.push_str(&format!("inpoint {}\n", util::trim_decimal(start, 3)));
        }
    }

    let list_path = constants::scratch_dir().join(format!(
        "clip-buffer-{}.txt",
        Uuid::new_v4().simple()
    ));
    let _ = fs::create_dir_all(constants::scratch_dir());
    if let Err(e) = fs::write(&list_path, entries.as_bytes()) {
        return fail(locales::message(
            "clips.theClipCouldNotBeWritten2",
            &[("error", e.to_string())],
        ));
    }

    let target_dir = if folder.is_empty() {
        clip_dir.clone()
    } else {
        let sub = clip_dir.join(folder);
        if let Err(e) = fs::create_dir_all(&sub) {
            let _ = fs::remove_file(&list_path);
            return fail(locales::message(
                "clips.theClipCouldNotBeWritten2",
                &[("error", e.to_string())],
            ));
        }
        if util::is_reparse_point(&sub) {
            let _ = fs::remove_file(&list_path);
            return fail(locales::message("clips.theGameFolderCannotBeA", &[]));
        }
        sub
    };

    let target = match unique_path(&target_dir.join(name)) {
        Ok(p) => p,
        Err(msg) => {
            let _ = fs::remove_file(&list_path);
            return fail(msg);
        }
    };
    let part = PathBuf::from(format!("{}.rkpart", target.to_string_lossy()));
    let mp4_family = ext == ".mp4" || ext == ".mov";
    // a copied stream can only start on a keyframe, so the inpoint brings in up to a keyframe interval of frames before the cut; mp4 and mov keep those frames before time zero behind an edit list, so players start right at the cut and the clip is as long as asked, while matroska has no edit list and plays them
    let mut argv: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if mp4_family {
        argv.push("-copyts".into());
    }
    argv.extend([
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_path.to_string_lossy().to_string(),
        "-map".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
    ]);
    if !mp4_family {
        argv.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
    }
    // the same tag the hevc fix-up gives a saved replay, so phones and editors that only read hvc1 play it
    if mp4_family && codec == "hevc" {
        argv.extend(["-tag:v".into(), "hvc1".into()]);
    }
    if mp4_family {
        argv.extend(["-movflags".into(), "+faststart".into()]);
    }
    let fmt = if ext == ".mkv" {
        "matroska"
    } else if ext == ".mov" {
        "mov"
    } else {
        "mp4"
    };
    argv.extend([
        "-f".into(),
        fmt.into(),
        part.to_string_lossy().to_string(),
    ]);

    let run = util::run_native_capture(&ffmpeg, &argv, 120_000, false, None);
    let _ = fs::remove_file(&list_path);
    match run {
        Ok(r) if !r.timed_out && r.exit_code == 0 && part.is_file() => {}
        Ok(r) => {
            let snippet = r.output.into_iter().take(5).collect::<Vec<_>>().join(" | ");
            log::write(&format!(
                "clip buffer save: ffmpeg exit {}: {snippet}",
                r.exit_code
            ));
            let _ = fs::remove_file(&part);
            return fail(locales::message("clips.theClipCouldNotBeWritten", &[]));
        }
        Err(e) => {
            log::write(&format!("clip buffer save: {e}"));
            let _ = fs::remove_file(&part);
            return fail(locales::message(
                "clips.theClipCouldNotBeWritten2",
                &[("error", e.to_string())],
            ));
        }
    }

    saved_clip_audio::remove_silent_discord(&part, &ffmpeg, discord_closed);
    if let Err(e) = fs::rename(&part, &target) {
        log::write(&format!("clip buffer save: {e}"));
        let _ = fs::remove_file(&part);
        return fail(locales::message(
            "clips.theClipCouldNotBeWritten2",
            &[("error", e.to_string())],
        ));
    }
    if !folder.is_empty() {
        library::register_game_folder(&target);
    }
    let duration = probe_saved_duration(&target);
    games::saved_disk(&target, id, &files, &lengths, duration.unwrap_or(0.0));
    // said as soon as the file is in the folder, so a page that already lists the clip also reads that its save ended
    let target_name = target.file_name().and_then(|s| s.to_str()).unwrap_or("");
    mark_save_ended(id, target_name);
    log::write(&format!(
        "clip buffer save: {} of {} piece(s), {:.1} s buffered -> {}",
        files.len() - first,
        files.len(),
        total_len,
        target.display()
    ));
    json!({
        "ok": true,
        "path": target.to_string_lossy().to_string(),
        "duration": duration,
    })
}

pub fn probe_saved_duration(file: &Path) -> Option<f64> {
    let ffprobe = util::bundled_ffprobe()?;
    if util::is_reparse_point(file) {
        return None;
    }
    let secs = probe_seconds(&ffprobe, file, 2500);
    if secs > 0.0 && secs.is_finite() {
        Some(secs)
    } else {
        None
    }
}

fn probe_seconds(ffprobe: &Path, file: &Path, timeout_ms: u64) -> f64 {
    let f = file.to_string_lossy().to_string();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=nw=1:nk=1",
        &f,
    ];
    let Ok(r) = util::run_native_capture(ffprobe, &args, timeout_ms, false, None) else {
        return -1.0;
    };
    if r.timed_out || r.exit_code != 0 {
        return -1.0;
    }
    r.output
        .iter()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| l.trim().parse::<f64>().ok())
        .filter(|&v| v.is_finite() && v >= 0.0)
        .unwrap_or(-1.0)
}

fn probe_video_codec(ffprobe: &Path, file: &Path) -> String {
    let f = file.to_string_lossy().to_string();
    let args = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=codec_name",
        "-of",
        "default=nw=1:nk=1",
        &f,
    ];
    let Ok(r) = util::run_native_capture(ffprobe, &args, 15_000, false, None) else {
        return String::new();
    };
    if r.timed_out || r.exit_code != 0 {
        return String::new();
    }
    r.output
        .into_iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .unwrap_or_default()
}

fn unique_path(path: &Path) -> Result<PathBuf, String> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if !path.exists() && !library::name_taken(fname, None) {
        return Ok(path.to_path_buf());
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    for i in 2..1000 {
        let cand_name = format!("{stem} ({i}){ext}");
        let cand = dir.join(&cand_name);
        if !cand.exists() && !library::name_taken(&cand_name, None) {
            return Ok(cand);
        }
    }
    Err(locales::message("clips.noFreeClipNameWasFound", &[]))
}
