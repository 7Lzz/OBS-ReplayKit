// ffmpeg/ffprobe discovery, hard-linked encoder alias, encoder capability probing, video metadata, compress markers, and two-pass target compression
use crate::config;
use crate::locales;
use crate::log;
use crate::shared::windows_env::{
    VIDEO_TOOLS_ARCHIVE_URL, VIDEO_TOOLS_ENCODER_ALIAS, VIDEO_TOOLS_FFMPEG_SHA256,
    VIDEO_TOOLS_FFPROBE_SHA256, sha256_file_hex, video_tool_valid,
};
use crate::state::{constants, state};
use crate::storage::compression_output::{self, ChildKiller, DoneGuard};
use crate::storage::compression_profile;
use crate::storage::file_util;
use crate::win32;
use crate::winhttp;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
pub const MARKER_PREFIX: &str = "obs-replaykit_compress_v2_";

#[derive(Clone, Debug, Default)]
pub struct NativeCaptureResult {
    pub exit_code: i32,
    pub output: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct VideoMetadata {
    pub ok: bool,
    pub duration: f64,
    pub source: String,
}

#[derive(Clone, Debug, Default)]
pub struct CompressMarker {
    pub ok: bool,
    pub mode: String,
    pub ts: i64,
    pub pre: i64,
}

fn find_on_path(exe_name: &str) -> Option<PathBuf> {
    let path_env = std::env::var("PATH").ok()?;
    for dir in path_env.split(';') {
        if dir.trim().is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(exe_name);
        if cand.is_file() {
            return Some(file_util::full_path(&cand));
        }
    }
    None
}

// search order: helper dir, configured clip dir, default clip dir, then PATH
pub fn find_tool_in_clip_dirs(exe_name: &str) -> String {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |p: PathBuf| {
        let key = p.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            candidates.push(p);
        }
    };
    let helper_root = constants::helper_root();
    if !helper_root.as_os_str().is_empty() {
        add(helper_root.join(exe_name));
    }
    for dir in [config::get_clip_dir(), config::get_default_clip_dir()] {
        if !dir.as_os_str().is_empty() {
            add(dir.join(exe_name));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return file_util::full_path(&cand).to_string_lossy().into_owned();
        }
    }
    find_on_path(exe_name)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn alias_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn ensure_ffmpeg_alias(ffmpeg_path: &str) -> String {
    if ffmpeg_path.is_empty() || !Path::new(ffmpeg_path).is_file() {
        return ffmpeg_path.to_string();
    }
    let src = Path::new(ffmpeg_path);
    let Some(dir) = src.parent() else {
        return ffmpeg_path.to_string();
    };
    let alias_path = dir.join(VIDEO_TOOLS_ENCODER_ALIAS);
    let _g = alias_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Some(identity) = file_util::file_identity(src) else {
        return ffmpeg_path.to_string();
    };
    if alias_path.is_file() && file_util::file_identity(&alias_path).as_deref() == Some(&identity) {
        return file_util::full_path(&alias_path).to_string_lossy().into_owned();
    }
    if alias_path.is_file() {
        let _ = fs::remove_file(&alias_path);
    }
    match win32::create_hard_link(&alias_path, src) {
        Ok(()) => {
            log::write(&format!(
                "ffmpeg alias linked: {} (hard link to {ffmpeg_path})",
                alias_path.display()
            ));
            file_util::full_path(&alias_path).to_string_lossy().into_owned()
        }
        Err(e) => {
            log::write(&format!("ffmpeg alias failed: {e} (falling back to ffmpeg.exe)"));
            ffmpeg_path.to_string()
        }
    }
}

fn tool_paths_fresh(paths: &Value, saved_at: Instant, now: Instant) -> bool {
    let found = paths
        .get("ffmpeg")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let ttl = Duration::from_secs(if found { 360 * 60 } else { 10 * 60 });
    if now.saturating_duration_since(saved_at) >= ttl {
        return false;
    }
    for name in ["ffmpeg", "ffprobe"] {
        let p = paths.get(name).and_then(Value::as_str).unwrap_or("");
        if p.is_empty() {
            if !find_tool_in_clip_dirs(&format!("{name}.exe")).is_empty() {
                return false;
            }
        } else if !Path::new(p).is_file() {
            return false;
        }
    }
    true
}

fn tool_paths_cache() -> &'static Mutex<Option<(Value, Instant)>> {
    static CACHE: OnceLock<Mutex<Option<(Value, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn get_tool_paths() -> Value {
    let now = Instant::now();
    {
        let caps = state().capabilities.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref v, at)) = *caps
            && tool_paths_fresh(v, at, now)
        {
            return v.clone();
        }
    }
    let mut guard = tool_paths_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref v, at)) = *guard
        && tool_paths_fresh(v, at, now)
    {
        return v.clone();
    }
    config::load_config();
    let v = json!({
        "ffmpeg": ensure_ffmpeg_alias(&find_tool_in_clip_dirs("ffmpeg.exe")),
        "ffprobe": find_tool_in_clip_dirs("ffprobe.exe"),
    });
    *guard = Some((v.clone(), now));
    v
}

