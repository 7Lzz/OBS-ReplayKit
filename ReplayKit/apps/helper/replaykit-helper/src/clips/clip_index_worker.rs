// rebuilds clips_index.json (per-clip ffprobe metadata cache: duration/width/height/fps/codec) for whatever in the clip folder is not already indexed at its current size+mtime. runs in the background without holding shared state locks
use crate::clips::{clip_files, library, mp4_tracks, util};
use crate::config;
use crate::locales;
use crate::state::constants;
use serde_json::{Map, Value, json};
use std::fs::{self, Metadata};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

const FAILED_RETRY_SECONDS: i64 = 21_600;

fn convert_rate_to_f64(rate: &str) -> f64 {
    let trimmed = rate.trim();
    if trimmed.is_empty() || trimmed == "0/0" {
        return 0.0;
    }
    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let Ok(num) = num_s.parse::<f64>() else {
            return 0.0;
        };
        let Ok(den) = den_s.parse::<f64>() else {
            return 0.0;
        };
        if den <= 0.0 || !num.is_finite() || !den.is_finite() {
            return 0.0;
        }
        return num / den;
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(0.0)
}

fn read_existing_index(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    if clean.trim().is_empty() {
        return Map::new();
    }
    serde_json::from_str::<Value>(clean)
        .ok()
        .and_then(|v| v.get("clips")?.as_object().cloned())
        .unwrap_or_default()
}

pub fn is_entry_current(entry: Option<&Value>, path: &Path, meta: &Metadata) -> bool {
    let Some(obj) = entry.and_then(Value::as_object) else {
        return false;
    };
    let Some(epath) = obj.get("path").and_then(Value::as_str) else {
        return false;
    };
    if !epath.eq_ignore_ascii_case(&path.to_string_lossy()) {
        return false;
    }
    let Some(size) = obj.get("size").and_then(Value::as_u64) else {
        return false;
    };
    let Some(mtime_ticks) = obj.get("mtimeTicks").and_then(Value::as_i64) else {
        return false;
    };
    size == meta.len() && mtime_ticks == util::meta_mtime_ticks(meta)
}

pub fn is_entry_reusable(entry: Option<&Value>, path: &Path, meta: &Metadata) -> bool {
    if !is_entry_current(entry, path, meta) {
        return false;
    }
    let obj = entry.unwrap().as_object().unwrap();
    let dur = obj.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let codec = obj.get("codec").and_then(Value::as_str).unwrap_or("");
    if dur > 0.0 && !codec.trim().is_empty() {
        return true;
    }
    let Some(failed_at) = obj.get("failedAt").and_then(Value::as_i64) else {
        return false;
    };
    (util::now_unix_secs() - failed_at) < FAILED_RETRY_SECONDS
}

fn read_ffprobe_metadata(ffprobe: &Path, path: &Path) -> Option<Value> {
    if !ffprobe.is_file() {
        return None;
    }
    let _reader = clip_files::read_source_guard(path);
    let path_str = path.to_string_lossy().to_string();
    let args = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,r_frame_rate,avg_frame_rate,codec_name,codec_tag_string:format=duration",
        "-of",
        "json=compact=1",
        &path_str,
    ];
    let mut child = Command::new(ffprobe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });
    let start = Instant::now();
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {
                if start.elapsed() >= Duration::from_millis(15_000) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_thread.join();
                    let _ = err_thread.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return None;
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let _ = err_thread.join();
    if exit_code != 0 || stdout.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(&stdout).ok()
}

