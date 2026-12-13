// clip path resolution, clips_db.json named-mutex store, file identity, MP4 audio track counting and ffprobe/ffmpeg lookup
use crate::clips::{clip_renames, clip_store};
use crate::config;
use crate::locales;
use crate::log;
use crate::state::{constants, state};
use chrono::Utc;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

pub const LINK_IDENTITY_KEY: &str = "link_identity";

#[derive(Clone, Debug)]
pub struct SafeClipPath {
    pub name: String,
    pub full: PathBuf,
    pub root: PathBuf,
}

pub fn folder_key(folder: &Path) -> String {
    clip_store::folder_key(folder)
}

pub fn read_folder_db(folder: &Path) -> Result<Map<String, Value>, String> {
    let db_path = config::get_db_path();
    clip_store::read_folder(&db_path, folder, |scoped| Ok(scoped.clone()))
        .map_err(|e| e.to_string())
}

pub fn update_folder_db<F: FnOnce(&mut Map<String, Value>) -> bool>(
    folder: &Path,
    change: F,
) -> Result<bool, String> {
    let _meta_guard = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
    let db_path = config::get_db_path();
    clip_store::update_folder(&db_path, folder, |scoped| Ok(change(scoped)))
        .map_err(|e| e.to_string())
}

pub fn invalidate_clips_cache() {
    let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
    cm.clips_db_cache = None;
    cm.clips_db_cache_sig.clear();
}