pub fn ffmpeg_exe() -> Option<PathBuf> {
    let s = get_tool_paths()
        .get("ffmpeg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

pub fn ffprobe_exe() -> Option<PathBuf> {
    let s = get_tool_paths()
        .get("ffprobe")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}

pub fn get_helper_capabilities(refresh: bool) -> Value {
    let now = Instant::now();
    if !refresh {
        let guard = state().capabilities.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref v, at)) = *guard
            && tool_paths_fresh(v, at, now)
        {
            return v.clone();
        }
    }
    static PROBE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _pg = PROBE_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    if !refresh {
        let guard = state().capabilities.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref v, at)) = *guard
            && tool_paths_fresh(v, at, now)
        {
            return v.clone();
        }
    }
    config::load_config();
    let ffmpeg_raw = find_tool_in_clip_dirs("ffmpeg.exe");
    let ffmpeg = ensure_ffmpeg_alias(&ffmpeg_raw);
    let ffprobe = find_tool_in_clip_dirs("ffprobe.exe");

    let hevc_nvenc = test_hw_encoder_available(&ffmpeg, "hevc_nvenc");
    let h264_nvenc = test_hw_encoder_available(&ffmpeg, "h264_nvenc");
    let hevc_amf = test_hw_encoder_available(&ffmpeg, "hevc_amf");
    let h264_amf = test_hw_encoder_available(&ffmpeg, "h264_amf");
    let hevc_qsv = test_hw_encoder_available(&ffmpeg, "hevc_qsv");
    let h264_qsv = test_hw_encoder_available(&ffmpeg, "h264_qsv");
    let libx265 = test_sw_encoder_linked(&ffmpeg, "libx265");
    let libx264 = test_sw_encoder_linked(&ffmpeg, "libx264");

    let encoders = json!({
        "hevc_nvenc": hevc_nvenc,
        "h264_nvenc": h264_nvenc,
        "hevc_amf": hevc_amf,
        "h264_amf": h264_amf,
        "hevc_qsv": hevc_qsv,
        "h264_qsv": h264_qsv,
        "libx265": libx265,
        "libx264": libx264,
    });
    let mut fast = "";
    for cand in ["hevc_nvenc", "hevc_amf", "hevc_qsv", "h264_nvenc", "h264_amf", "h264_qsv", "libx264"] {
        if encoders.get(cand).and_then(Value::as_bool) == Some(true) {
            fast = cand;
            break;
        }
    }
    let mut smaller = "";
    for cand in ["libx265", "libx264"] {
        if encoders.get(cand).and_then(Value::as_bool) == Some(true) {
            smaller = cand;
            break;
        }
    }
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(1);
    let caps = json!({
        "ffmpeg": ffmpeg,
        "ffprobe": ffprobe,
        "logging": state().log_enabled.load(Ordering::Relaxed),
        "compressTmp": constants::compress_tmp_dir().to_string_lossy().to_string(),
        "authDir": constants::auth_dir().to_string_lossy().to_string(),
        "encoders": encoders,
        "fastEncoder": fast,
        "smallerEncoder": smaller,
        "videoEncodeProgress": supports_video_encode_progress(&ffmpeg),
        "cpuCount": cpu_count,
    });
    log::write(&format!(
        "capabilities: fast={fast} smaller={smaller} hevcn={} h264n={} hevca={} h264a={} hevcq={} h264q={} x265={}",
        hevc_nvenc as i32,
        h264_nvenc as i32,
        hevc_amf as i32,
        h264_amf as i32,
        hevc_qsv as i32,
        h264_qsv as i32,
        libx265 as i32
    ));
    *state().capabilities.lock().unwrap_or_else(|e| e.into_inner()) = Some((caps.clone(), now));
    *tool_paths_cache().lock().unwrap_or_else(|e| e.into_inner()) = Some((caps.clone(), now));
    caps
}

