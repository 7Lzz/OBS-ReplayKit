// what happens to a clip or recording obs has just finished writing (the plugin posts its path to /clips/saved): the silent discord track of an mp4 goes and an hev1 tag becomes hvc1. one thread does the files in turn, and once it is idle after a start it looks through the library for clips the fix has not seen, which covers the ones saved while the helper was down
use crate::clips::{clip_buffer, hevc_tag, library, saved_clip_audio, util};
use crate::config;
use crate::log;
use crate::state::{constants, state};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

// obs can still hold a file it reported as saved while it finishes the last write
const UNLOCK_WAIT_MS: u64 = 30_000;
const MAX_QUEUED: usize = 64;

// a saved file and whether discord was closed when the plugin reported it, since its turn can come much later, after the files before it and a library pass
struct SavedFile {
    path: PathBuf,
    discord_closed: bool,
}

struct WorkerState {
    started: bool,
    saved: VecDeque<SavedFile>,
    sweep_due: bool,
    sweep_at: Option<Instant>,
}

struct Worker {
    lock: Mutex<WorkerState>,
    cv: Condvar,
}

fn worker() -> &'static Worker {
    static W: OnceLock<Worker> = OnceLock::new();
    W.get_or_init(|| Worker {
        lock: Mutex::new(WorkerState {
            started: false,
            saved: VecDeque::new(),
            sweep_due: false,
            sweep_at: None,
        }),
        cv: Condvar::new(),
    })
}

pub fn start() {
    let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
    if g.started {
        return;
    }
    g.started = true;
    g.sweep_due = true;
    // the library pass waits until obs and its pages have started, like the probe of the encoders
    g.sweep_at = Some(Instant::now() + Duration::from_secs(20));
    drop(g);
    let _ = std::thread::Builder::new()
        .name("saved-clips".into())
        .spawn(run_loop);
}

// the clip folder with no separator at the end, except for the root of a drive
fn clip_root() -> PathBuf {
    let full = util::full_path(&config::get_clip_dir());
    let s = full.to_string_lossy();
    PathBuf::from(util::trim_trailing_sep(&s))
}

// obs writes into the clip folder or the game folder of the clip, which is a folder straight inside it
fn in_clip_folder(full: &Path) -> bool {
    let root = clip_root();
    let root_s = root.to_string_lossy();
    let Some(dir) = full.parent() else {
        return false;
    };
    if dir.to_string_lossy().eq_ignore_ascii_case(&root_s) {
        return true;
    }
    dir.parent()
        .is_some_and(|p| p.to_string_lossy().eq_ignore_ascii_case(&root_s))
}

// None when the path is not a clip of the clip folder or the queue is full
pub fn enqueue(path: &str) -> Option<PathBuf> {
    let full = util::full_path(Path::new(path));
    if !in_clip_folder(&full) {
        return None;
    }
    let ext = full
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if !constants::is_allowed_ext(&ext) {
        return None;
    }
    let item = SavedFile {
        path: full.clone(),
        discord_closed: saved_clip_audio::discord_closed(),
    };
    let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
    if g.saved.len() >= MAX_QUEUED {
        return None;
    }
    g.saved.push_back(item);
    worker().cv.notify_all();
    Some(full)
}

pub fn probe_duration(full: &Path) -> Option<f64> {
    let root = clip_root();
    let dir = full.parent()?;
    if !in_clip_folder(full) {
        return None;
    }
    if !dir
        .to_string_lossy()
        .eq_ignore_ascii_case(&root.to_string_lossy())
        && util::is_reparse_point(dir)
    {
        return None;
    }
    clip_buffer::probe_saved_duration(full)
}