pub fn set_transcode(db_path: &Path, shortcode: &str, status: i32, percent: i32) -> Result<bool, String> {
    clip_store::set_transcode_checked(db_path, shortcode, status, percent).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
pub fn mark_uploaded(
    root: &Path,
    name: &str,
    url: &str,
    file_identity: &str,
    shortcode: Option<&str>,
    ready: Option<bool>,
    transcode_status: Option<i32>,
    transcode_percent: Option<i32>,
    retention_days: Option<i32>,
) {
    let ret = retention_days.unwrap_or_else(constants::get_effective_retention_days);
    let _ = update_folder_db(root, |db| {
        let mut entry = Map::new();
        entry.insert("url".into(), Value::String(url.to_string()));
        entry.insert(LINK_IDENTITY_KEY.into(), Value::String(file_identity.to_string()));
        entry.insert("uploaded_at".into(), json!(Utc::now().timestamp()));
        entry.insert("retention_days".into(), json!(ret));
        if let Some(sc) = shortcode {
            entry.insert("shortcode".into(), Value::String(sc.to_string()));
        }
        if let Some(r) = ready {
            entry.insert("ready".into(), Value::Bool(r));
        }
        if let Some(ts) = transcode_status {
            entry.insert("transcode_status".into(), json!(ts));
        }
        if let Some(tp) = transcode_percent {
            entry.insert("transcode_percent".into(), json!(tp));
        }
        if let Some(prev) = db.get(name).and_then(Value::as_object) {
            for k in ["capture", "cmp_mode", "cmp_mtime", "cmp_ts", "cmp_pre", "cmp_ver", "filed"] {
                if let Some(v) = prev.get(k) {
                    entry.insert(k.into(), v.clone());
                }
            }
        }
        db.insert(name.to_string(), Value::Object(entry));
        true
    });
    invalidate_clips_cache();
}

pub fn library_root(dir: &Path) -> PathBuf {
    let clip_dir = config::get_clip_dir();
    if let Some(parent) = dir.parent()
        && parent
            .to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(clip_dir.to_string_lossy().trim_end_matches(['\\', '/']))
    {
        return clip_dir;
    }
    dir.to_path_buf()
}

pub fn get_link(name: &str, folder: &Path) -> Option<String> {
    let root = library_root(folder);
    read_folder_db(&root).ok().and_then(|db| {
        db.get(name)
            .and_then(Value::as_object)
            .and_then(|e| e.get("url"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    })
}

pub fn remove_link(name: &str, expected_url: Option<&str>, folder: Option<&Path>) -> bool {
    if name.trim().is_empty() {
        return false;
    }
    let base = folder
        .map(library_root)
        .unwrap_or_else(config::get_clip_dir);
    let ok = update_folder_db(&base, |db| {
        let Some(entry) = db.get_mut(name).and_then(Value::as_object_mut) else {
            return false;
        };
        if let Some(exp) = expected_url
            && entry.get("url").and_then(Value::as_str) != Some(exp)
        {
            return false;
        }
        for k in [
            "url",
            "uploaded_at",
            "retention_days",
            "shortcode",
            LINK_IDENTITY_KEY,
            "ready",
            "transcode_status",
            "transcode_percent",
            "failed",
            "transcode_error",
        ] {
            entry.remove(k);
        }
        if entry.is_empty() {
            db.remove(name);
        }
        true
    })
    .unwrap_or(false);
    if ok {
        invalidate_clips_cache();
    }
    ok
}

fn is_safe_filename(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if raw
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control())
    {
        return None;
    }
    let name = raw.trim();
    if name.is_empty() || name.len() > 255 || name == "." || name == ".." {
        return None;
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !constants::is_allowed_ext(&ext) {
        return None;
    }
    Some(name.to_string())
}

fn game_folders(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(db) = read_folder_db(root) else {
        return out;
    };
    let Some(folders) = db.get("@folders").and_then(Value::as_object) else {
        return out;
    };
    let mut names: Vec<&String> = folders.keys().collect();
    names.sort_by_key(|a| a.to_ascii_lowercase());
    for name in names {
        let dir = root.join(name);
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && meta.is_dir()
            && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
        {
            out.push(dir);
        }
    }
    out
}

pub fn resolve_safe_clip_path(raw: Option<&str>, folder: Option<&Path>) -> Option<SafeClipPath> {
    let name = is_safe_filename(raw?)?;
    let root = folder
        .map(Path::to_path_buf)
        .unwrap_or_else(config::get_clip_dir);
    let direct = root.join(&name);
    let full = if direct.is_file() {
        direct
    } else {
        let mut found = direct;
        for sub in game_folders(&root) {
            let cand = sub.join(&name);
            if cand.is_file() {
                found = cand;
                break;
            }
        }
        found
    };
    if let Ok(meta) = fs::symlink_metadata(&full)
        && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
    {
        return None;
    }
    Some(SafeClipPath { name, full, root })
}

fn is_library_clip_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let ext = Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    constants::is_allowed_ext(&ext)
        && !lower.starts_with("_replaykit_")
        && !lower.starts_with("_compress_tmp_")
        && !lower.starts_with("_trim_tmp_")
}

pub fn find_latest_clip() -> Option<SafeClipPath> {
    let root = config::get_clip_dir();
    if !root.is_dir() {
        return None;
    }
    let mut dirs = vec![root.clone()];
    dirs.extend(game_folders(&root));
    let mut best: Option<(SystemTime, String, PathBuf)> = None;
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_library_clip_name(name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                continue;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let better = match &best {
                None => true,
                Some((bt, bn, _)) => {
                    mtime > *bt
                        || (mtime == *bt && name.to_ascii_lowercase() < bn.to_ascii_lowercase())
                }
            };
            if better {
                best = Some((mtime, name.to_string(), path));
            }
        }
    }
    best.map(|(_, name, full)| SafeClipPath { name, full, root })
}

// returns the NTFS file identity matching ClipRenames.Identity
pub fn file_identity(path: &Path) -> Option<String> {
    clip_renames::identity(path)
}

// lightweight MP4 moov/trak/mdia/hdlr audio track counter
pub fn mp4_count_audio_tracks(path: &Path) -> usize {
    let Ok(mut f) = OpenOptions::new().read(true).open(path) else {
        return 0;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return 0;
    };
    let Some((moov_start, moov_end)) = find_mp4_box(&mut f, 0, len, b"moov") else {
        return 0;
    };
    let mut audio = 0usize;
    for (btype, pstart, bend) in iter_mp4_boxes(&mut f, moov_start, moov_end) {
        if &btype != b"trak" {
            continue;
        }
        let Some((mdia_start, mdia_end)) = find_mp4_box(&mut f, pstart, bend, b"mdia") else {
            continue;
        };
        let Some((hdlr_start, hdlr_end)) = find_mp4_box(&mut f, mdia_start, mdia_end, b"hdlr") else {
            continue;
        };
        if hdlr_start + 12 > hdlr_end {
            continue;
        }
        let mut buf = [0u8; 4];
        if f.seek(SeekFrom::Start(hdlr_start + 8)).is_ok()
            && f.read_exact(&mut buf).is_ok()
            && &buf == b"soun"
        {
            audio += 1;
        }
    }
    audio
}

fn iter_mp4_boxes(f: &mut File, start: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut boxes = Vec::new();
    let mut pos = start;
    let mut head = [0u8; 8];
    while pos + 8 <= end {
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(&mut head).is_err() {
            break;
        }
        let raw_size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let btype = [head[4], head[5], head[6], head[7]];
        let (size, header) = if raw_size == 1 {
            let mut ext = [0u8; 8];
            if f.read_exact(&mut ext).is_err() {
                break;
            }
            (u64::from_be_bytes(ext), 16u64)
        } else if raw_size == 0 {
            (end - pos, 8u64)
        } else {
            (raw_size, 8u64)
        };
        if size < header || size > end - pos {
            break;
        }
        boxes.push((btype, pos + header, pos + size));
        pos += size;
    }
    boxes
}

fn find_mp4_box(f: &mut File, start: u64, end: u64, target: &[u8; 4]) -> Option<(u64, u64)> {
    iter_mp4_boxes(f, start, end)
        .into_iter()
        .find(|(t, _, _)| t == target)
        .map(|(_, s, e)| (s, e))
}

pub fn find_tool(exe_name: &str) -> Option<PathBuf> {
    let in_helper = constants::helper_root().join(exe_name);
    if in_helper.is_file() {
        return Some(in_helper);
    }
    let in_clips = config::get_clip_dir().join(exe_name);
    if in_clips.is_file() {
        return Some(in_clips);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn run_native_capture(
    exe: &Path,
    args: &[&str],
    cancel: &Arc<AtomicBool>,
    timeout_ms: u64,
) -> Result<(i32, String), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let res = crate::clips::util::run_native_capture(
        exe,
        args,
        timeout_ms,
        false,
        Some(cancel.as_ref()),
    )
    .map_err(|e| {
        if e.kind() == std::io::ErrorKind::Interrupted {
            "Cancelled".to_string()
        } else {
            e.to_string()
        }
    })?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if res.timed_out {
        return Err(locales::message("storage.externalToolExceededItsTimeLimit", &[]));
    }
    Ok((res.exit_code, res.output.join("\n")))
}

pub fn probe_video_duration(path: &Path) -> Option<(f64, &'static str)> {
    let never = Arc::new(AtomicBool::new(false));
    probe_video_duration_cancellable(path, &never)
}

pub fn probe_video_duration_cancellable(
    path: &Path,
    cancel: &Arc<AtomicBool>,
) -> Option<(f64, &'static str)> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let path_s = path.to_string_lossy().into_owned();
    if let Some(ffprobe) = find_tool("ffprobe.exe")
        && let Ok((0, out)) = run_native_capture(
            &ffprobe,
            &["-v", "error", "-show_entries", "format=duration", "-of", "json", &path_s],
            cancel,
            30_000,
        )
        && let Ok(val) = serde_json::from_str::<Value>(&out)
        && let Some(dur_s) = val.pointer("/format/duration").and_then(Value::as_str)
        && let Ok(d) = dur_s.parse::<f64>()
        && d > 0.0
    {
        return Some((d, "ffprobe"));
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if let Some(ffmpeg) = find_tool("ffmpeg.exe")
        && let Ok((_, out)) =
            run_native_capture(&ffmpeg, &["-hide_banner", "-i", &path_s], cancel, 30_000)
    {
        static DUR_RE: OnceLock<Regex> = OnceLock::new();
        let re = DUR_RE.get_or_init(|| Regex::new(r"Duration:\s*(\d+):(\d{2}):(\d{2}(?:\.\d+)?)").unwrap());
        if let Some(caps) = re.captures(&out) {
            let h: f64 = caps[1].parse().unwrap_or(0.0);
            let m: f64 = caps[2].parse().unwrap_or(0.0);
            let s: f64 = caps[3].parse().unwrap_or(0.0);
            let total = h * 3600.0 + m * 60.0 + s;
            if total > 0.0 {
                return Some((total, "ffmpeg"));
            }
        }
    }
    log::write(&format!("probe_video_duration: no duration for {}", path.display()));
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_native_capture_drains_large_stdout_and_stderr() {
        let cmd = Path::new(r"C:\Windows\System32\cmd.exe");
        let cancel = Arc::new(AtomicBool::new(false));
        let script = "for /L %i in (1,1,2600) do @(echo O_012345678901234567890123456789012345678901234567890123456789 & echo E_012345678901234567890123456789012345678901234567890123456789>&2)";
        let (code, out) = run_native_capture(cmd, &["/C", script], &cancel, 15_000).unwrap();
        assert_eq!(code, 0);
        assert!(out.len() > 256 * 1024, "expected >256 KB output, got {}", out.len());
    }
}