fn supports_video_encode_progress(ffmpeg: &str) -> bool {
    if ffmpeg.is_empty() {
        return false;
    }
    match invoke_native_capture(ffmpeg, &["-hide_banner", "-h", "full"], None, 5000, true, None) {
        Ok(help) => {
            help.exit_code == 0
                && help.output.iter().any(|line| line.starts_with("-stats_enc_post_fmt"))
        }
        Err(e) => {
            log::write(&format!("Compression progress capability check: {e}"));
            false
        }
    }
}

pub fn test_hw_encoder_available(ffmpeg_path: &str, encoder: &str) -> bool {
    if ffmpeg_path.is_empty() || !Path::new(ffmpeg_path).is_file() {
        return false;
    }
    let Ok(enc_args) = compression_profile::arguments(encoder, "fast", 2, 0) else {
        return false;
    };
    let mut args = vec![
        "-nostdin".to_string(),
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "color=black:s=256x256:r=30:d=1".to_string(),
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
    ];
    args.extend(enc_args);
    args.extend(["-frames:v", "30", "-f", "null", "-"].iter().map(|s| s.to_string()));

    let mut child = match Command::new(ffmpeg_path)
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log::write(&format!("Compression encoder probe failed: {encoder} {e}"));
            return false;
        }
    };
    let killer = ChildKiller::from_child(&child);
    let killer_out = killer.clone();
    let killer_err = killer.clone();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        stdout
            .map(|r| compression_output::read_bounded_for_child(r, killer_out))
            .unwrap_or_default()
    });
    let err_handle = std::thread::spawn(move || {
        stderr
            .map(|r| compression_output::read_bounded_for_child(r, killer_err))
            .unwrap_or_default()
    });
    let deadline = Instant::now() + Duration::from_millis(5000);
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break -1,
        }
    };
    let out = out_handle.join().unwrap_or_default();
    let err = err_handle.join().unwrap_or_default();
    if timed_out {
        log::write(&format!("Compression encoder probe timed out: {encoder}"));
        return false;
    }
    let available = code == 0 && !out.exceeded && !err.exceeded;
    if !available {
        log::write(&format!(
            "Compression encoder unavailable: {encoder} exit={code} {}",
            err.text
        ));
    }
    available
}

pub fn test_sw_encoder_linked(ffmpeg_path: &str, encoder: &str) -> bool {
    if ffmpeg_path.is_empty() || !Path::new(ffmpeg_path).is_file() {
        return false;
    }
    let Ok(res) = invoke_native_capture(
        ffmpeg_path,
        &["-hide_banner", "-loglevel", "quiet", "-encoders"],
        None,
        5000,
        false,
        None,
    ) else {
        return false;
    };
    if res.exit_code != 0 {
        return false;
    }
    let text = res.output.join("\n");
    let pat = format!(r"(?m)^\s*[VAS][^\s]*\s+{}\s", regex::escape(encoder));
    Regex::new(&pat).is_ok_and(|re| re.is_match(&text))
}

