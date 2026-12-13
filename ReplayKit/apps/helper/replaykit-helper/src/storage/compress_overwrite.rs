// local in-place clip compression with encoder slots, progress tracking, size guard, timestamp restore, and marker persistence
use crate::config;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::state::{constants, state};
use crate::storage::compression::{self, MARKER_PREFIX};
use crate::storage::compression_history;
use crate::storage::compression_output::{self, ChildKiller, DoneGuard};
use crate::storage::compression_profile;
use crate::storage::file_util::{self, ClipPath, JobUpdate};
use crate::storage::storage_ops;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const SCALE_HEIGHT_MIN: i32 = 120;
pub const SCALE_HEIGHT_MAX: i32 = 4320;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

struct SlotSemaphore {
    lock: Mutex<bool>,
    cv: Condvar,
}

impl SlotSemaphore {
    fn new() -> Self {
        Self {
            lock: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn try_acquire(&self) -> bool {
        let mut held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if *held {
            false
        } else {
            *held = true;
            true
        }
    }

    fn acquire_cancellable(&self, cancel: &AtomicBool) -> bool {
        let mut held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while *held {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let (g, _) = self
                .cv
                .wait_timeout(held, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            held = g;
        }
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        *held = true;
        true
    }

    fn release(&self) {
        let mut held = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        *held = false;
        self.cv.notify_one();
    }
}

struct SlotGuard(&'static SlotSemaphore);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn software_slot() -> &'static SlotSemaphore {
    static S: OnceLock<SlotSemaphore> = OnceLock::new();
    S.get_or_init(SlotSemaphore::new)
}

fn hardware_slot() -> &'static SlotSemaphore {
    static S: OnceLock<SlotSemaphore> = OnceLock::new();
    S.get_or_init(SlotSemaphore::new)
}

pub struct CompressOverwriteResult {
    pub ok: bool,
    pub message: Option<String>,
}

pub fn start_compress_overwrite_file(
    selected: &ClipPath,
    mode_raw: &str,
    scale_height: i32,
    expected_size: Option<u64>,
    expected_write_ft: Option<u64>,
    expected_version: Option<String>,
) -> Value {
    start_compress_overwrite_inner(
        selected,
        mode_raw,
        scale_height,
        expected_size,
        expected_write_ft,
        expected_version,
        false,
    )
}

pub fn start_compress_overwrite_file_for_batch(
    selected: &ClipPath,
    mode_raw: &str,
    scale_height: i32,
    expected_size: Option<u64>,
    expected_write_ft: Option<u64>,
    expected_version: Option<String>,
) -> Value {
    start_compress_overwrite_inner(
        selected,
        mode_raw,
        scale_height,
        expected_size,
        expected_write_ft,
        expected_version,
        true,
    )
}

fn start_compress_overwrite_inner(
    selected: &ClipPath,
    mode_raw: &str,
    mut scale_height: i32,
    expected_size: Option<u64>,
    expected_write_ft: Option<u64>,
    expected_version: Option<String>,
    from_batch: bool,
) -> Value {
    config::load_config();
    let request_id = file_util::new_request_id();
    let mode_lower = mode_raw.to_ascii_lowercase();
    let mode = if mode_lower == "fast" || mode_lower == "smaller" {
        mode_lower
    } else {
        "smaller".to_string()
    };
    if !(SCALE_HEIGHT_MIN..=SCALE_HEIGHT_MAX).contains(&scale_height) {
        scale_height = 0;
    }

    if !selected.full.is_file() {
        return json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) });
    }

    let reservation = if from_batch {
        crate::editor::job_coordinator::try_reserve_for_batch(
            &request_id,
            &selected.name,
            &selected.full,
            "compress-overwrite",
        )
    } else {
        crate::editor::job_coordinator::try_reserve(
            &request_id,
            &selected.name,
            &selected.full,
            "compress-overwrite",
            None,
            None,
        )
    };
    let reservation = match reservation {
        Ok(r) => r,
        Err(busy) => return json!({ "ok": false, "busy": true, "message": busy }),
    };

    let Ok(meta) = fs::metadata(&selected.full) else {
        return json!({ "ok": false, "message": locales::message("storage.theSelectedClipChangedSelectIt", &[]) });
    };
    let source_size = meta.len();
    let source_write_ft = meta.last_write_time();
    if expected_size.is_some_and(|s| s != source_size)
        || expected_write_ft.is_some_and(|t| t != source_write_ft)
        || expected_version
            .as_deref()
            .is_some_and(|ev| file_util::file_version(&selected.full).as_deref() != Some(ev))
    {
        return json!({ "ok": false, "message": locales::message("storage.theSelectedClipChangedSelectIt", &[]) });
    }

