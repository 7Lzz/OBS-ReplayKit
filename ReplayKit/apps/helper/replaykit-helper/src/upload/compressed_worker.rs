// two-pass libx264 bitrate-targeted compression into a temp copy followed by Streamable upload
use crate::config;
use crate::locales;
use crate::log;
use crate::state::constants;
use crate::upload::clip_support::{self, SafeClipPath};
use crate::upload::upload_state::{UploadStatePatch, new_request_id, set_upload_state, try_reserve_job};
use crate::upload::upload_worker::{self, UploadOutcome};
use crate::upload::uploader;
use chrono::Utc;
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PASS_TIMEOUT_SECS: u64 = 2 * 3600;

#[allow(clippy::too_many_arguments)]
fn run_ffmpeg_pass(
    ffmpeg: &Path,
    argv: &[String],
    phase: &str,
    pass: i32,
    start_percent: i32,
    end_percent: i32,
    duration_sec: f64,
    request_id: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut full_args = argv.to_vec();
    full_args.push("-progress".into());
    full_args.push("pipe:1".into());
    full_args.push("-nostats".into());

    let mut child = Command::new(ffmpeg)
        .args(&full_args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            locales::message(
                "clips.compressionPassFailed",
                &[("pass", pass.to_string()), ("code", "-1".into())],
            )
        })?;

    let mut err_pipe = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let stdout = child.stdout.take();
    let cancel_killer = Arc::clone(cancel);
    let child_pid = child.id();
    let stop_monitor = Arc::new(AtomicBool::new(false));
    let stop_mon_clone = Arc::clone(&stop_monitor);
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_clone = Arc::clone(&timed_out);
    let killer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(PASS_TIMEOUT_SECS);
        while !stop_mon_clone.load(Ordering::Relaxed) {
            if cancel_killer.load(Ordering::Relaxed) {
                crate::win32::force_terminate_and_wait(child_pid, 2000);
                return;
            }
            if Instant::now() >= deadline {
                timed_out_clone.store(true, Ordering::Relaxed);
                crate::win32::force_terminate_and_wait(child_pid, 2000);
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    let duration_us = (duration_sec * 1_000_000.0).max(1.0);
    let mut last_pct = -1i32;
    if let Some(out) = stdout {
        let reader = BufReader::new(out);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(rest) = line.strip_prefix("out_time_us=")
                && let Ok(us) = rest.trim().parse::<f64>()
                && !cancel.load(Ordering::Relaxed)
            {
                let frac = (us / duration_us).clamp(0.0, 1.0);
                let pct = (start_percent as f64 + (end_percent - start_percent) as f64 * frac).floor() as i32;
                if pct != last_pct {
                    last_pct = pct;
                    set_upload_state(UploadStatePatch {
                        request_id: Some(request_id),
                        state: Some("compressing"),
                        phase: Some(phase),
                        percent: Some(pct),
                        ..Default::default()
                    });
                }
            }
        }
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    stop_monitor.store(true, Ordering::Relaxed);
    let _ = killer.join();
    let stderr = err_thread.join().unwrap_or_default();

    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if timed_out.load(Ordering::Relaxed) {
        return Err(locales::message("storage.compressionExceededItsTimeLimit", &[]));
    }
    if !stderr.is_empty() {
        log::write_area(&format!("compress-upload {phase} stderr: {stderr}"), "compress", request_id);
    }
    set_upload_state(UploadStatePatch {
        request_id: Some(request_id),
        state: Some("compressing"),
        phase: Some(phase),
        percent: Some(end_percent),
        ..Default::default()
    });
    let code = status.code().unwrap_or(-1);
    if code != 0 {
        return Err(locales::message(
            "clips.compressionPassFailed",
            &[("pass", pass.to_string()), ("code", code.to_string())],
        ));
    }
    Ok(())
}

struct PassLogCleanup {
    pass_log: PathBuf,
}

impl Drop for PassLogCleanup {
    fn drop(&mut self) {
        let dir = self
            .pass_log
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(constants::compress_tmp_dir);
        let prefix = self
            .pass_log
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if prefix.is_empty() {
            return;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str())
                    && name.to_ascii_lowercase().starts_with(&prefix)
                {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    request_id: &str,
    ffmpeg: &Path,
    input_path: &Path,
    temp_path: &Path,
    pass_log: &Path,
    cap_bytes: i64,
    video_kbps: i32,
    audio_kbps: i32,
    duration_sec: f64,
    auth_cookies: &str,
    require_auth: bool,
    cancel: &Arc<AtomicBool>,
) -> UploadOutcome {
    let _pass_cleanup = PassLogCleanup {
        pass_log: pass_log.to_path_buf(),
    };
    let res = (|| -> Result<UploadOutcome, String> {
        set_upload_state(UploadStatePatch {
            request_id: Some(request_id),
            state: Some("compressing"),
            phase: Some("analyzing"),
            percent: Some(1),
            ..Default::default()
        });
        log::write_area(
            &format!("Compressing temp copy: video={video_kbps}k audio={audio_kbps}k"),
            "compress",
            request_id,
        );

        let inp = input_path.to_string_lossy().into_owned();
        let plog = pass_log.to_string_lossy().into_owned();
        let outp = temp_path.to_string_lossy().into_owned();
        let vb = format!("{video_kbps}k");
        let ab = format!("{audio_kbps}k");

        let pass1 = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-i".into(),
            inp.clone(),
            "-map".into(),
            "0:v:0".into(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-b:v".into(),
            vb.clone(),
            "-pass".into(),
            "1".into(),
            "-passlogfile".into(),
            plog.clone(),
            "-an".into(),
            "-f".into(),
            "null".into(),
            "NUL".into(),
        ];
        run_ffmpeg_pass(ffmpeg, &pass1, "compress pass 1", 1, 2, 49, duration_sec, request_id, cancel)?;

        let pass2 = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-i".into(),
            inp,
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "0:a:0?".into(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-b:v".into(),
            vb,
            "-pass".into(),
            "2".into(),
            "-passlogfile".into(),
            plog,
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            ab,
            "-movflags".into(),
            "+faststart".into(),
            outp,
        ];
        run_ffmpeg_pass(ffmpeg, &pass2, "compress pass 2", 2, 50, 94, duration_sec, request_id, cancel)?;

        let meta = fs::metadata(temp_path)
            .map_err(|_| locales::message("clips.ffmpegProducedNoOutput", &[]))?;
        let len = meta.len() as i64;
        if len <= 0 {
            return Err(locales::message("storage.compressedFileIsEmpty", &[]));
        }
        if cap_bytes > 0 && len > cap_bytes {
            let mb = (len as f64 / 1024.0 / 1024.0).ceil() as i64;
            let cap_mb = cap_bytes / 1024 / 1024;
            return Err(locales::message(
                "clips.compressedFileStillTooBig",
                &[("size", mb.to_string()), ("limit", cap_mb.to_string())],
            ));
        }

        log::write_area(
            &format!("Uploading compressed temp copy ({:.2} MB)", len as f64 / 1024.0 / 1024.0),
            "compress",
            request_id,
        );
        set_upload_state(UploadStatePatch {
            request_id: Some(request_id),
            state: Some("uploading"),
            phase: Some("uploading"),
            percent: Some(95),
            ..Default::default()
        });

        Ok(upload_worker::run(
            request_id,
            temp_path,
            auth_cookies,
            require_auth,
            95,
            4,
            cancel,
        ))
    })();

    match res {
        Ok(outcome) => outcome,
        Err(msg) => {
            if cancel.load(Ordering::Relaxed) || msg == "Cancelled" {
                log::write_area(&format!("compress-upload cancelled: {msg}"), "compress", request_id);
                UploadOutcome {
                    ok: false,
                    url: String::new(),
                    message: "Cancelled".into(),
                }
            } else {
                log::write_area(&format!("ERROR: {msg}"), "compress", request_id);
                set_upload_state(UploadStatePatch {
                    request_id: Some(request_id),
                    state: Some("error"),
                    phase: Some("error"),
                    percent: Some(0),
                    error: Some(&msg),
                    ..Default::default()
                });
                UploadOutcome {
                    ok: false,
                    url: String::new(),
                    message: msg,
                }
            }
        }
    }
}

pub fn start_compressed_streamable_upload(selected: &SafeClipPath) -> Result<Value, String> {
    config::load_config();
    let request_id = new_request_id();
    if !selected.full.is_file() {
        return Ok(json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }));
    }

    let auth = uploader::capture_auth()?;
    let eff_cap = auth.size_cap;
    if eff_cap <= 0 {
        return uploader::start_streamable_upload(Some(selected.clone()), None, None, false, Some(auth));
    }

    let reservation = match try_reserve_job(&request_id, &selected.name, &selected.full, "compress-upload") {
        Ok(r) => r,
        Err(busy) => return Ok(json!({ "ok": false, "busy": true, "message": busy })),
    };

    let Some(file_identity) = clip_support::file_identity(&selected.full) else {
        return Ok(json!({
            "ok": false,
            "message": locales::message("storage.theSelectedClipChangedSelectIt", &[]),
        }));
    };

    let Some(ffmpeg) = clip_support::find_tool("ffmpeg.exe") else {
        let msg = locales::message("clips.ffmpegNotFoundInClipFolder", &[]);
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&selected.name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({ "ok": false, "message": msg }));
    };
    let ffprobe_s = clip_support::find_tool("ffprobe.exe")
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let cancel_probe = reservation.cancel_flag();
    let (duration, source) = match clip_support::probe_video_duration_cancellable(&selected.full, &cancel_probe) {
        Some((d, s)) if d >= 1.0 => (d, s),
        _ => {
            if reservation.is_cancelled() {
                return Ok(json!({ "ok": false, "cancelled": true, "message": "Cancelled" }));
            }
            let msg = locales::message("storage.couldNotReadVideoDurationFor", &[]);
            set_upload_state(UploadStatePatch {
                request_id: Some(&request_id),
                state: Some("error"),
                active: Some(false),
                clip_name: Some(&selected.name),
                error: Some(&msg),
                ..Default::default()
            });
            return Ok(json!({ "ok": false, "message": msg }));
        }
    };

    if auth.duration_limited && duration > constants::STREAMABLE_FREE_MAX_DURATION_SEC as f64 {
        let total = duration.round() as i32;
        let mmss = format!("{}:{:02}", total / 60, total % 60);
        let msg = locales::message("common.clipIsLengthLongStreamableS", &[("length", mmss)]);
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&selected.name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({ "ok": false, "message": msg, "tooLong": true, "durationSec": total }));
    }

    let target_bytes = (eff_cap as f64 * 0.88).floor() as i64;
    if target_bytes < 5 * 1024 * 1024 {
        let msg = locales::message("storage.uploadSizeLimitIsTooSmall", &[]);
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&selected.name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({ "ok": false, "message": msg }));
    }

    let total_kbps = ((target_bytes as f64 * 8.0 / duration) / 1000.0).floor() as i32;
    let audio_kbps = if total_kbps < 400 {
        48
    } else if total_kbps < 900 {
        64
    } else {
        96
    };
    let video_kbps = total_kbps - audio_kbps;
    if video_kbps < 120 {
        let cap_mb = eff_cap / 1024 / 1024;
        let len = fs::metadata(&selected.full).map(|m| m.len()).unwrap_or(0);
        let size_mb = (len as f64 / 1024.0 / 1024.0).ceil() as i64;
        let msg = locales::message("storage.clipIsTooLongToCompress", &[("size", cap_mb.to_string())]);
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&selected.name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({
            "ok": false,
            "message": msg,
            "tooBig": true,
            "sizeMb": size_mb,
            "capMb": cap_mb,
        }));
    }

    let tmp_dir = constants::compress_tmp_dir();
    let _ = fs::create_dir_all(&tmp_dir);
    static SAFE_RE: OnceLock<Regex> = OnceLock::new();
    let safe_re = SAFE_RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_.-]+").unwrap());
    let stem = Path::new(&selected.name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let mut safe_base = safe_re.replace_all(stem, "_").into_owned();
    if safe_base.trim().is_empty() {
        safe_base = "clip".into();
    }
    let temp_out = tmp_dir.join(format!("{safe_base}_{request_id}.mp4"));
    let pass_log = tmp_dir.join(format!("ffmpeg-pass-{request_id}"));

    if reservation.is_cancelled() {
        return Ok(json!({ "ok": false, "cancelled": true, "message": "Cancelled" }));
    }

    set_upload_state(UploadStatePatch {
        request_id: Some(&request_id),
        state: Some("compressing"),
        active: Some(true),
        clip_name: Some(&selected.name),
        started_at: Some(Utc::now().timestamp_millis()),
        url: Some(""),
        error: Some(""),
        phase: Some("analyzing"),
        percent: Some(1),
        kind: Some("compress-upload"),
        ..Default::default()
    });

    log::write_area(
        &format!(
            "Start-CompressedStreamableUpload clip={} ffmpeg={} ffprobe={} metadata={} targetKbps={} videoKbps={} audioKbps={}",
            selected.name,
            ffmpeg.display(),
            ffprobe_s,
            source,
            total_kbps,
            video_kbps,
            audio_kbps
        ),
        "compress",
        &request_id,
    );

    let guard = reservation.into_async_guard();
    let req_id_bg = request_id.clone();
    let clip_name_bg = selected.name.clone();
    let clip_full_bg = selected.full.clone();
    let root_bg = selected.root.clone();
    std::thread::spawn(move || {
        struct TempOutGuard(PathBuf);
        impl Drop for TempOutGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _temp_guard = TempOutGuard(temp_out.clone());
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let cancel = guard.cancel_flag();
            let outcome = run(
                &req_id_bg,
                &ffmpeg,
                &clip_full_bg,
                &temp_out,
                &pass_log,
                eff_cap,
                video_kbps,
                audio_kbps,
                duration,
                &auth.cookies,
                auth.required,
                &cancel,
            );
            uploader::handle_upload_completion(
                &guard,
                outcome,
                &req_id_bg,
                &clip_name_bg,
                &root_bg,
                &file_identity,
                false,
                Some(&auth),
            );
        }));
        if res.is_err() {
            log::write_crash_report("compressed_upload", "compressed upload worker panicked", false);
        }
    });

    Ok(json!({
        "ok": true,
        "state": "compressing",
        "clip": selected.name,
        "requestId": request_id,
        "message": locales::message("storage.compressingTempCopyAndUploading", &[]),
    }))
}
