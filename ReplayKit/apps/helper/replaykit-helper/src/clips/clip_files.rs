// safe file move, delete, atomic replace, numbered naming and job-coordinated source guards for clips
use crate::clips::{clip_renames, library, util};
use crate::editor::job_coordinator;
use crate::locales;
use crate::log;
use crate::win32;
use regex::Regex;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use uuid::Uuid;

pub fn read_source_guard(path: &Path) -> job_coordinator::SourceReader {
    job_coordinator::read_source(path)
}

pub fn change_source<T>(path: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let mut out: Option<io::Result<T>> = None;
    let coord_res = job_coordinator::change_source(path, || {
        out = Some(f());
        Ok(())
    });
    if let Err(msg) = coord_res {
        return Err(io::Error::other(msg));
    }
    out.unwrap()
}

pub fn change_source_if_idle<T>(path: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<Option<T>> {
    let mut out: Option<io::Result<T>> = None;
    let ran = job_coordinator::change_source_if_idle(path, || {
        out = Some(f());
        Ok(())
    })
    .map_err(io::Error::other)?;
    if !ran {
        return Ok(None);
    }
    match out {
        Some(res) => res.map(Some),
        None => Ok(None),
    }
}

pub fn try_move_coordinated(from: &Path, to: &Path) -> io::Result<bool> {
    job_coordinator::try_move(from, to).map_err(io::Error::other)
}

// a sharing or lock violation, and what the user is told about one
pub fn in_use_message() -> String {
    locales::message("clips.fileInUseByAnotherProgram", &[])
}

// windows will not rename or delete a file that is still open somewhere, and right after a clip appeared or was previewed the stream that sent it, a thumbnail or a probe can hold it for a moment; the change is tried again for a short while before it fails, and then says so in words
pub fn move_when_free(from: &Path, to: &Path) -> io::Result<()> {
    let case_only = from
        .to_string_lossy()
        .eq_ignore_ascii_case(&to.to_string_lossy());
    when_free(
        || fs::rename(from, to),
        || from.exists() && (case_only || !to.exists()),
    )
}

pub fn delete_when_free(path: &Path) -> io::Result<()> {
    when_free(|| fs::remove_file(path), || path.exists())
}

// the failure keeps the in-use OS error code, so callers can tell it apart with is_in_use_io_error
fn when_free(mut change: impl FnMut() -> io::Result<()>, worth_waiting: impl Fn() -> bool) -> io::Result<()> {
    let mut attempt = 0u64;
    loop {
        match change() {
            Ok(()) => return Ok(()),
            Err(e) if util::is_in_use_io_error(&e) && worth_waiting() => {
                if attempt >= 6 {
                    let raw = e.raw_os_error().unwrap_or(32);
                    return Err(io::Error::from_raw_os_error(raw));
                }
                std::thread::sleep(Duration::from_millis(120 + attempt * 60));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

pub struct OriginalFileSnapshot {
    pub length: u64,
    pub mtime_ticks: i64,
    pub ctime_ticks: i64,
}

impl OriginalFileSnapshot {
    pub fn from_path(path: &Path) -> io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self {
            length: meta.len(),
            mtime_ticks: util::meta_mtime_ticks(&meta),
            ctime_ticks: util::meta_ctime_ticks(&meta),
        })
    }
}

// puts a remuxed copy in place of the clip it was made from and gives it back the dates of the clip, so it keeps its place in the list; false when the clip changed or went away while the copy was made, which leaves the clip as it is. readers of the clip finish first
pub fn replace_keeping_dates(
    path: &Path,
    replacement: &Path,
    original: &OriginalFileSnapshot,
    still_wanted: Option<&dyn Fn() -> bool>,
) -> io::Result<bool> {
    let mut replaced = false;
    let mut previous_identity: Option<String> = None;
    let root = library::library_root(path.parent().unwrap_or_else(|| Path::new("")));
    let _ = change_source_if_idle(path, || {
        let Ok(cur_meta) = fs::metadata(path) else {
            return Ok(());
        };
        if util::is_reparse_point(path)
            || cur_meta.len() != original.length
            || util::meta_mtime_ticks(&cur_meta) != original.mtime_ticks
            || util::meta_ctime_ticks(&cur_meta) != original.ctime_ticks
            || still_wanted.is_some_and(|f| !f())
        {
            return Ok(());
        }
        previous_identity = clip_renames::identity(path);
        win32::move_file_replace(replacement, path)?;
        replaced = true;
        Ok(())
    })?;
    if !replaced {
        return Ok(false);
    }
    if let Err(e) = util::set_file_times_ticks(
        path,
        Some(original.ctime_ticks),
        Some(original.mtime_ticks),
    ) {
        log::write(&format!("Clip replace could not restore the file dates: {e}"));
    }
    if let Some(prev) = previous_identity {
        clip_renames::follow_link(&root, path, &prev);
    }
    Ok(true)
}

fn numbered_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.+) \(([0-9]+)\)$").unwrap())
}

pub fn available_name(requested: &str, taken: impl Fn(&str) -> bool) -> Result<String, String> {
    if !taken(requested) {
        return Ok(requested.to_string());
    }
    let p = Path::new(requested);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(requested);
    let mut base = stem.to_string();
    let mut number: i64 = 2;
    if let Some(caps) = numbered_suffix_re().captures(stem)
        && let Ok(prev) = caps[2].parse::<i64>()
        && prev >= 2
    {
        if prev > i64::MAX - 10_000 {
            return Err(locales::message("clips.theNumberedNameIsTooLarge", &[]));
        }
        base = caps[1].to_string();
        number = prev + 1;
    }
    for _ in 0..10_000 {
        let cand = format!("{base} ({number}){ext}");
        if !taken(&cand) {
            return Ok(cand);
        }
        number += 1;
    }
    Err(locales::message("clips.noAvailableNumberedNameWasFound", &[]))
}

pub fn finalize_temp_path(directory: &Path, extension: &str) -> PathBuf {
    directory.join(format!(
        "_replaykit_finalize_{}{}",
        Uuid::new_v4().simple(),
        extension
    ))
}

pub fn replace_clip_file(
    temporary: &Path,
    source: &Path,
    expected_size: u64,
    expected_mtime_ticks: i64,
    expected_version: Option<&str>,
    cancel: Option<&Arc<AtomicBool>>,
) -> io::Result<Option<String>> {
    if fs::metadata(temporary)?.len() == 0 {
        return Err(io::Error::other(locales::message(
            "clips.encoderOutputIsEmpty",
            &[],
        )));
    }
    let same_vol = util::path_root(temporary).eq_ignore_ascii_case(&util::path_root(source));
    let mut staged = temporary.to_path_buf();
    let mut created_staged = false;

    let res = (|| -> io::Result<Option<String>> {
        if !same_vol {
            let dir = source.parent().unwrap_or_else(|| Path::new("."));
            let ext = source
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_default();
            staged = finalize_temp_path(dir, &ext);
            created_staged = true;
            let mut input = File::open(temporary)?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(&staged)?;
            let mut buf = [0u8; 65536];
            loop {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
                }
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n])?;
            }
            output.sync_all()?;
        }

        let mut prev_id = None;
        change_source(source, || -> io::Result<()> {
            let cur = fs::metadata(source).map_err(|_| {
                io::Error::other(locales::message(
                    "clips.theSourceClipChangedDuringProcessing",
                    &[],
                ))
            })?;
            if cur.len() != expected_size
                || util::meta_mtime_ticks(&cur) != expected_mtime_ticks
                || expected_version.is_some_and(|v| clip_renames::version(source).as_deref() != Some(v))
            {
                return Err(io::Error::other(locales::message(
                    "clips.theSourceClipChangedDuringProcessing",
                    &[],
                )));
            }
            prev_id = clip_renames::identity(source);
            win32::move_file_replace(&staged, source)?;
            Ok(())
        })?;
        Ok(prev_id)
    })();

    if created_staged && staged.exists() {
        let _ = fs::remove_file(&staged);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_name_increments_cleanly() {
        let taken = |name: &str| matches!(name, "clip.mp4" | "clip (2).mp4" | "clip (3).mp4");
        assert_eq!(available_name("fresh.mp4", taken).unwrap(), "fresh.mp4");
        assert_eq!(available_name("clip.mp4", taken).unwrap(), "clip (4).mp4");
        assert_eq!(available_name("clip (2).mp4", taken).unwrap(), "clip (4).mp4");
    }

    #[test]
    fn safe_filename_rejects_traversal_and_bad_exts() {
        assert!(library::get_safe_filename("../evil.mp4").is_none());
        assert!(library::get_safe_filename("..\\evil.mp4").is_none());
        assert!(library::get_safe_filename("sub/clip.mp4").is_none());
        assert!(library::get_safe_filename("sub\\clip.mp4").is_none());
        assert!(library::get_safe_filename("C:\\clip.mp4").is_none());
        assert!(library::get_safe_filename("clip.exe").is_none());
        assert!(library::get_safe_filename("clip.txt").is_none());
        assert!(library::get_safe_filename("").is_none());
        assert!(library::get_safe_filename(&format!("{}.mp4", "a".repeat(256))).is_none());
        assert_eq!(library::get_safe_filename("good_clip.mp4").as_deref(), Some("good_clip.mp4"));
        assert_eq!(library::get_safe_filename("good.MKV").as_deref(), Some("good.MKV"));
    }

    #[test]
    fn resolve_safe_clip_path_stays_within_root() {
        let root = std::env::temp_dir().join(format!(
            "rk_safe_clip_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let _ = fs::create_dir_all(&root);
        let p = library::get_safe_clip_path_in("test.mp4", &root).unwrap();
        assert_eq!(p.name, "test.mp4");
        assert!(p.full.starts_with(&root));
        assert_eq!(p.rel, "test.mp4");
        assert!(library::get_safe_clip_path_in("..\\escape.mp4", &root).is_none());
        assert!(library::get_safe_clip_path_in("foo/bar.mp4", &root).is_none());
        let _ = fs::remove_dir_all(&root);
    }
}