    if let Err(e) = compression_history::prepare() {
        log::write(&format!("Compression history: {e}"));
        return json!({ "ok": false, "message": locales::message("storage.compressionHistoryCouldNotBeOpened", &[]) });
    }

    let caps = compression::get_helper_capabilities(false);
    let fast_encoder = caps.get("fastEncoder").and_then(Value::as_str).unwrap_or("").to_string();
    let smaller_encoder = caps.get("smallerEncoder").and_then(Value::as_str).unwrap_or("").to_string();
    let ffmpeg = caps.get("ffmpeg").and_then(Value::as_str).unwrap_or("").to_string();
    let ffprobe = caps.get("ffprobe").and_then(Value::as_str).unwrap_or("").to_string();
    if ffmpeg.is_empty() || !Path::new(&ffmpeg).is_file() {
        return json!({ "ok": false, "message": locales::message("clips.ffmpegNotFoundInClipFolder", &[]) });
    }
    let chosen_encoder = if mode == "fast" { &fast_encoder } else { &smaller_encoder };
    if chosen_encoder.is_empty() {
        return json!({ "ok": false, "message": locales::message("storage.noCompatibleCompressionEncoderIsAvailable", &[]) });
    }

    let cancel_flag = reservation.cancel_flag();
    let metadata = compression::get_video_metadata_cancellable(&ffprobe, &ffmpeg, &selected.full, Some(&cancel_flag));
    if reservation.is_cancelled() {
        return json!({ "ok": false, "cancelled": true, "message": "Cancelled" });
    }
    if metadata.duration < 1.0 {
        return json!({ "ok": false, "message": locales::message("storage.couldNotReadVideoDuration", &[]) });
    }
    let duration = metadata.duration;

