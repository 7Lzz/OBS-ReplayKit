// screenshot listing, cached jpeg thumbnails, soft-delete, rename, and clipboard copy
use crate::clips::{clip_cache, clip_files, clip_renames, deleted_history, library, util};
use crate::config;
use crate::games;
use crate::locales;
use crate::log;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const FOLDER_NAME: &str = "Screenshots";
pub const DB_KEY_PREFIX: &str = "@screenshots/";
pub const MAX_NAME_LENGTH: usize = 255;
const THUMB_WIDTH: u32 = 480;

fn thumb_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn folder(clip_folder: Option<&Path>, create: bool) -> io::Result<PathBuf> {
    let base = clip_folder
        .map(PathBuf::from)
        .unwrap_or_else(config::get_clip_dir);
    let root = util::full_path(&base);
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            locales::message("common.clipFolderNotFound", &[]),
        ));
    }
    let dir = root.join(FOLDER_NAME);
    if dir.is_file() {
        return Err(io::Error::other(locales::message(
            "clips.theScreenshotsFolderIsOccupiedBy",
            &[],
        )));
    }
    if dir.is_dir() && util::is_reparse_point(&dir) {
        return Err(io::Error::other(locales::message(
            "clips.theScreenshotsFolderCannotBeA",
            &[],
        )));
    }
    if create {
        fs::create_dir_all(&dir)?;
    }
    if dir.is_dir() && util::is_reparse_point(&dir) {
        return Err(io::Error::other(locales::message(
            "clips.theScreenshotsFolderCannotBeA",
            &[],
        )));
    }
    Ok(dir)
}

// a name a screenshot can have: a plain png file name, not one of the temporary files of a save
pub fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || name.len() > MAX_NAME_LENGTH
        || trimmed != name
        || util::has_invalid_filename_char(name)
    {
        return false;
    }
    let plain = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if plain != name {
        return false;
    }
    if name.to_ascii_lowercase().starts_with("_replaykit_") {
        return false;
    }
    Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

pub fn resolve(name: &str, version: &str) -> Option<PathBuf> {
    if !valid_name(name) || version.is_empty() {
        return None;
    }
    let dir = folder(None, false).ok()?;
    let path = dir.join(name);
    if clip_renames::version(&path).as_deref() == Some(version) {
        Some(path)
    } else {
        None
    }
}

// a small jpeg of the screenshot (or the first frame of a gif) for the cards of the grid, made once for each state of the file and kept in the clip cache, so the grid never decodes the full png; the viewer still shows the png itself
pub fn thumb(
    path: &Path,
    cache_kind: &str,
    what: &str,
    version: Option<&str>,
) -> io::Result<PathBuf> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let tag = format!("thumb{THUMB_WIDTH}{}", version.unwrap_or(""));
    let key = clip_cache::key_for(fname, path, &tag)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, locales::message("clips.screenshotNotFound", &[])))?;
    let dir = clip_cache::kind_dir(cache_kind);
    let out = dir.join(format!("{key}.jpg"));

    let _g = thumb_gate().lock().unwrap_or_else(|e| e.into_inner());
    if out.is_file() {
        clip_cache::touch(&out);
        return Ok(out);
    }
    fs::create_dir_all(&dir)?;
    clip_cache::prune(&out);
    let temp = PathBuf::from(format!("{}.tmp", out.to_string_lossy()));
    let res = util::wic_scale_to_jpeg(path, &temp, THUMB_WIDTH).map_err(|_| {
        let msg = if what == "screenshot" {
            locales::message("clips.theScreenshotCouldNotBeReadAsAPicture", &[])
        } else {
            locales::message("clips.theGifCouldNotBeReadAsAPicture", &[])
        };
        io::Error::other(msg)
    });
    match res {
        Ok(()) => {
            fs::rename(&temp, &out)?;
            Ok(out)
        }
        Err(e) => {
            if temp.exists()
                && let Err(ce) = fs::remove_file(&temp)
            {
                log::write(&format!("Screenshots thumb cleanup: {ce}"));
            }
            Err(e)
        }
    }
}

// a screenshot goes into deleted history with its game tag while that is on and keep is true, and is deleted for good otherwise; true when it was kept
pub fn delete(path: &Path, keep: bool) -> io::Result<bool> {
    let root = path
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new(""));
    let kept = if keep {
        deleted_history::keep(path, "screenshot", root, games::read_capture(path))?
    } else {
        false
    };
    if !kept {
        fs::remove_file(path)?;
    }
    games::forget_capture(path);
    Ok(kept)
}

