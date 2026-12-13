// external video files referenced by the clip editor for playback and overlays, stored by read-only rkvideo-<16hex> tokens in the clip cache without copying the video bytes
use crate::clips::util as clip_util;
use crate::editor::audio_imports;
use crate::editor::trim;
use crate::locales;
use crate::log;
use crate::storage::file_util::{self, CACHE_DONE_MARKER, ClipPath};
use serde_json::{Value, json};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const PREFIX: &str = "rkvideo-";
const SOURCE_FILE: &str = "source.json";
const EXTENSIONS: &[&str] = &[".mp4", ".m4v", ".mov", ".mkv", ".webm"];

fn root_dir() -> PathBuf {
    file_util::clip_cache_kind_dir("videos")
}

fn store_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn is_ref(reference: &str) -> bool {
    reference
        .strip_prefix(PREFIX)
        .is_some_and(file_util::clip_cache_is_valid_key)
}

pub fn dir_for(reference: &str) -> PathBuf {
    let key = reference.strip_prefix(PREFIX).unwrap_or(reference);
    root_dir().join(key)
}

fn fail(name: &str, msg: String) -> Value {
    json!({ "ok": false, "name": name, "message": msg })
}

pub fn resolve(reference: &str) -> Option<ClipPath> {
    if !is_ref(reference) {
        return None;
    }
    let dir = dir_for(reference);
    let record = dir.join(SOURCE_FILE);
    if !dir.join(CACHE_DONE_MARKER).is_file() || !record.is_file() {
        return None;
    }
    let text = fs::read_to_string(&record).ok()?;
    let saved: Value = serde_json::from_str(&text).ok()?;
    let path_str = saved.get("path")?.as_str()?;
    if !audio_imports::is_usable_local_path(path_str) {
        return None;
    }
    let path = Path::new(path_str);
    if !path.is_file() || file_util::is_reparse_point(path) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    let ticks = file_util::filetime_to_dotnet_ticks(meta.last_write_time());
    if saved.get("size").and_then(Value::as_u64) != Some(meta.len())
        || saved.get("mtimeTicks").and_then(Value::as_i64) != Some(ticks)
    {
        return None;
    }
    file_util::clip_cache_touch(&dir);
    Some(ClipPath {
        name: reference.to_string(),
        full: file_util::full_path(path),
        root: PathBuf::new(),
    })
}

pub fn resolve_editor_source(raw: &str) -> Option<ClipPath> {
    if is_ref(raw) {
        resolve(raw)
    } else {
        file_util::resolve_safe_clip_path(raw, None)
    }
}

pub fn from_path(path_str: &str) -> Value {
    let name = audio_imports::clean_import_name(path_str, &locales::message("editor.video", &[]), 80);
    if !audio_imports::is_usable_local_path(path_str) {
        return fail(&name, locales::message("editor.fileCannotBeUsed", &[]));
    }
    let full = file_util::full_path(Path::new(path_str));
    if !full.is_file() {
        return fail(&name, locales::message("editor.fileWasNotFound", &[]));
    }
    if file_util::is_reparse_point(&full) {
        return fail(&name, locales::message("editor.fileCannotBeUsed", &[]));
    }
    let ext = full
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !EXTENSIONS.contains(&ext.as_str()) {
        return fail(&name, locales::message("editor.onlyMp4MovMkvWebm", &[]));
    }
    let Ok(meta) = fs::metadata(&full) else {
        return fail(&name, locales::message("editor.fileCouldNotBeOpened", &[]));
    };
    if meta.len() == 0 {
        return fail(&name, locales::message("editor.thatFileIsEmpty", &[]));
    }
    let Some(probe) = trim::probe_video(&full) else {
        return fail(&name, locales::message("editor.videoCouldNotBeRead", &[]));
    };
    if probe.duration <= 0.0 || probe.width <= 0 || probe.height <= 0 {
        return fail(&name, locales::message("editor.videoCouldNotBeRead", &[]));
    }
    let ticks = file_util::filetime_to_dotnet_ticks(meta.last_write_time());
    let key_input = format!("{}|{}|{ticks}", full.to_string_lossy().to_uppercase(), meta.len());
    let digest = clip_util::sha1_digest(key_input.as_bytes());
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let reference = format!("{PREFIX}{id}");
    let dir = dir_for(&reference);

    {
        let _g = store_gate().lock().unwrap_or_else(|e| e.into_inner());
        if resolve(&reference).is_none() {
            file_util::clip_cache_prune(&dir);
            if let Err(e) = (|| -> std::io::Result<()> {
                fs::create_dir_all(&dir)?;
                let record = json!({
                    "path": full.to_string_lossy().to_string(),
                    "size": meta.len() as i64,
                    "mtimeTicks": ticks,
                });
                fs::write(dir.join(SOURCE_FILE), record.to_string())?;
                fs::write(dir.join(CACHE_DONE_MARKER), "")?;
                Ok(())
            })() {
                log::write(&format!("VideoImports: {name}: {e}"));
                return fail(&name, locales::message("editor.fileCouldNotBeOpened", &[]));
            }
        }
    }

    json!({
        "ok": true,
        "ref": reference,
        "name": name,
        "duration": probe.duration,
        "width": probe.width,
        "height": probe.height,
    })
}