// downloads ffmpeg-tools.zip via WinHTTP, extracts ffmpeg.exe and ffprobe.exe, and verifies SHA-256 against pinned hashes
pub fn ensure_video_tools(target_dir: &Path) -> Result<(), String> {
    let ffmpeg_dest = target_dir.join("ffmpeg.exe");
    let ffprobe_dest = target_dir.join("ffprobe.exe");
    if video_tool_valid(&ffmpeg_dest, VIDEO_TOOLS_FFMPEG_SHA256)
        && video_tool_valid(&ffprobe_dest, VIDEO_TOOLS_FFPROBE_SHA256)
    {
        return Ok(());
    }
    fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
    let staging = constants::scratch_dir().join(format!("video-tools-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let zip_path = staging.join("ffmpeg-tools.zip");

    let res = (|| -> Result<(), String> {
        let (status, _) = winhttp::download_to_file(
            VIDEO_TOOLS_ARCHIVE_URL,
            &zip_path,
            &[],
            120_000,
            256 * 1024 * 1024,
            |_| {},
        )?;
        if !(200..300).contains(&status) {
            return Err(format!("ffmpeg tools download failed with HTTP {status}"));
        }
        let zip_file = File::open(&zip_path).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(zip_file).map_err(|e| e.to_string())?;
        let mut found_ffmpeg = false;
        let mut found_ffprobe = false;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let raw_name = entry.name().to_string();
            if raw_name.contains("..") {
                continue;
            }
            let base = Path::new(&raw_name)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let (expected_hash, target_name) = if base.eq_ignore_ascii_case("ffmpeg.exe") {
                (VIDEO_TOOLS_FFMPEG_SHA256, "ffmpeg.exe")
            } else if base.eq_ignore_ascii_case("ffprobe.exe") {
                (VIDEO_TOOLS_FFPROBE_SHA256, "ffprobe.exe")
            } else {
                continue;
            };
            let extracted = staging.join(target_name);
            let mut out = File::create(&extracted).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
            out.flush().map_err(|e| e.to_string())?;
            drop(out);
            let actual = sha256_file_hex(&extracted).map_err(|e| e.to_string())?;
            if !actual.eq_ignore_ascii_case(expected_hash) {
                return Err(format!("{target_name} SHA-256 mismatch"));
            }
            let dest = target_dir.join(target_name);
            win32::move_file_replace(&extracted, &dest).map_err(|e| e.to_string())?;
            if target_name == "ffmpeg.exe" {
                found_ffmpeg = true;
            } else {
                found_ffprobe = true;
            }
        }
        if !found_ffmpeg || !found_ffprobe {
            return Err("ffmpeg-tools.zip is missing ffmpeg.exe or ffprobe.exe".into());
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging);
    res
}

pub fn invoke_native_capture(
    exe: &str,
    arguments: &[&str],
    cancel: Option<&Arc<AtomicBool>>,
    timeout_ms: u64,
    low_priority: bool,
    mut on_stdout_line: Option<&mut dyn FnMut(&str)>,
) -> Result<NativeCaptureResult, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Cancelled".into());
    }
    let flags = if low_priority {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    } else {
        CREATE_NO_WINDOW
    };
    let mut child = Command::new(exe)
        .args(arguments)
        .creation_flags(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    let killer = ChildKiller::from_child(&child);
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneGuard(done.clone());
    let timed_out = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));

    let done_w = done.clone();
    let timed_w = timed_out.clone();
    let canc_w = cancelled.clone();
    let cancel_ext = cancel.cloned();
    let killer_w = killer.clone();
    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        let limit = Duration::from_millis(timeout_ms);
        while !done_w.load(Ordering::Acquire) {
            if cancel_ext.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                canc_w.store(true, Ordering::Relaxed);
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
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });

    let mut stdout_text = String::new();
    if let Some(stdout_pipe) = child.stdout.take() {
        if let Some(ref mut cb) = on_stdout_line {
            let mut br = BufReader::new(stdout_pipe);
            let mut line = String::new();
            loop {
                line.clear();
                match br.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line.ends_with('\n') {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            cb(trimmed);
                        } else {
                            stdout_text.push_str(&line);
                        }
                    }
                }
            }
        } else {
            let mut r = stdout_pipe;
            let _ = r.read_to_string(&mut stdout_text);
        }
    }

    let status_res = child.wait().map_err(|e| e.to_string());
    done.store(true, Ordering::Release);
    let _ = watchdog.join();
    let stderr_text = stderr_thread.join().unwrap_or_default();
    let status = status_res?;

    if cancelled.load(Ordering::Relaxed) || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Cancelled".into());
    }
    if timed_out.load(Ordering::Relaxed) {
        return Err(locales::message("storage.externalToolExceededItsTimeLimit", &[]));
    }
    let combined = format!("{stdout_text}{stderr_text}");
    let lines: Vec<String> = combined.split('\n').map(|l| l.trim_end_matches('\r').to_string()).collect();
    Ok(NativeCaptureResult {
        exit_code: status.code().unwrap_or(-1),
        output: lines,
    })
}

