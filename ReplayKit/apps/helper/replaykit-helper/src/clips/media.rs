// thumbnail work is deduplicated by file generation and bounded even when a shell codec hangs, plus fallback SVGs and effective app icon lookup
use crate::clips::{clip_files, library, util};
use crate::log;
use crate::settings::schema;
use crate::state::constants;
use crate::win32;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const BUNDLED_PLACEHOLDER_THUMBNAIL: &[u8] =
    include_bytes!("../../../../../resources/icons/fallback/placeholder-thumbnail.svg");
const BUNDLED_OBS_ICON_SVG: &[u8] =
    include_bytes!("../../../../../resources/icons/fallback/obs-icon.svg");

struct PendingJob {
    done: Mutex<Option<Option<PathBuf>>>,
    cv: Condvar,
}

impl PendingJob {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(None),
            cv: Condvar::new(),
        })
    }

    fn complete(&self, val: Option<PathBuf>) {
        let mut g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(val);
        self.cv.notify_all();
    }

    fn wait_ms(&self, ms: u64) -> Option<PathBuf> {
        let g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref res) = *g {
            return res.clone();
        }
        let (g, _) = self
            .cv
            .wait_timeout_while(g, Duration::from_millis(ms), |v| v.is_none())
            .unwrap_or_else(|e| e.into_inner());
        g.clone().flatten()
    }
}

#[derive(Default)]
struct ThumbQueue {
    jobs: HashMap<PathBuf, Arc<PendingJob>>,
    failures: HashMap<PathBuf, Instant>,
}

struct ThumbHub {
    lock: Mutex<ThumbQueue>,
    cv: Condvar,
}

fn hub() -> &'static ThumbHub {
    static H: OnceLock<ThumbHub> = OnceLock::new();
    H.get_or_init(|| ThumbHub {
        lock: Mutex::new(ThumbQueue::default()),
        cv: Condvar::new(),
    })
}

fn thumbnail_name(full: &Path, len: u64, mtime_ticks: i64) -> String {
    let key = format!(
        "{}|{len}|{mtime_ticks}",
        library::cache_identity(full).to_string_lossy()
    );
    format!("{}.jpg", util::sha1_hex(key.as_bytes()))
}

pub fn get_cached_thumbnail(_name: &str, full: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(full).ok()?;
    let _ = fs::create_dir_all(constants::thumb_dir());
    let out_path = constants::thumb_dir().join(thumbnail_name(
        full,
        meta.len(),
        util::meta_mtime_ticks(&meta),
    ));
    if out_path.is_file() {
        return Some(out_path);
    }

    let wait_start = Instant::now();
    let file_mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);

    let job = {
        let mut q = hub().lock.lock().unwrap_or_else(|e| e.into_inner());
        if out_path.is_file() {
            return Some(out_path);
        }
        // the picture of a clip that was only just written can fail while the file is still being finished, so a recent clip is tried again a few seconds after a failure; the failure of an older clip stays
        if let Some(&failed_at) = q.failures.get(&out_path) {
            let file_age = SystemTime::now()
                .duration_since(file_mtime)
                .unwrap_or_default();
            if file_age > Duration::from_secs(5 * 60) || failed_at.elapsed() < Duration::from_secs(8)
            {
                return None;
            }
            q.failures.remove(&out_path);
        }
        if let Some(existing) = q.jobs.get(&out_path).cloned() {
            existing
        } else {
            // a timed-out shell call still owns a slot until it actually returns
            let waited_job = loop {
                if q.jobs.len() < 2 {
                    break None;
                }
                let elapsed = wait_start.elapsed().as_millis() as u64;
                if elapsed >= 8000 {
                    return None;
                }
                let (q2, _) = hub()
                    .cv
                    .wait_timeout(q, Duration::from_millis(8000 - elapsed))
                    .unwrap_or_else(|e| e.into_inner());
                q = q2;
                if out_path.is_file() {
                    return Some(out_path);
                }
                if q.failures.contains_key(&out_path) {
                    return None;
                }
                // drop hub().lock before waiting so the worker can finish and signal completion
                if let Some(existing) = q.jobs.get(&out_path).cloned() {
                    break Some(existing);
                }
            };
            if let Some(existing) = waited_job {
                existing
            } else {
                let job = PendingJob::new();
                q.jobs.insert(out_path.clone(), Arc::clone(&job));
                let src_owned = full.to_path_buf();
                let out_owned = out_path.clone();
                let job_clone = Arc::clone(&job);
                std::thread::spawn(move || {
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        create_thumbnail(&src_owned, &out_owned)
                    }))
                    .unwrap_or(None);
                    {
                        let mut q = hub().lock.lock().unwrap_or_else(|e| e.into_inner());
                        q.jobs.remove(&out_owned);
                        if res.is_none() && q.failures.len() < 1024 {
                            q.failures.insert(out_owned, Instant::now());
                        }
                        hub().cv.notify_all();
                    }
                    job_clone.complete(res);
                });
                job
            }
        }
    };

    let rem = 8000u64.saturating_sub(wait_start.elapsed().as_millis() as u64);
    job.wait_ms(rem)
}

fn create_thumbnail(source: &Path, output: &Path) -> Option<PathBuf> {
    let temp = PathBuf::from(format!(
        "{}.{}.tmp.jpg",
        output.to_string_lossy(),
        Uuid::new_v4().simple()
    ));
    let _reader = clip_files::read_source_guard(source);

    let made = match win32::save_shell_thumbnail(source, &temp) {
        Ok(()) if temp.is_file() => true,
        Err(e) => {
            // the shell has no picture of the file: still being written, or a codec it cannot read. not a crash; the caller gets None and the page asks again or shows the placeholder
            let fname = source.file_name().and_then(|s| s.to_str()).unwrap_or("");
            log::write(&format!(
                "Thumbnail: no picture from the shell for {fname} ({e})"
            ));
            false
        }
        Ok(()) => false,
    };

    if made && fs::rename(&temp, output).is_ok() {
        return Some(output.to_path_buf());
    }
    if temp.exists() {
        let _ = fs::remove_file(&temp);
    }
    None
}

fn fallback_svg(name: &str, bundled_default: &[u8]) -> Vec<u8> {
    let path = constants::app_icons_dir().join("fallback").join(name);
    match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            log::write(&format!("Media.FallbackSvg {name}: {e}"));
            bundled_default.to_vec()
        }
    }
}

pub fn get_placeholder_thumbnail() -> Vec<u8> {
    fallback_svg("placeholder-thumbnail.svg", BUNDLED_PLACEHOLDER_THUMBNAIL)
}

pub fn get_obs_icon_svg() -> Vec<u8> {
    fallback_svg("obs-icon.svg", BUNDLED_OBS_ICON_SVG)
}

// follows the Appearance-tab choice so the dock favicon / served /obs-icon.ico matches everything else
pub fn get_obs_icon_ico() -> Option<PathBuf> {
    schema::effective_replaykit_icon_path().map(PathBuf::from)
}
