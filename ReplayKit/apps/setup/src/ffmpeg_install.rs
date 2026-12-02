// install ffmpeg.exe + ffprobe.exe into the helper dir
use crate::config;
use crate::download;
use crate::win32;
use replaykit_shared::values::{
    VIDEO_TOOLS_ARCHIVE_URL, VIDEO_TOOLS_ENCODER_ALIAS, VIDEO_TOOLS_FFMPEG_SHA256,
    VIDEO_TOOLS_FFPROBE_SHA256,
};
use replaykit_shared::windows_env;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zip::ZipArchive;

// size caps so a hijacked url/archive cant fill the users disk.
const MAX_ARCHIVE_BYTES: i64 = 130 * 1024 * 1024;
const MAX_TOOL_BYTES: i64 = 110 * 1024 * 1024;
const PROGRESS_INTERVAL_BYTES: i64 = 5 * 1024 * 1024;
const PROGRESS_INTERVAL_SECONDS: f64 = 0.5;

// next to the helper exe, where Compression.FindToolInClipDirs of the helper looks first (Constants.HelperRoot)
fn helper_dir() -> PathBuf {
    config::helper_exe()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn tools() -> [(&'static str, PathBuf, &'static str); 2] {
    let dir = helper_dir();
    [
        ("ffmpeg.exe", dir.join("ffmpeg.exe"), VIDEO_TOOLS_FFMPEG_SHA256),
        ("ffprobe.exe", dir.join("ffprobe.exe"), VIDEO_TOOLS_FFPROBE_SHA256),
    ]
}

fn already_installed() -> bool {
    windows_env::video_tools_installed(&helper_dir())
}

fn format_size(num_bytes: i64) -> String {
    let mut value = num_bytes.max(0) as f64;
    for unit in ["B", "KB", "MB"] {
        if value < 1024.0 {
            return if unit == "B" {
                format!("{} {unit}", value as i32)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} GB")
}

fn format_duration(seconds: f64) -> String {
    if seconds < 0.0 || seconds.is_infinite() || seconds.is_nan() {
        return "--:--".into();
    }
    let total = seconds as i32;
    let mut minutes = total / 60;
    let secs = total % 60;
    let hours = minutes / 60;
    minutes %= 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

fn download_progress_line(total: i64, expected_len: i64, started_at: Instant) -> String {
    let elapsed = started_at.elapsed().as_secs_f64().max(0.001);
    let rate = total as f64 / elapsed;
    if expected_len > 0 {
        let pct = ((total as f64 / expected_len as f64) * 100.0).clamp(0.0, 100.0);
        let filled = ((pct / 100.0) * 24.0).round() as usize;
        let bar = format!("{}{}", "#".repeat(filled), "-".repeat(24usize.saturating_sub(filled)));
        let remaining = (expected_len - total).max(0);
        let eta = if rate > 0.0 {
            remaining as f64 / rate
        } else {
            f64::INFINITY
        };
        return format!(
            "Downloading ffmpeg tools [{bar}] {pct:5.1}% {} / {} @ {}/s ETA {}",
            format_size(total),
            format_size(expected_len),
            format_size(rate as i64),
            format_duration(eta)
        );
    }
    format!(
        "Downloading ffmpeg tools {} @ {}/s",
        format_size(total),
        format_size(rate as i64)
    )
}

// stream a replaykit-hosted ffmpeg archive with live progress.
fn download_archive(url: &str, log: &mut dyn FnMut(&str)) -> Option<PathBuf> {
    let dir = helper_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        log(&format!("warn: FFmpeg archive download error: {e}: {url}"));
        return None;
    }
    let tmp_path = dir.join(format!(
        "ffmpeg-tools.{}.zip.download",
        uuid::Uuid::new_v4().simple()
    ));
    let mut next_log = PROGRESS_INTERVAL_BYTES;
    let mut last_log_at = Instant::now();
    let started_at = last_log_at;
    let mut cb = |total: i64, expected_len: i64| {
        let now = Instant::now();
        if total >= next_log
            || now.duration_since(last_log_at).as_secs_f64() >= PROGRESS_INTERVAL_SECONDS
        {
            log(&download_progress_line(total, expected_len, started_at));
            next_log = total + PROGRESS_INTERVAL_BYTES;
            last_log_at = now;
        }
    };
    match download::save(
        url,
        &tmp_path,
        MAX_ARCHIVE_BYTES,
        Duration::from_secs(90),
        0,
        Some(&mut cb),
        None,
    ) {
        Ok(()) => {
            let size = fs::metadata(&tmp_path).map(|m| m.len() as i64).unwrap_or(0);
            log(&download_progress_line(size, size, started_at));
            Some(tmp_path)
        }
        Err(e) => {
            log(&format!("warn: FFmpeg archive download error: {e}: {url}"));
            if tmp_path.is_file() {
                let _ = fs::remove_file(&tmp_path);
            }
            None
        }
    }
}

fn extract_archive(archive: &Path, log: &mut dyn FnMut(&str)) -> bool {
    let dir = helper_dir();
    let mut tmp_paths: Vec<PathBuf> = Vec::new();
    let res = (|| -> Result<bool, String> {
        let file = File::open(archive).map_err(|e| e.to_string())?;
        let mut zf = ZipArchive::new(file).map_err(|e| e.to_string())?;
        let mut infos: HashMap<String, usize> = HashMap::new();
        for i in 0..zf.len() {
            if let Ok(e) = zf.by_index(i)
                && let Some(fname) = Path::new(e.name()).file_name().and_then(|s| s.to_str())
            {
                infos.insert(fname.to_ascii_lowercase(), i);
            }
        }
        for (name, dst, expected_sha256) in tools() {
            if windows_env::video_tool_valid(&dst, expected_sha256) {
                continue;
            }
            let Some(&idx) = infos.get(&name.to_ascii_lowercase()) else {
                log(&format!("warn: {name} missing from FFmpeg archive"));
                return Ok(false);
            };
            let mut info = zf.by_index(idx).map_err(|e| e.to_string())?;
            let size = info.size() as i64;
            if size <= 0 || size > MAX_TOOL_BYTES {
                log(&format!("warn: {name} has an unexpected archive size"));
                return Ok(false);
            }

            let tmp = dir.join(format!("{name}.{}.extract", uuid::Uuid::new_v4().simple()));
            tmp_paths.push(tmp.clone());
            let mut total: i64 = 0;
            let mut hasher = Sha256::new();
            {
                let mut out_file = File::create(&tmp).map_err(|e| e.to_string())?;
                let mut buffer = vec![0u8; 1024 * 1024];
                loop {
                    let read = info.read(&mut buffer).map_err(|e| e.to_string())?;
                    if read == 0 {
                        break;
                    }
                    total += read as i64;
                    if total > MAX_TOOL_BYTES {
                        log(&format!(
                            "warn: {name} exceeded {} MB cap while extracting",
                            MAX_TOOL_BYTES / (1024 * 1024)
                        ));
                        return Ok(false);
                    }
                    hasher.update(&buffer[..read]);
                    out_file.write_all(&buffer[..read]).map_err(|e| e.to_string())?;
                }
            }
            let actual: String = hasher
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if !actual.eq_ignore_ascii_case(expected_sha256) {
                log(&format!("warn: {name} hash mismatch after extract: {actual}"));
                return Ok(false);
            }

            // the encoder alias is a hard link to the old ffmpeg, so it goes with it and the helper links the new one
            if name == "ffmpeg.exe" {
                let _ = fs::remove_file(dir.join(VIDEO_TOOLS_ENCODER_ALIAS));
            }
            win32::move_file_replace(&tmp, &dst).map_err(|e| e.to_string())?;
            tmp_paths.retain(|p| p != &tmp);
            log(&format!("installed -> {}", dst.display()));
        }
        Ok(already_installed())
    })();

    for tmp in tmp_paths {
        if tmp.is_file() {
            let _ = fs::remove_file(&tmp);
        }
    }

    match res {
        Ok(ok) => ok,
        Err(e) => {
            log(&format!("warn: FFmpeg archive extract failed: {e}"));
            false
        }
    }
}

fn download_and_extract_tools(log: &mut dyn FnMut(&str)) -> bool {
    for url in [VIDEO_TOOLS_ARCHIVE_URL] {
        log(&format!("  {url}"));
        let Some(archive) = download_archive(url, log) else {
            continue;
        };
        let ok = extract_archive(&archive, log);
        if archive.is_file() {
            let _ = fs::remove_file(&archive);
        }
        if ok {
            return true;
        }
    }
    log("warn: ReplayKit ffmpeg-tools.zip was unavailable or invalid");
    log("Check your connection and run the installer again to repair the video tools.");
    false
}

fn log_existing_tools(log: &mut dyn FnMut(&str)) {
    for (name, dst, expected_sha256) in tools() {
        if windows_env::video_tool_valid(&dst, expected_sha256) {
            log(&format!("{name} already present at {}", dst.display()));
        } else if dst.is_file() {
            log(&format!("warn: {name} hash mismatch; replacing it"));
        }
    }
}

// install ffmpeg.exe + ffprobe.exe next to the helper.
pub fn install_ffmpeg(log: &mut dyn FnMut(&str)) -> bool {
    if already_installed() {
        log_existing_tools(log);
        return true;
    }

    let _ = fs::create_dir_all(helper_dir());
    log("installing ffmpeg tools...");

    let ok = download_and_extract_tools(log);
    if !ok {
        log("FFmpeg and FFprobe could not be installed or verified; trimming and compression are unavailable.");
    }
    ok
}