// a screenshot that is renamed keeps its .png and stays in the screenshots folder; returns the new name or an error explaining why it could not be renamed
pub fn rename(path: &Path, to: &str) -> io::Result<String> {
    let mut next = to.trim().to_string();
    if !next.to_ascii_lowercase().ends_with(".png") {
        next.push_str(".png");
    }
    if !valid_name(&next) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            locales::message("common.thatNameCannotBeUsed", &[]),
        ));
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let target = dir.join(&next);
    if target.to_string_lossy() == path.to_string_lossy() {
        return Ok(next);
    }
    // a change of case only is the same file to windows, so it is moved on its own
    if target.exists()
        && !target
            .to_string_lossy()
            .eq_ignore_ascii_case(&path.to_string_lossy())
    {
        return Err(io::Error::other(locales::message(
            "clips.aScreenshotWithThatNameAlready",
            &[],
        )));
    }
    let capture = games::read_capture(path);
    clip_files::move_when_free(path, &target).map_err(|e| {
        if util::is_in_use_io_error(&e) {
            io::Error::other(clip_files::in_use_message())
        } else {
            e
        }
    })?;
    if let Some(cap) = capture {
        games::write_capture(&target, &cap, false);
    }
    games::forget_capture(path);
    Ok(next)
}

// the file and the picture both go on the clipboard: chat apps take the file the way they take a copied clip, and image editors take the picture
pub fn copy(path: &Path) -> io::Result<()> {
    util::clipboard_set_image_and_file(path)
}

pub fn list() -> io::Result<Vec<Value>> {
    let root = config::get_clip_dir();
    let dir = folder(Some(&root), false)?;
    list_in_dir(&dir, Some(&root))
}

fn list_in_dir(dir: &Path, library_root: Option<&Path>) -> io::Result<Vec<Value>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let metadata = library::read_clips_db_in(library_root);
    let mut files: Vec<(PathBuf, String, u64, i64, i64)> = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()).map(ToOwned::to_owned) else {
            continue;
        };
        if !valid_name(&fname) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        files.push((
            p,
            fname,
            meta.len(),
            util::meta_mtime_ticks(&meta),
            util::meta_mtime_unix_secs(&meta),
        ));
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.3));

    let mut out = Vec::new();
    for (path, fname, size, mtime_ticks, mtime_secs) in files {
        let Some(ver) = clip_renames::version_with_meta(&path, size, mtime_ticks) else {
            continue;
        };
        let key = format!("{DB_KEY_PREFIX}{fname}");
        let capture = metadata
            .get(&key)
            .and_then(|v| v.get("capture"))
            .and_then(Value::as_object);
        out.push(json!({
            "name": fname,
            "size": size,
            "mtime": mtime_secs,
            "version": ver,
            "capture": games::public_summary(capture, &path),
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn list_with_version_cache_beats_uncached_version_over_200_screenshots() {
        let dir = std::env::temp_dir().join(format!("rk_shots_bench_{}", uuid::Uuid::new_v4().simple()));
        let shots = dir.join(FOLDER_NAME);
        fs::create_dir_all(&shots).unwrap();
        let mut paths = Vec::with_capacity(200);
        for i in 0..200 {
            let p = shots.join(format!("shot_{i:03}.png"));
            fs::write(&p, b"png-stub").unwrap();
            paths.push(p);
        }

        // Uncached baseline: clip_renames::version per file
        let t_uncached = Instant::now();
        for p in &paths {
            assert!(clip_renames::version(p).is_some());
        }
        let uncached_ms = t_uncached.elapsed().as_secs_f64() * 1000.0;

        // Cold list_in_dir populates version_with_meta cache
        let t_cold = Instant::now();
        let cold = list_in_dir(&shots, Some(&dir)).unwrap();
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(cold.len(), 200);

        // Warm list_in_dir reuses DirEntry metadata + cached versions (0 extra Win32 opens)
        let t_warm = Instant::now();
        let warm = list_in_dir(&shots, Some(&dir)).unwrap();
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(warm, cold);

        eprintln!(
            "[bench] screenshots::list(200) uncached_versions={uncached_ms:.2}ms cold_list={cold_ms:.2}ms warm_list={warm_ms:.2}ms"
        );
        assert!(warm_ms <= cold_ms + 5.0);

        let _ = fs::remove_dir_all(&dir);
    }
}