pub fn invoke_native_progress(
    exe: &str,
    arguments: &[String],
    mut on_stdout_line: impl FnMut(&str),
    cancel: Option<&Arc<AtomicBool>>,
    timeout_ms: u64,
    working_dir: Option<&Path>,
) -> Result<NativeCaptureResult, String> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Cancelled".into());
    }
    let mut cmd = Command::new(exe);
    cmd.args(arguments)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(wd) = working_dir {
        cmd.current_dir(wd);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let killer = ChildKiller::from_child(&child);
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneGuard(done.clone());
    let timed_out = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));

    let done_w = done.clone();
    let timed_w = timed_out.clone();
    let canc_w = cancelled.clone();
    let cancel_ext = cancel.cloned();
    let killer_w = killer.clone();
    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        let limit = Duration::from_millis(timeout_ms);
        while !done_w.load(Ordering::Acquire) {
            if cancel_ext.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                canc_w.store(true, Ordering::Relaxed);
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
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });

    if let Some(stdout_pipe) = child.stdout.take() {
        let mut br = BufReader::new(stdout_pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match br.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    on_stdout_line(line.trim_end_matches(['\r', '\n']));
                }
            }
        }
    }

    let status_res = child.wait().map_err(|e| e.to_string());
    done.store(true, Ordering::Release);
    let _ = watchdog.join();
    let err_text = stderr_thread.join().unwrap_or_default();
    let status = status_res?;

    if cancelled.load(Ordering::Relaxed) || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err("Cancelled".into());
    }
    if timed_out.load(Ordering::Relaxed) {
        return Err(locales::message("storage.externalToolExceededItsTimeLimit", &[]));
    }
    let lines: Vec<String> = err_text.split('\n').map(|l| l.trim_end_matches('\r').to_string()).collect();
    Ok(NativeCaptureResult {
        exit_code: status.code().unwrap_or(-1),
        output: lines,
    })
}

pub fn get_video_duration_sec(ffmpeg: &str, path: &Path) -> f64 {
    get_video_duration_sec_cancellable(ffmpeg, path, None)
}