fn new_index_entry(path: &Path, meta: &Metadata, metadata: Option<&Value>) -> Value {
    let mut duration = 0.0f64;
    let mut width = 0i64;
    let mut height = 0i64;
    let mut fps = 0.0f64;
    let mut codec = String::new();
    let mut tag = String::new();

    if let Some(m) = metadata {
        if let Some(dur_tok) = m.get("format").and_then(|f| f.get("duration")) {
            let parsed = match dur_tok {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            if let Some(d) = parsed
                && d.is_finite()
            {
                duration = d;
            }
        }
        if let Some(stream) = m
            .get("streams")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            width = stream.get("width").and_then(Value::as_i64).unwrap_or(0);
            height = stream.get("height").and_then(Value::as_i64).unwrap_or(0);
            let avg = stream
                .get("avg_frame_rate")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rfr = stream
                .get("r_frame_rate")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rate = if avg.is_empty() { rfr } else { avg };
            fps = convert_rate_to_f64(rate);
            if fps <= 0.0 {
                fps = convert_rate_to_f64(rfr);
            }
            if let Some(c) = stream.get("codec_name").and_then(Value::as_str) {
                codec = c.to_string();
            }
            if let Some(t) = stream.get("codec_tag_string").and_then(Value::as_str) {
                tag = t.to_string();
            }
        }
    }

    let now = util::now_unix_secs();
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let mut obj = Map::new();
    obj.insert("name".into(), Value::String(fname.to_string()));
    obj.insert("path".into(), Value::String(path.to_string_lossy().to_string()));
    obj.insert("size".into(), json!(meta.len()));
    obj.insert("mtime".into(), json!(util::meta_mtime_unix_secs(meta)));
    obj.insert("mtimeTicks".into(), json!(util::meta_mtime_ticks(meta)));
    obj.insert(
        "duration".into(),
        json!((duration.max(0.0) * 1000.0).round() / 1000.0),
    );
    obj.insert("width".into(), json!(width));
    obj.insert("height".into(), json!(height));
    obj.insert("fps".into(), json!((fps.max(0.0) * 1000.0).round() / 1000.0));
    obj.insert("codec".into(), Value::String(codec));
    obj.insert("tag".into(), Value::String(tag));
    obj.insert("indexedAt".into(), json!(now));
    if duration <= 0.0 {
        obj.insert("failedAt".into(), json!(now));
    }
    Value::Object(obj)
}

// writes through a temp file in the shared scratch dir and atomic MoveFileReplace so a crash mid-write never leaves a stray .tmp beside clips_index.json
fn write_index_file(path: &Path, entries: Map<String, Value>) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::other(locales::message("clips.invalidIndexPath", &[]))
    })?;
    fs::create_dir_all(parent)?;
    let payload = json!({
        "version": 1,
        "updatedAt": util::now_unix_secs(),
        "clips": Value::Object(entries),
    });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    config::write_utf8(path, &text)
}

pub fn candidates(files: &[PathBuf], max_files: usize) -> Vec<(PathBuf, Metadata)> {
    let mut with_meta: Vec<(PathBuf, Metadata, i64)> = files
        .iter()
        .filter_map(|p| {
            let m = fs::metadata(p).ok()?;
            let mt = util::meta_mtime_ticks(&m);
            Some((p.clone(), m, mt))
        })
        .collect();
    with_meta.sort_by_key(|a| std::cmp::Reverse(a.2));
    with_meta
        .into_iter()
        .take(max_files)
        .map(|(p, m, _)| (p, m))
        .collect()
}

// returns the names actually (re)probed this pass (not reused from the existing index) -- newest-first, same order as the enumeration below -- so a caller can proactively warm up just-created clips without also rescanning every clip already sitting in the folder
pub fn run(clip_dir: &Path, index_path: &Path, ffprobe: &Path, max_files: usize) -> Vec<String> {
    let mut freshly_indexed = Vec::new();
    if clip_dir.as_os_str().is_empty() || index_path.as_os_str().is_empty() {
        return freshly_indexed;
    }
    let root = util::full_path(clip_dir);
    if !root.is_dir() {
        return freshly_indexed;
    }
    let index_full = util::full_path(index_path);
    let existing = read_existing_index(&index_full);
    let mut entries = Map::new();

    let files: Vec<PathBuf> = library::library_files(&root)
        .into_iter()
        .filter(|f| {
            let ext = f
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
                .unwrap_or_default();
            constants::is_allowed_ext(&ext) && library::is_library_clip(f)
        })
        .collect();

    let limit = if max_files > 0 { max_files } else { usize::MAX };
    for (file, mut meta) in candidates(&files, limit) {
        let Some(fname) = file.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(old) = existing.get(fname)
            && is_entry_reusable(Some(old), &file, &meta)
        {
            entries.insert(fname.to_string(), old.clone());
            continue;
        }
        // a clip with several audio tracks gets its track flags put right before anything reads it; a file obs still holds open stays out of the index so the next pass looks at it again
        if mp4_tracks::normalize_audio(&file) == mp4_tracks::Fix::Busy {
            continue;
        }
        if let Ok(fresh_meta) = fs::metadata(&file) {
            meta = fresh_meta;
        }
        let metadata = read_ffprobe_metadata(ffprobe, &file);
        entries.insert(
            fname.to_string(),
            new_index_entry(&file, &meta, metadata.as_ref()),
        );
        freshly_indexed.push(fname.to_string());
    }

    if let Err(e) = write_index_file(&index_full, entries) {
        let err_path = PathBuf::from(format!("{}.error.txt", index_path.to_string_lossy()));
        let _ = fs::write(&err_path, e.to_string());
    }
    freshly_indexed
}
