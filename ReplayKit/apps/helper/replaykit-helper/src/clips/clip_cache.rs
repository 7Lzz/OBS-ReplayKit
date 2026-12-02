// the temporary files that make a clip quick to open in the editor the next time: its audio tracks, its film strip and its keyframes. they live under the temp folder of replaykit, the storage card counts them and can empty them, and once they pass the budget the entries used longest ago go first
use crate::clips::{library, util};
use crate::editor::{drafts, job_coordinator};
use crate::state::constants;
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

// what a folder carries once everything in it is made, so one that is still being filled is never taken for an old one
pub const DONE_MARKER: &str = "done";
// all kinds together; ten minutes of a clip take about ten megabytes of tracks and a few hundred kilobytes of strip
const BUDGET_BYTES: u64 = 400 * 1024 * 1024;
// nothing is kept for longer than this without being used, whatever room is left
const MAX_IDLE: Duration = Duration::from_secs(30 * 86_400);
// an unfinished entry younger than this belongs to a job that is still running (longer than audio track extraction's 20 min cap)
const UNFINISHED_GRACE: Duration = Duration::from_secs(25 * 60);

fn gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

fn key_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{16}$").unwrap())
}

static OLD_LOCATION_RETIRED: AtomicBool = AtomicBool::new(false);

struct CacheEntry {
    path: PathBuf,
    is_dir: bool,
    is_import: bool,
    bytes: u64,
    last_use: SystemTime,
    busy: bool,
}

pub fn kind_dir(kind: &str) -> PathBuf {
    constants::cache_dir().join(kind)
}

pub fn is_valid_key(key: &str) -> bool {
    key_re().is_match(key)
}

// one entry per state of a clip, so an edited or replaced clip never shows what was made from its old self
pub fn key_for(name: &str, full: &Path, tag: &str) -> Option<String> {
    let meta = fs::metadata(full).ok()?;
    let ident = library::cache_identity(full)
        .to_string_lossy()
        .to_uppercase();
    let payload = format!(
        "{ident}|{name}|{}|{}|{tag}",
        meta.len(),
        util::meta_mtime_ticks(&meta)
    );
    let digest = util::sha1_digest(payload.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Some(hex)
}

// marks an entry as used just now, so it is the last one to go
pub fn touch(entry: &Path) {
    let now = util::now_dotnet_ticks();
    let _ = util::set_file_times_ticks(entry, None, Some(now));
}

fn dir_bytes_recursive(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            total += dir_bytes_recursive(&p);
        } else if let Ok(m) = e.metadata() {
            total += m.len();
        }
    }
    total
}

fn collect_entries() -> Vec<CacheEntry> {
    let mut list = Vec::new();
    let now = SystemTime::now();
    let referenced = drafts::referenced_assets();
    let editor_open = job_coordinator::has_open_editor();
    let active_jobs = job_coordinator::has_active_jobs();
    let Ok(kinds) = fs::read_dir(constants::cache_dir()) else {
        return list;
    };
    for kind_entry in kinds.flatten() {
        let kind_path = kind_entry.path();
        if !kind_path.is_dir() {
            continue;
        }
        let kind_name = kind_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let is_import = kind_name.eq_ignore_ascii_case("imports")
            || kind_name.eq_ignore_ascii_case("media")
            || kind_name.eq_ignore_ascii_case("videos");
        let is_editor_cache = kind_name.eq_ignore_ascii_case("tracks")
            || kind_name.eq_ignore_ascii_case("film")
            || kind_name.eq_ignore_ascii_case("keyframes");
        let Ok(children) = fs::read_dir(&kind_path) else {
            continue;
        };
        for child in children.flatten() {
            let p = child.path();
            let Ok(meta) = child.metadata() else {
                continue;
            };
            let last_use = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = now.duration_since(last_use).unwrap_or_default();
            if meta.is_dir() {
                let done = p.join(DONE_MARKER).is_file();
                let dir_key = p.to_string_lossy().to_ascii_lowercase();
                let held = (is_import
                    && (editor_open
                        || active_jobs
                        || referenced
                            .as_ref()
                            .is_none_or(|set| set.contains(&dir_key))))
                    || (is_editor_cache && editor_open);
                list.push(CacheEntry {
                    bytes: dir_bytes_recursive(&p),
                    path: p,
                    is_dir: true,
                    is_import,
                    last_use,
                    busy: held || (!done && age < UNFINISHED_GRACE),
                });
            } else {
                let is_tmp = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".tmp"));
                list.push(CacheEntry {
                    bytes: meta.len(),
                    path: p,
                    is_dir: false,
                    is_import: false,
                    last_use,
                    busy: is_tmp && age < UNFINISHED_GRACE,
                });
            }
        }
    }
    list
}

fn remove_entry(entry: &CacheEntry) -> bool {
    if entry.is_import {
        job_coordinator::remove_unused_import(|| delete_entry(entry))
    } else {
        delete_entry(entry)
    }
}

// a file that is being played or read right now cannot go, and is left for the next pass
fn delete_entry(entry: &CacheEntry) -> bool {
    if entry.is_dir {
        fs::remove_dir_all(&entry.path).is_ok()
    } else {
        fs::remove_file(&entry.path).is_ok()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy();
    let sb = b.to_string_lossy();
    if sa.is_empty() || sb.is_empty() {
        return false;
    }
    sa.trim_end_matches('\\')
        .eq_ignore_ascii_case(sb.trim_end_matches('\\'))
}

// the audio tracks used to live in the scratch folder; that copy is of no use to anything now
fn retire_old_location() {
    if OLD_LOCATION_RETIRED.swap(true, Ordering::SeqCst) {
        return;
    }
    let old = constants::scratch_dir().join("tracks");
    if old.is_dir() {
        let _ = fs::remove_dir_all(&old);
    }
}

// makes room before a new entry is made: what has been idle for too long goes, and then the least recently used until the cache is under its budget. the entry about to be made is never touched
pub fn prune(keep: &Path) {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    retire_old_location();
    let mut entries = collect_entries();
    let now = SystemTime::now();
    let mut total: u64 = entries.iter().map(|e| e.bytes).sum();

    let mut i = 0;
    while i < entries.len() {
        let idle = now
            .duration_since(entries[i].last_use)
            .unwrap_or_default()
            > MAX_IDLE;
        if !entries[i].busy && !same_path(&entries[i].path, keep) && idle && remove_entry(&entries[i]) {
            total = total.saturating_sub(entries[i].bytes);
            entries.remove(i);
            continue;
        }
        i += 1;
    }

    if total <= BUDGET_BYTES {
        return;
    }
    entries.sort_by_key(|e| e.last_use);
    for entry in &entries {
        if total <= BUDGET_BYTES {
            break;
        }
        if entry.busy || same_path(&entry.path, keep) {
            continue;
        }
        if remove_entry(entry) {
            total = total.saturating_sub(entry.bytes);
        }
    }
}

// how much room the cache takes now, for the storage card
pub fn total_bytes() -> u64 {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    collect_entries().iter().map(|e| e.bytes).sum()
}

// empties the cache for the storage card; what a job is still making is left alone. returns the bytes given back and entry count
pub fn clear() -> (u64, usize) {
    let _g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let mut freed = 0u64;
    let mut removed = 0usize;
    for entry in collect_entries() {
        if !entry.busy && remove_entry(&entry) {
            freed += entry.bytes;
            removed += 1;
        }
    }
    (freed, removed)
}