    let ext = Path::new(&selected.name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_else(|| ".mp4".into());
    let _ = fs::create_dir_all(constants::scratch_dir());
    let temp_path = constants::scratch_dir().join(format!("replaykit_compress_{request_id}{ext}"));

    if reservation.is_cancelled() {
        return json!({ "ok": false, "cancelled": true, "message": "Cancelled" });
    }

    file_util::set_upload_state(
        &request_id,
        JobUpdate {
            state: Some("compressing"),
            active: Some(true),
            clip_name: Some(&selected.name),
            started_at: Some(file_util::now_unix_ms()),
            url: Some(""),
            error: Some(""),
            phase: Some("compressing"),
            percent: Some(1),
            kind: Some("compress-overwrite"),
            ..Default::default()
        },
    );

    log::write_area(
        &format!(
            "Start-CompressOverwriteFile clip={} mode={mode} duration={duration} scaleHeight={scale_height}",
            selected.name
        ),
        "compress",
        &request_id,
    );

    let req_clone = request_id.clone();
    let source_full = selected.full.clone();
    let root_path = selected.root.clone();
    let selected_name = selected.name.clone();
    let temp_for_done = temp_path.clone();
    let video_progress = caps.get("videoEncodeProgress").and_then(Value::as_bool) == Some(true);
    let picked_encoder = chosen_encoder.clone();

    let started = reservation.start(
        move || {
            run_worker(
                &req_clone,
                &ffmpeg,
                &source_full,
                &root_path,
                &temp_path,
                duration,
                &mode,
                source_size,
                video_progress,
                &picked_encoder,
                scale_height,
                Some(source_write_ft),
                expected_version.as_deref(),
            )
        },
        move |res| on_complete(res, &request_id, &temp_for_done),
    );
    if !started {
        return json!({ "ok": false, "cancelled": true, "message": "Cancelled" });
    }

    json!({
        "ok": true,
        "state": "compressing",
        "clip": selected_name,
        "requestId": reservation.id(),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    request_id: &str,
    ffmpeg: &str,
    source_path: &Path,
    root: &Path,
    temp_path: &Path,
    duration_sec: f64,
    mode: &str,
    pre_bytes: u64,
    video_progress: bool,
    picked_encoder: &str,
    scale_height: i32,
    expected_write_ft: Option<u64>,
    expected_version: Option<&str>,
) -> CompressOverwriteResult {
    let cancel = match crate::editor::job_coordinator::cancel_flag(request_id) {
        Some(f) => f,
        None => return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) },
    };
    if cancel.load(Ordering::Relaxed) {
        return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
    }
    if let Err(e) = compression_profile::arguments(picked_encoder, mode, 2, 0) {
        return CompressOverwriteResult { ok: false, message: Some(e) };
    }
    let slot = if compression_profile::is_software(picked_encoder) {
        software_slot()
    } else {
        hardware_slot()
    };
    if !slot.try_acquire() {
        let wait_msg = locales::message("clips.waitingForAnotherCompression", &[]);
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("compressing"),
                phase: Some("queued"),
                percent: Some(0),
                message: Some(&wait_msg),
                ..Default::default()
            },
        );
        if !slot.acquire_cancellable(&cancel) {
            return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
        }
    }
    let _slot_guard = SlotGuard(slot);
    encode(
        request_id,
        ffmpeg,
        source_path,
        root,
        temp_path,
        duration_sec,
        mode,
        pre_bytes,
        video_progress,
        picked_encoder,
        scale_height,
        expected_write_ft,
        expected_version,
        &cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn encode(
    request_id: &str,
    ffmpeg: &str,
    source_path: &Path,
    root: &Path,
    temp_path: &Path,
    duration_sec: f64,
    mode: &str,
    pre_bytes: u64,
    video_progress: bool,
    picked_encoder: &str,
    scale_height: i32,
    expected_write_ft: Option<u64>,
    expected_version: Option<&str>,
    cancel: &Arc<AtomicBool>,
) -> CompressOverwriteResult {
    if cancel.load(Ordering::Relaxed) {
        return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
    }
    let resources = compression_profile::limits(picked_encoder == "libx265");

    let Ok(src_meta) = fs::metadata(source_path) else {
        return CompressOverwriteResult {
            ok: false,
            message: Some(locales::message("storage.theSelectedClipChangedSelectIt", &[])),
        };
    };
    if src_meta.len() != pre_bytes
        || expected_write_ft.is_some_and(|t| src_meta.last_write_time() != t)
        || expected_version.is_some_and(|ev| file_util::file_version(source_path).as_deref() != Some(ev))
    {
        return CompressOverwriteResult {
            ok: false,
            message: Some(locales::message("storage.theSelectedClipChangedSelectIt", &[])),
        };
    }
    let orig_created = src_meta.creation_time();
    let orig_written = src_meta.last_write_time();

    log::write_area(
        &format!(
            "start mode={mode} input={} temp={} duration={duration_sec}",
            source_path.display(),
            temp_path.display()
        ),
        "compress",
        request_id,
    );
    file_util::set_upload_state(
        request_id,
        JobUpdate {
            state: Some("compressing"),
            phase: Some("compressing"),
            percent: Some(1),
            message: Some(""),
            ..Default::default()
        },
    );

    let tag_mode = if mode == "fast" { "fast" } else { "slow" };
    let tag_ts = file_util::now_unix_ms();
    let comment = format!("{MARKER_PREFIX}{tag_mode}:{tag_ts}:{pre_bytes}");

    let mut argv: Vec<String> = vec![
        "-y".into(), "-nostdin".into(), "-xerror".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
    ];
    if compression_profile::is_software(picked_encoder) {
        argv.extend([
            "-threads".into(),
            resources.decoder_threads.to_string(),
            "-filter_threads".into(),
            "2".into(),
        ]);
    }
    argv.extend([
        "-i".into(),
        source_path.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a?".into(),
    ]);
    if scale_height > 0 {
        argv.extend([
            "-vf".into(),
            format!("scale=-2:min(ih\\,{scale_height})"),
        ]);
    }
    match compression_profile::arguments(picked_encoder, mode, resources.workers, resources.frame_threads) {
        Ok(enc_args) => argv.extend(enc_args),
        Err(e) => return CompressOverwriteResult { ok: false, message: Some(e) },
    }
    argv.extend([
        "-c:a".into(), "aac".into(), "-b:a".into(), "96k".into(),
        "-metadata".into(), format!("comment={comment}"),
        "-movflags".into(), "+faststart".into(), "-nostats".into(),
    ]);
    if video_progress {
        argv.extend([
            "-stats_enc_post:v:0".into(), "pipe:1".into(),
            "-stats_enc_post_fmt:v:0".into(), "{dt}".into(),
        ]);
    } else {
        argv.extend(["-progress".into(), "pipe:1".into()]);
    }
    argv.push(temp_path.to_string_lossy().into_owned());

    let res_log = if compression_profile::is_software(picked_encoder) {
        format!(" workers={} frameThreads={}", resources.workers, resources.frame_threads)
    } else {
        " hardware".to_string()
    };
    log::write_area(
        &format!(
            "encoder={picked_encoder} mode={mode}{res_log} progress={}",
            if video_progress { "video" } else { "aggregate" }
        ),
        "compress",
        request_id,
    );

    if cancel.load(Ordering::Relaxed) {
        return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
    }

    let mut child = match Command::new(ffmpeg)
        .args(&argv)
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CompressOverwriteResult {
                ok: false,
                message: Some(e.to_string()),
            };
        }
    };

    let killer = ChildKiller::from_child(&child);
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneGuard(done.clone());
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_w = done.clone();
    let timed_w = timed_out.clone();
    let cancel_w = cancel.clone();
    let killer_w = killer.clone();
    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        let limit = Duration::from_secs(7200);
        while !done_w.load(Ordering::Acquire) {
            if cancel_w.load(Ordering::Relaxed) {
                killer_w.kill();
                break;
            }
            if start.elapsed() >= limit {
                timed_w.store(true, Ordering::Relaxed);
                killer_w.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });

    let stderr_pipe = child.stderr.take();
    let killer_err = killer.clone();
    let stderr_thread = std::thread::spawn(move || {
        stderr_pipe
            .map(|r| compression_output::read_bounded_for_child(r, killer_err))
            .unwrap_or_default()
    });

    let progress_duration = if video_progress {
        duration_sec
    } else {
        duration_sec * 1_000_000.0
    };
    let mut last_pct = 1;
    let mut lines_seen = 0usize;
    if let Some(stdout_pipe) = child.stdout.take() {
        let mut br = BufReader::new(stdout_pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match br.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    lines_seen += 1;
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let num_str = if video_progress {
                        trimmed
                    } else if let Some(rest) = trimmed.strip_prefix("out_time_us=") {
                        rest
                    } else {
                        continue;
                    };
                    if let Ok(pos) = num_str.parse::<f64>()
                        && pos > 0.0
                        && pos.is_finite()
                        && !cancel.load(Ordering::Relaxed)
                    {
                        let pct = (2.0 + 94.0 * (pos / progress_duration).min(1.0)).floor() as i32;
                        if pct > last_pct {
                            last_pct = pct;
                            file_util::set_upload_state(
                                request_id,
                                JobUpdate {
                                    state: Some("compressing"),
                                    phase: Some("compressing"),
                                    percent: Some(pct),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    let exit_code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    done.store(true, Ordering::Relaxed);
    let _ = watchdog.join();
    let diagnostics = stderr_thread.join().unwrap_or_default();

    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_file(temp_path);
        return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
    }
    if timed_out.load(Ordering::Relaxed) {
        let _ = fs::remove_file(temp_path);
        return CompressOverwriteResult {
            ok: false,
            message: Some(locales::message("storage.compressionExceededItsTimeLimit", &[])),
        };
    }
    if !diagnostics.text.is_empty() {
        log::write_area(&format!("stderr: {}", diagnostics.text), "compress", request_id);
    }
    log::write_area(&format!("progress lines={lines_seen} lastPct={last_pct}"), "compress", request_id);

    if exit_code != 0 || diagnostics.exceeded {
        let _ = fs::remove_file(temp_path);
        let msg = if diagnostics.exceeded {
            locales::message("clips.compressionStoppedTooManyErrors", &[])
        } else {
            locales::message("clips.ffmpegFailedExitCode", &[("code", exit_code.to_string())])
        };
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("error"),
                phase: Some("error"),
                percent: Some(0),
                error: Some(&msg),
                ..Default::default()
            },
        );
        return CompressOverwriteResult { ok: false, message: Some(msg) };
    }

    let Ok(out_meta) = fs::metadata(temp_path) else {
        let msg = locales::message("clips.ffmpegProducedNoOutput", &[]);
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("error"),
                phase: Some("error"),
                percent: Some(0),
                error: Some(&msg),
                ..Default::default()
            },
        );
        return CompressOverwriteResult { ok: false, message: Some(msg) };
    };
    let out_bytes = out_meta.len();
    if pre_bytes > 0 && out_bytes > 0 && out_bytes >= pre_bytes {
        let _ = fs::remove_file(temp_path);
        let msg = locales::message(
            "clips.alreadyAtItsSmallestSize",
            &[
                ("compressed", storage_ops::format_bytes(out_bytes as i64)),
                ("original", storage_ops::format_bytes(pre_bytes as i64)),
            ],
        );
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("error"),
                phase: Some("error"),
                percent: Some(0),
                error: Some(&msg),
                ..Default::default()
            },
        );
        return CompressOverwriteResult { ok: false, message: Some(msg) };
    }

    file_util::set_upload_state(
        request_id,
        JobUpdate {
            state: Some("compressing"),
            phase: Some("replacing"),
            percent: Some(98),
            ..Default::default()
        },
    );

    let prev_identity = match file_util::replace_clip_file(
        request_id,
        temp_path,
        source_path,
        pre_bytes,
        orig_written,
        expected_version,
    ) {
        Ok(id) => id,
        Err(e) => {
            let _ = fs::remove_file(temp_path);
            if cancel.load(Ordering::Relaxed) || e == "Cancelled" {
                return CompressOverwriteResult { ok: false, message: Some("Cancelled".into()) };
            }
            let msg = locales::message("common.couldNotReplaceOriginalError", &[("error", e)]);
            file_util::set_upload_state(
                request_id,
                JobUpdate {
                    state: Some("error"),
                    phase: Some("error"),
                    percent: Some(0),
                    error: Some(&msg),
                    ..Default::default()
                },
            );
            return CompressOverwriteResult { ok: false, message: Some(msg) };
        }
    };

    if let Err(e) = file_util::restore_file_times_utc(source_path, orig_created, orig_written) {
        log::write_area(&format!("timestamp restore failed: {e}"), "compress", request_id);
    }

    let written_ticks = file_util::filetime_to_dotnet_ticks(orig_written);
    crate::editor::drafts::follow(source_path, pre_bytes as i64, written_ticks);

    let clip_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut metadata_warning = if !file_util::follow_link(root, source_path, prev_identity.as_deref()) {
        Some(locales::message("common.libraryMetadataNotSaved", &[]))
    } else {
        None
    };

    if let Err(e) = file_util::mark_compressed(root, clip_name, tag_mode, written_ticks, pre_bytes as i64) {
        log::write_area(&format!("Compression marker: {e}"), "compress", request_id);
        file_util::invalidate_clips_cache();
        metadata_warning = Some(locales::message("common.libraryMetadataNotSaved", &[]));
    }

    let mut history_warning = None;
    if let Err(e) = compression_history::record(
        request_id,
        mode,
        pre_bytes as i64,
        out_bytes as i64,
        scale_height,
    ) {
        let warn = locales::message("storage.theClipWasCompressedButIts", &[]);
        log::write_area(&format!("Compression history: {e}"), "compress", request_id);
        let title = locales::message("storage.compressionHistoryWasNotSaved", &[]);
        let _ = notifications::add("warning", "compression-history", &title, &warn, "", None);
        history_warning = Some(warn);
    }

    log::write_area("done", "compress", request_id);
    file_util::set_upload_state(
        request_id,
        JobUpdate {
            state: Some("done"),
            phase: Some("done"),
            percent: Some(100),
            ..Default::default()
        },
    );
    CompressOverwriteResult {
        ok: true,
        message: metadata_warning.or(history_warning),
    }
}

fn on_complete(res: CompressOverwriteResult, request_id: &str, temp_path: &Path) {
    let cancelled = crate::editor::job_coordinator::is_cancelled(request_id) || {
        let us = state().upload_state.lock().unwrap_or_else(|e| e.into_inner());
        us.jobs
            .get(request_id)
            .map(|j| j.cancel_requested)
            .unwrap_or(us.upload.cancel_requested)
    };
    if cancelled {
        let _ = fs::remove_file(temp_path);
        return;
    }
    if res.ok {
        let msg = res.message.unwrap_or_default();
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("idle"),
                active: Some(false),
                error: Some(""),
                phase: Some(""),
                percent: Some(0),
                url: Some(""),
                message: Some(&msg),
                ..Default::default()
            },
        );
    } else {
        let msg = res
            .message
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| locales::message("clips.compressEndedWithoutResult", &[]));
        file_util::set_upload_state(
            request_id,
            JobUpdate {
                state: Some("error"),
                active: Some(false),
                error: Some(&msg),
                phase: Some("error"),
                percent: Some(0),
                ..Default::default()
            },
        );
    }
    let _ = fs::remove_file(temp_path);
}