fn run_loop() {
    while !state().is_shutdown() {
        let (next, do_sweep) = {
            let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(item) = g.saved.pop_front() {
                (Some(item), false)
            } else if g.sweep_due && g.sweep_at.is_some_and(|t| Instant::now() >= t) {
                g.sweep_due = false;
                (None, true)
            } else {
                let _ = worker().cv.wait_timeout(g, Duration::from_secs(1));
                (None, false)
            }
        };
        if let Some(item) = next {
            finish(item);
        } else if do_sweep {
            sweep();
        }
    }
}

fn finish(saved: SavedFile) {
    if !util::wait_until_unlocked(&saved.path, UNLOCK_WAIT_MS, true) {
        let name = saved.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        log::write(&format!(
            "saved clip: still locked after 30 s, left as it was: {name}"
        ));
        return;
    }
    saved_clip_audio::finish_obs_file(&saved.path, saved.discord_closed);
    if hevc_tag::enabled() && hevc_tag::needs_fix(&saved.path) {
        hevc_tag::fix(&saved.path);
    }
}

// the name the pass time of a folder is kept under, the same one earlier releases used, so the passes they made still count
fn sweep_key(root: &Path) -> String {
    util::sha256_hex_upper(root.to_string_lossy().to_uppercase().as_bytes())
}

// the clips of the library written since the last pass of this folder; the pass time is kept per clip folder, so a folder picked later gets a full first pass
fn sweep() {
    if !hevc_tag::enabled() {
        return;
    }
    if util::bundled_ffmpeg().is_none() {
        log::write("HEVC sweep skipped: the ReplayKit FFmpeg tools are missing");
        return;
    }
    let root = clip_root();
    if !root.is_dir() {
        return;
    }
    let state_dir = constants::scratch_dir().join("hevc-sweeps");
    if fs::create_dir_all(&state_dir).is_err() {
        return;
    }
    // the folder is only swept by one pass at a time
    let sweep_file = state_dir.join(format!("{}.sweep", sweep_key(&root)));
    let Ok(mut progress) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&sweep_file)
    else {
        return;
    };

    let started = util::now_dotnet_ticks();
    let mut watermark = 0i64;
    let mut earliest_left = i64::MAX;
    let mut buf = [0u8; 8];
    if progress.metadata().ok().is_some_and(|m| m.len() == 8)
        && progress.read_exact(&mut buf).is_ok()
    {
        let ticks = i64::from_le_bytes(buf);
        if ticks > 0 && ticks <= started {
            watermark = ticks;
        }
    }

    let files: Vec<(PathBuf, i64)> = library::library_files(&root)
        .into_iter()
        .filter(|f| library::is_library_clip(f))
        .filter_map(|f| {
            let meta = fs::metadata(&f).ok()?;
            let mt = util::meta_mtime_ticks(&meta);
            if mt > watermark { Some((f, mt)) } else { None }
        })
        .collect();

    for (file, mtime_ticks) in files {
        if state().is_shutdown() {
            return;
        }
        // a clip saved while the pass runs is done first
        loop {
            let next = {
                let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
                g.saved.pop_front()
            };
            let Some(item) = next else { break };
            finish(item);
        }
        // a file something still holds open, such as a recording in progress, is not copied for nothing
        let left = match hevc_tag::needs_fix_checked(&file) {
            Ok(false) => false,
            Ok(true) => !(util::wait_until_unlocked(&file, 0, true) && hevc_tag::fix(&file)),
            Err(e) => {
                let name = file.file_name().and_then(|s| s.to_str()).unwrap_or("");
                log::write(&format!("HEVC sweep: {name}: {e}"));
                true
            }
        };
        if left {
            earliest_left = earliest_left.min(mtime_ticks);
        }
    }

    // a clip that still needs the fix keeps its date ahead of the saved pass time, so the next pass comes back to it
    let next_watermark = started.min(earliest_left.saturating_sub(1));
    if progress.seek(SeekFrom::Start(0)).is_ok() {
        let _ = progress.write_all(&next_watermark.to_le_bytes());
        let _ = progress.set_len(8);
    }
}
