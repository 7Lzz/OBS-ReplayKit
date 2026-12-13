// gifs made from the clip menu: they live in the GIFs folder of the clip folder and the clips page shows them the way it shows screenshots
use crate::clips::{clip_files, deleted_history, library, screenshots, util};
use crate::config;
use crate::editor::job_coordinator;
use crate::locales;
use crate::log;
use crate::upload::upload_state;
use crate::win32;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MIN_SECONDS: f64 = 0.5;
const MAX_SECONDS: f64 = 15.0;

pub fn folder(create: bool) -> io::Result<PathBuf> {
    let root = util::full_path(&config::get_clip_dir());
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            locales::message("common.clipFolderNotFound", &[]),
        ));
    }
    let dir = root.join("GIFs");
    if dir.is_file() {
        return Err(io::Error::other(locales::message(
            "editor.theGifFolderIsOccupiedBy",
            &[],
        )));
    }
    if dir.is_dir() && util::is_reparse_point(&dir) {
        return Err(io::Error::other(locales::message(
            "editor.theGifFolderCannotBeA",
            &[],
        )));
    }
    if create {
        fs::create_dir_all(&dir)?;
    }
    if dir.is_dir() && util::is_reparse_point(&dir) {
        return Err(io::Error::other(locales::message(
            "editor.theGifFolderCannotBeA",
            &[],
        )));
    }
    Ok(dir)
}

// a plain gif file name, not one of the temporary files of an export
pub fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || name.len() > 200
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
        .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

pub fn list() -> io::Result<Vec<Value>> {
    let dir = folder(false)?;
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut rows: Vec<(String, u64, i64, i64)> = Vec::new();
    for entry in fs::read_dir(&dir)?.flatten() {
        let p = entry.path();
        if !p.is_file() || util::is_reparse_point(&p) {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !valid_name(fname) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        rows.push((
            fname.to_string(),
            meta.len(),
            util::meta_mtime_ticks(&meta),
            util::meta_mtime_unix_secs(&meta),
        ));
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.2));
    Ok(rows
        .into_iter()
        .map(|(name, size, _, mtime)| json!({ "name": name, "size": size, "mtime": mtime }))
        .collect())
}

pub fn resolve(name: &str) -> Option<PathBuf> {
    if !valid_name(name) {
        return None;
    }
    let dir = folder(false).ok()?;
    let p = dir.join(name);
    if p.is_file() && !util::is_reparse_point(&p) {
        Some(p)
    } else {
        None
    }
}

// the cards show the first frame as a small jpeg and only play the gif itself while hovered, so a grid of gifs does not decode every animation at once
pub fn thumb(path: &Path) -> io::Result<PathBuf> {
    screenshots::thumb(path, "gifs", "GIF", None)
}

// a gif goes into deleted history like a clip or a screenshot while that is on and keep is true, and is deleted for good otherwise; true when it was kept
pub fn delete(path: &Path, keep: bool) -> io::Result<bool> {
    let root = path
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new(""));
    let kept = if keep {
        deleted_history::keep(path, "gif", root, None)?
    } else {
        false
    };
    if !kept {
        fs::remove_file(path)?;
    }
    Ok(kept)
}

pub fn rename(path: &Path, to: &str) -> io::Result<String> {
    let mut next = to.trim().to_string();
    if !next.to_ascii_lowercase().ends_with(".gif") {
        next.push_str(".gif");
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
            "editor.aGifWithThatNameAlready",
            &[],
        )));
    }
    clip_files::move_when_free(path, &target).map_err(|e| {
        if util::is_in_use_io_error(&e) {
            io::Error::other(clip_files::in_use_message())
        } else {
            e
        }
    })?;
    Ok(next)
}

// only the file goes on the clipboard: a picture on the clipboard is a single frame, while chat apps take the copied file and keep it animated
pub fn copy(path: &Path) -> io::Result<()> {
    if win32::clipboard_set_file_drop(&[path.to_path_buf()]) {
        Ok(())
    } else {
        Err(io::Error::other(locales::message("clips.gifClipboardCopyFailed", &[])))
    }
}