pub fn get_video_duration_sec_cancellable(
    ffmpeg: &str,
    path: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> f64 {
    static DUR_RE: OnceLock<Regex> = OnceLock::new();
    let re = DUR_RE.get_or_init(|| Regex::new(r"Duration:\s*(\d+):(\d{2}):(\d{2}(?:\.\d+)?)").unwrap());
    let path_str = path.to_string_lossy();
    let Ok(probe) = invoke_native_capture(ffmpeg, &["-hide_banner", "-i", &path_str], cancel, 30_000, false, None) else {
        return 0.0;
    };
    let text = probe.output.join("\n");
    let Some(caps) = re.captures(&text) else {
        return 0.0;
    };
    let h: f64 = caps[1].parse().unwrap_or(0.0);
    let m: f64 = caps[2].parse().unwrap_or(0.0);
    let s: f64 = caps[3].parse().unwrap_or(0.0);
    h * 3600.0 + m * 60.0 + s
}

pub fn get_video_metadata(ffprobe: &str, ffmpeg: &str, path: &Path) -> VideoMetadata {
    get_video_metadata_cancellable(ffprobe, ffmpeg, path, None)
}

pub fn get_video_metadata_cancellable(
    ffprobe: &str,
    ffmpeg: &str,
    path: &Path,
    cancel: Option<&Arc<AtomicBool>>,
) -> VideoMetadata {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return VideoMetadata::default();
    }
    if !ffprobe.trim().is_empty() && Path::new(ffprobe).is_file() {
        let path_str = path.to_string_lossy();
        if let Ok(probe) = invoke_native_capture(
            ffprobe,
            &["-v", "error", "-show_entries", "format=duration", "-of", "json", &path_str],
            cancel,
            30_000,
            false,
            None,
        ) && probe.exit_code == 0
            && !probe.output.is_empty()
            && let Ok(obj) = serde_json::from_str::<Value>(&probe.output.join("\n"))
            && let Some(dur_str) = obj
                .get("format")
                .and_then(|f| f.get("duration"))
                .and_then(Value::as_str)
            && let Ok(dur) = dur_str.parse::<f64>()
            && dur > 0.0
        {
            return VideoMetadata {
                ok: true,
                duration: dur,
                source: "ffprobe".into(),
            };
        }
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return VideoMetadata::default();
    }
    let dur = get_video_duration_sec_cancellable(ffmpeg, path, cancel);
    VideoMetadata {
        ok: dur > 0.0,
        duration: dur,
        source: "ffmpeg".into(),
    }
}

fn read_compress_comment(ffprobe: &str, path: &Path) -> Option<String> {
    let _reader = crate::editor::job_coordinator::read_source(path);
    let path_str = path.to_string_lossy();
    let mut child = Command::new(ffprobe)
        .args([
            "-v", "error",
            "-show_entries", "format_tags=comment",
            "-of", "default=nokey=1:noprint_wrappers=1",
            &path_str,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let killer = ChildKiller::from_child(&child);
    let killer_out = killer.clone();
    let killer_err = killer.clone();
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let out_h = std::thread::spawn(move || compression_output::read_bounded_for_child(stdout, killer_out));
    let err_h = std::thread::spawn(move || compression_output::read_bounded_for_child(stderr, killer_err));
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut timed_out = false;
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break -1;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break -1,
        }
    };
    let out = out_h.join().ok()?;
    let err = err_h.join().ok()?;
    if timed_out || code != 0 || out.exceeded || out.truncated || err.exceeded {
        return None;
    }
    Some(out.text.trim().to_string())
}

pub fn get_compress_marker(path: &Path) -> CompressMarker {
    let mut result = CompressMarker::default();
    if !path.is_file() {
        return result;
    }
    let Some(ffprobe) = ffprobe_exe() else {
        return result;
    };
    let ffprobe_str = ffprobe.to_string_lossy();
    let Some(raw) = read_compress_comment(&ffprobe_str, path) else {
        return result;
    };
    result.ok = true;
    let Some(rest) = raw.strip_prefix(MARKER_PREFIX) else {
        return result;
    };
    let parts: Vec<&str> = rest.splitn(3, ':').collect();
    let mode = parts[0].trim().to_ascii_lowercase();
    if mode != "fast" && mode != "slow" {
        return result;
    }
    result.mode = mode;
    if parts.len() >= 2
        && let Ok(ts) = parts[1].trim().parse::<i64>()
        && ts > 0
    {
        result.ts = ts;
    }
    if parts.len() >= 3
        && let Ok(pre) = parts[2].trim().parse::<i64>()
        && pre > 0
    {
        result.pre = pre;
    }
    result
}

// two-pass bitrate-targeted compression for uploads that exceed the host size limit
pub fn compress_video_for_target(
    input: &Path,
    output: &Path,
    target_bytes: i64,
    profile_hint: &str,
    cancel: &AtomicBool,
    on_progress: impl Fn(i32, &str),
) -> Result<Value, String> {
    if !input.is_file() {
        return Err(locales::message("common.clipNotFound", &[]));
    }
    let tools = get_tool_paths();
    let ffmpeg = tools
        .get("ffmpeg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ffprobe = tools
        .get("ffprobe")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ffmpeg.is_empty() || !Path::new(&ffmpeg).is_file() {
        return Err(locales::message("clips.ffmpegNotFoundInClipFolder", &[]));
    }
    let meta = get_video_metadata(&ffprobe, &ffmpeg, input);
    if meta.duration < 1.0 {
        return Err(locales::message("storage.couldNotReadVideoDurationFor", &[]));
    }
    let bitrates = compression_profile::compute_target_bitrates(target_bytes, meta.duration)?;
    let preset = match profile_hint {
        "smaller" | "slow" => "medium",
        _ => "veryfast",
    };

    let pass_dir = constants::compress_tmp_dir();
    let _ = fs::create_dir_all(&pass_dir);
    let pass_id = uuid::Uuid::new_v4().simple().to_string();
    let pass_log = pass_dir.join(format!("ffmpeg-pass-{pass_id}"));
    let pass_log_str = pass_log.to_string_lossy().to_string();
    let in_str = input.to_string_lossy().to_string();
    let out_str = output.to_string_lossy().to_string();

    if let Some(parent) = output.parent() {
        let _ = fs::create_dir_all(parent);
    }

    on_progress(1, "analyzing");

    let run_pass = |argv: Vec<String>, phase: &str, pass: i32, start_pct: i32, end_pct: i32| -> Result<(), String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        let mut with_prog = argv;
        with_prog.push("-progress".into());
        with_prog.push("pipe:1".into());
        with_prog.push("-nostats".into());

        let mut child = Command::new(&ffmpeg)
            .args(&with_prog)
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
        let killer = ChildKiller::from_child(&child);
        let done = Arc::new(AtomicBool::new(false));
        let _done_guard = DoneGuard(done.clone());
        let timed_out = AtomicBool::new(false);
        let start = Instant::now();
        let stderr_pipe = child.stderr.take();
        let stdout_pipe = child.stdout.take();
        let duration_us = (meta.duration * 1_000_000.0).max(1.0);
        let mut last_pct = -1;

        let stderr = std::thread::scope(|scope| {
            let done_w = done.clone();
            let killer_w = killer.clone();
            let killer_err = killer.clone();
            let timed_ref = &timed_out;
            let cancel_ref = cancel;
            let watchdog = scope.spawn(move || {
                let limit = Duration::from_secs(7200);
                while !done_w.load(Ordering::Acquire) {
                    if cancel_ref.load(Ordering::Relaxed) {
                        killer_w.kill();
                        break;
                    }
                    if start.elapsed() >= limit {
                        timed_ref.store(true, Ordering::Relaxed);
                        killer_w.kill();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            });
            let stderr_thread = scope.spawn(move || {
                stderr_pipe
                    .map(|r| crate::storage::compression_output::read_bounded_for_child(r, killer_err).text)
                    .unwrap_or_default()
            });

            if let Some(sp) = stdout_pipe {
                let mut br = BufReader::new(sp);
                let mut line = String::new();
                loop {
                    line.clear();
                    match br.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            if let Some(rest) = trimmed.strip_prefix("out_time_us=")
                                && let Ok(us) = rest.parse::<f64>()
                                && !cancel.load(Ordering::Relaxed)
                            {
                                let frac = (us / duration_us).clamp(0.0, 1.0);
                                let pct = (start_pct as f64 + (end_pct - start_pct) as f64 * frac)
                                    .floor() as i32;
                                if pct != last_pct {
                                    last_pct = pct;
                                    on_progress(pct, phase);
                                }
                            }
                        }
                    }
                }
            }
            let status_res = child.wait().map_err(|e| e.to_string());
            done.store(true, Ordering::Relaxed);
            let _ = watchdog.join();
            let err_text = stderr_thread.join().unwrap_or_default();
            (status_res, err_text)
        });
        let (status_res, stderr) = stderr;
        let status = status_res?;
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        if timed_out.load(Ordering::Relaxed) {
            return Err(locales::message("storage.compressionExceededItsTimeLimit", &[]));
        }
        if !stderr.is_empty() {
            log::write_area(&format!("compress-upload {phase} stderr: {stderr}"), "compress", "");
        }
        on_progress(end_pct, phase);
        let code = status.code().unwrap_or(-1);
        if code != 0 {
            return Err(locales::message(
                "clips.compressionPassFailed",
                &[("pass", pass.to_string()), ("code", code.to_string())],
            ));
        }
        Ok(())
    };

    let pass1 = vec![
        "-y".into(), "-hide_banner".into(), "-i".into(), in_str.clone(),
        "-map".into(), "0:v:0".into(), "-c:v".into(), "libx264".into(),
        "-preset".into(), preset.into(), "-b:v".into(), format!("{}k", bitrates.video_kbps),
        "-pass".into(), "1".into(), "-passlogfile".into(), pass_log_str.clone(),
        "-an".into(), "-f".into(), "null".into(), "NUL".into(),
    ];
    let pass2 = vec![
        "-y".into(), "-hide_banner".into(), "-i".into(), in_str,
        "-map".into(), "0:v:0".into(), "-map".into(), "0:a:0?".into(),
        "-c:v".into(), "libx264".into(), "-preset".into(), preset.into(),
        "-b:v".into(), format!("{}k", bitrates.video_kbps),
        "-pass".into(), "2".into(), "-passlogfile".into(), pass_log_str,
        "-c:a".into(), "aac".into(), "-b:a".into(), format!("{}k", bitrates.audio_kbps),
        "-movflags".into(), "+faststart".into(), out_str,
    ];

    let result = (|| -> Result<Value, String> {
        run_pass(pass1, "compress pass 1", 1, 2, 49)?;
        run_pass(pass2, "compress pass 2", 2, 50, 94)?;
        let out_meta = fs::metadata(output)
            .map_err(|_| locales::message("clips.ffmpegProducedNoOutput", &[]))?;
        let out_bytes = out_meta.len() as i64;
        if out_bytes <= 0 {
            return Err(locales::message("storage.compressedFileIsEmpty", &[]));
        }
        if target_bytes > 0 && out_bytes > target_bytes {
            let mb = (out_bytes as f64 / 1024.0 / 1024.0).ceil() as i64;
            let cap_mb = target_bytes / 1024 / 1024;
            return Err(locales::message(
                "clips.compressedFileStillTooBig",
                &[("size", mb.to_string()), ("limit", cap_mb.to_string())],
            ));
        }
        on_progress(100, "done");
        Ok(json!({
            "ok": true,
            "bytes": out_bytes,
            "duration": meta.duration,
            "videoKbps": bitrates.video_kbps,
            "audioKbps": bitrates.audio_kbps,
        }))
    })();

    // remove two-pass log files regardless of outcome
    let prefix = format!("ffmpeg-pass-{pass_id}");
    if let Ok(entries) = fs::read_dir(&pass_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
            {
                let _ = fs::remove_file(&p);
            }
        }
    }
    result
}