pub fn export(name: &str, start: f64, end: f64) -> Result<String, String> {
    let duration = end - start;
    if !start.is_finite()
        || !duration.is_finite()
        || start < 0.0
        || !(MIN_SECONDS..=MAX_SECONDS).contains(&duration)
    {
        return Err(locales::message("editor.selectBetween05And15", &[]));
    }
    let Some(source) = library::resolve_safe_clip_path(name) else {
        return Err(locales::message("common.clipNotFound2", &[]));
    };
    if !source.full.is_file() {
        return Err(locales::message("common.clipNotFound2", &[]));
    }
    let req_id = upload_state::new_request_id();
    let reservation =
        job_coordinator::try_reserve(&req_id, &source.name, &source.full, "gif", None, None)?;
    let cancel = reservation.cancel_flag();
    let Some(ffmpeg) = util::resolve_ffmpeg() else {
        return Err(locales::message("editor.ffmpegIsUnavailable", &[]));
    };
    let dir = folder(true).map_err(|e| e.to_string())?;
    let temp = dir.join(format!("_replaykit_{}.gif", Uuid::new_v4().simple()));
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if self.0.exists()
                && let Err(e) = fs::remove_file(&self.0)
            {
                log::write(&format!("GIF export cleanup: {e}"));
            }
        }
    }
    let _temp_guard = TempGuard(temp.clone());
    let raw_stem = Path::new(&source.name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let stem: String = raw_stem.chars().take(150).collect();

    // the frame rate is 100 over the frame time from the settings, so every frame lands on a whole hundredth of a second, the unit a gif stores, and plays at an even pace (15 fps would mix 6 and 7 hundredths and stutter)
    let delay = util::gif_frame_delay();
    // one pass: fps and scale come first so every later step works on the small frames. the palette is read from 5 frames a second instead of all of them (its colour count is the slow part, and the picked colours come out the same), and paletteuse only redraws the part of a frame that changed (diff_mode=rectangle) with an ordered dither, which keeps gameplay gifs smaller than error diffusion and without its crawling noise
    let filter = format!(
        "[0:v:0]fps=100/{delay},scale=640:640:force_original_aspect_ratio=decrease:flags=lanczos,split[a][b];[a]fps=5,palettegen[p];[b][p]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"
    );
    let args = [
        "-nostdin".to_string(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        util::trim_decimal(start, 3),
        "-t".into(),
        util::trim_decimal(duration, 3),
        "-i".into(),
        source.full.to_string_lossy().to_string(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-filter_complex".into(),
        filter,
        "-loop".into(),
        "0".into(),
        "-f".into(),
        "gif".into(),
        temp.to_string_lossy().to_string(),
    ];
    // 2 minutes up to 20 fps; a higher rate has more frames to make and gets more time (3 min 20 s at 33 fps, 5 minutes at 50 fps)
    let timeout_ms = (600_000 / delay.max(1) as u64).max(120_000);
    let run = util::run_native_capture(&ffmpeg, &args, timeout_ms, false, Some(cancel.as_ref()));
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(locales::message("clips.gifExportCancelled", &[]));
    }
    match run {
        Ok(r) if r.timed_out => {
            return Err(locales::message("editor.theGifTookTooLongTo", &[]));
        }
        Ok(r)
            if r.exit_code == 0
                && temp.is_file()
                && fs::metadata(&temp).is_ok_and(|m| m.len() > 0) => {}
        Ok(r) => {
            let snippet = r
                .output
                .into_iter()
                .filter(|l| !l.is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            log::write(&format!("GIF export failed (exit {}): {snippet}", r.exit_code));
            return Err(locales::message("editor.theSelectedVideoCouldNotBe", &[]));
        }
        Err(e) => {
            return Err(e.to_string());
        }
    }

    let mut published = String::new();
    job_coordinator::commit(&req_id, || {
        for suffix in 1..=9999 {
            let output = if suffix == 1 {
                format!("{stem}.gif")
            } else {
                format!("{stem} ({suffix}).gif")
            };
            let target = dir.join(&output);
            if target.exists() {
                continue;
            }
            match fs::rename(&temp, &target) {
                Ok(()) => {
                    published = output;
                    return Ok(());
                }
                Err(_) if target.exists() => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(locales::message("editor.noAvailableGifFilename", &[]))
    })?;
    Ok(published)
}
