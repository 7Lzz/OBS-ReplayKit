// files every clip of the library in the folder of its game, or in Unassigned, Desktop or Mixed; the folder a clip was filed in is kept with it in the clips db, so a clip the user moved by hand in explorer stays where it was put and only a changed game files it again, paired with a ReadDirectoryChangesW folder watcher
use crate::clips::{clip_files, clip_renames, clip_store, library, util};
use crate::config;
use crate::games;
use crate::log;
use crate::state::state;
use crate::win32;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsString, c_void};
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_CREATION,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows::Win32::System::IO::CancelIoEx;
use windows::core::PCWSTR;

// a clip this new may still be written by obs, the hevc fix or a save of the helper, and its game tag may not be written yet
const SETTLE_TICKS: i64 = 45 * util::TICKS_PER_SECOND;
const PASS_MS: u64 = 30_000;
const DB_BATCH: usize = 50;

struct WorkerState {
    started: bool,
    running: bool,
    total: usize,
    done: usize,
    moved: usize,
    pass: i64,
    woken: bool,
    reported: HashSet<String>,
    last_signature: String,
    waiting: bool,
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
            running: false,
            total: 0,
            done: 0,
            moved: 0,
            pass: 0,
            woken: false,
            reported: HashSet::new(),
            last_signature: String::new(),
            waiting: false,
        }),
        cv: Condvar::new(),
    })
}

pub fn start() {
    {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.started {
            return;
        }
        g.started = true;
    }
    start_watcher();
    let _ = std::thread::Builder::new()
        .name("clip-folders".into())
        .spawn(run_loop);
}

// a pass soon instead of on the clock: after a changed game, or a file or folder that showed up in the clip folder
pub fn poke() {
    let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
    g.woken = true;
    worker().cv.notify_all();
}

pub fn status() -> Value {
    let g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "active": g.running && g.total > 0,
        "done": g.done,
        "total": g.total,
        "moved": g.moved,
        "pass": g.pass,
    })
}

fn wait_for_wake(ms: u64) {
    let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
    if g.woken {
        g.woken = false;
        return;
    }
    let (mut g2, _) = worker()
        .cv
        .wait_timeout_while(g, Duration::from_millis(ms), |s| !s.woken)
        .unwrap_or_else(|e| e.into_inner());
    g2.woken = false;
}

fn run_loop() {
    // the startup chores and the first pages go first
    wait_for_wake(10_000);
    while !state().is_shutdown() {
        pass();
        {
            let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
        }
        wait_for_wake(PASS_MS);
        // a burst of explorer events comes in as one pass
        std::thread::sleep(Duration::from_millis(1500));
    }
}

// the section the clips page sorts a clip into and the folder that section is, from the public summary of its tag
fn group_of(summary: &Value) -> (String, String) {
    let kind = summary
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let game = if kind == "game" {
        Some(summary)
    } else if kind == "unknown" {
        summary.get("partial")
    } else {
        None
    };
    let id = game
        .and_then(|g| g.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let gname = game
        .and_then(|g| g.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let folder = library::game_folder_for(gname);
    if !id.is_empty() && !folder.is_empty() {
        return (format!("game:{id}"), folder);
    }
    if kind == "desktop" {
        return ("desktop".into(), "Desktop".into());
    }
    if kind == "mixed" {
        return ("mixed".into(), "Mixed".into());
    }
    ("unknown".into(), "Unassigned".into())
}

fn record_val(folder: &str, group: &str) -> Value {
    json!({ "folder": folder, "group": group })
}

// a folder of the clip folder joins the library once it holds a clip the db knows that the library has lost: a folder renamed in explorer, or one the user moved clips into; a copy of a clip that is still in the library never pulls its folder in
fn adopt(root: &Path, entries: &Map<String, Value>) {
    let known: HashSet<String> = library::game_folders(Some(root))
        .into_iter()
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .collect();
    let missing_ids = clip_renames::missing_identities(root, entries);
    // the library is only listed once a folder holds a clip the db knows, which is rare
    let mut in_library: Option<HashSet<String>> = None;

    let Ok(dirs) = fs::read_dir(root) else {
        return;
    };
    for entry in dirs.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(dir_name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if known.contains(&dir.to_string_lossy().to_ascii_lowercase())
            || util::is_reparse_point(&dir)
            || !library::is_game_folder_name(dir_name)
        {
            continue;
        }
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        let candidates: Vec<PathBuf> = children
            .flatten()
            .take(500)
            .map(|e| e.path())
            .filter(|p| p.is_file() && library::is_library_clip(p))
            .collect();

        if !missing_ids.is_empty()
            && candidates
                .iter()
                .any(|f| clip_renames::identity(f).is_some_and(|id| missing_ids.contains(&id)))
        {
            library::register_folder(root, dir_name);
            continue;
        }

        let known_here: Vec<String> = candidates
            .iter()
            .filter_map(|f| f.file_name().and_then(|s| s.to_str()))
            .filter(|name| {
                entries
                    .get(*name)
                    .and_then(Value::as_object)
                    .is_some_and(|o| o.contains_key("filed") || o.contains_key("capture"))
            })
            .map(ToOwned::to_owned)
            .collect();
        if known_here.is_empty() {
            continue;
        }
        let lib_set = in_library.get_or_insert_with(|| {
            library::library_files(root)
                .into_iter()
                .filter_map(|f| f.file_name().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()))
                .collect()
        });
        if known_here
            .iter()
            .any(|name| !lib_set.contains(&name.to_ascii_lowercase()))
        {
            library::register_folder(root, dir_name);
        }
    }
}

// a folder of the library left with nothing in it, once its last clip was deleted or moved, goes too; one that changed in the last moments may be about to receive a save, and a folder with anything in it is never touched
fn remove_empty_folders(root: &Path) -> bool {
    let settled = util::now_dotnet_ticks() - SETTLE_TICKS;
    let mut waiting = false;
    for dir in library::game_folders(Some(root)) {
        let Ok(mut rd) = fs::read_dir(&dir) else {
            continue;
        };
        if rd.next().is_some() {
            continue;
        }
        if let Ok(meta) = fs::metadata(&dir)
            && (util::meta_mtime_ticks(&meta) > settled || util::meta_ctime_ticks(&meta) > settled)
        {
            waiting = true;
            continue;
        }
        if fs::remove_dir(&dir).is_ok() {
            let fname = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
            log::write(&format!("Clip folders: removed the empty folder {fname}"));
        }
    }
    library::forget_folder_cache();
    waiting
}

// what a pass looks at: the clip folder, its game folders and the db, and the folders straight inside the clip folder that may be adopted
fn pass_signature(root: &Path) -> String {
    let mut parts = vec![
        library::get_clips_cache_signature(root),
        games::recognition_on().to_string(),
    ];
    match fs::read_dir(root) {
        Ok(entries) => {
            let mut sub_parts = Vec::new();
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir()
                    && let Some(n) = p.file_name().and_then(|s| s.to_str())
                    && let Ok(m) = e.metadata()
                {
                    sub_parts.push(format!("{n}:{}", util::meta_mtime_ticks(&m)));
                }
            }
            sub_parts.sort();
            parts.extend(sub_parts);
        }
        Err(_) => parts.push("dirs:error".into()),
    }
    parts.join("|")
}

fn flush_records(root: &Path, records: &mut HashMap<String, Value>) {
    if records.is_empty() {
        return;
    }
    let batch: Vec<(String, Value)> = records.drain().collect();
    let _ = library::update_db(
        |db| {
            for (k, v) in &batch {
                let entry = db
                    .entry(k.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(o) = entry.as_object_mut() {
                    o.insert("filed".into(), v.clone());
                }
            }
            true
        },
        Some(root),
    );
}

struct PlannedMove {
    file: PathBuf,
    name: String,
    folder: String,
    group: String,
    current: String,
}

fn pass() {
    let raw_root = util::full_path(&config::get_clip_dir());
    let root = PathBuf::from(util::trim_trailing_sep(&raw_root.to_string_lossy()));
    if !root.is_dir() {
        return;
    }
    let signature = pass_signature(&root);
    {
        let g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.last_signature == signature && !g.waiting {
            return;
        }
    }
    let recognize = games::recognition_on();
    let mut waiting = false;
    if recognize {
        waiting = remove_empty_folders(&root);
        library::prune_folders(&root);
        if let Ok(entries) = clip_store::read_folder(&config::get_db_path(), &root, |d| Ok(d.clone()))
        {
            adopt(&root, &entries);
        }
    }
    let files: Vec<PathBuf> = library::library_files(&root)
        .into_iter()
        .filter(|f| library::is_library_clip(f))
        .collect();
    if !clip_renames::reconcile(&root, &files) {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        g.waiting = true;
        return;
    }
    if !recognize {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        g.waiting = waiting;
        g.last_signature = pass_signature(&root);
        return;
    }
    let entries = match clip_store::read_folder(&config::get_db_path(), &root, |d| Ok(d.clone())) {
        Ok(m) => m,
        Err(e) => {
            log::write(&format!("Clip folders: pass stopped: {e}"));
            return;
        }
    };

    let mut records: HashMap<String, Value> = HashMap::new();
    let mut moves: Vec<PlannedMove> = Vec::new();
    let settled = util::now_dotnet_ticks() - SETTLE_TICKS;
    let root_str = root.to_string_lossy().to_string();

    for file in files {
        let Some(fname) = file.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(meta) = fs::metadata(&file) else {
            continue;
        };
        let entry = entries.get(fname).and_then(Value::as_object);
        let capture = entry.and_then(|e| e.get("capture")).and_then(Value::as_object);
        let filed = entry.and_then(|e| e.get("filed")).and_then(Value::as_object);
        let filed_folder = filed.and_then(|f| f.get("folder")).and_then(Value::as_str);
        let dir = file.parent().unwrap_or_else(|| Path::new(""));
        let current = if dir.to_string_lossy().eq_ignore_ascii_case(&root_str) {
            String::new()
        } else {
            dir.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        };
        let fresh = util::meta_ctime_ticks(&meta) > settled || util::meta_mtime_ticks(&meta) > settled;
        waiting |= fresh;

        if filed_folder.is_none() {
            if fresh {
                continue;
            }
            let summary = games::public_summary(capture, &file);
            let (group, target) = group_of(&summary);
            // a clip that was never filed is filed from the clip folder or from the game folder the plugin saved it into; one that came into some other folder stays there
            let saved_here = current.is_empty() || library::named_after_folder(fname, &current);
            if !saved_here || current.eq_ignore_ascii_case(&target) {
                records.insert(fname.to_string(), record_val(&current, &group));
            } else {
                moves.push(PlannedMove {
                    file: file.clone(),
                    name: fname.to_string(),
                    folder: target,
                    group,
                    current,
                });
            }
            continue;
        }

        // moved by hand in explorer: the clip stays where the user put it
        let ff = filed_folder.unwrap();
        if !ff.eq_ignore_ascii_case(&current) {
            let summary = games::public_summary(capture, &file);
            let (group, _) = group_of(&summary);
            records.insert(fname.to_string(), record_val(&current, &group));
            continue;
        }
        // a tag that no longer fits the file is being renewed (the hevc fix, an edit saved over the clip), so a filed clip waits for it instead of moving by it
        if capture.is_some() && !games::is_current(capture, &file) {
            waiting = true;
            continue;
        }
        let summary = games::public_summary(capture, &file);
        let (new_group, new_target) = group_of(&summary);
        let old_group = filed
            .and_then(|f| f.get("group"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if new_group == old_group {
            continue;
        }
        if current.eq_ignore_ascii_case(&new_target) {
            records.insert(fname.to_string(), record_val(&current, &new_group));
        } else if !fresh {
            moves.push(PlannedMove {
                file: file.clone(),
                name: fname.to_string(),
                folder: new_target,
                group: new_group,
                current,
            });
        }
    }

    flush_records(&root, &mut records);
    if moves.is_empty() {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        g.waiting = waiting;
        g.last_signature = pass_signature(&root);
        return;
    }

    let total_moves = moves.len();
    {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.total = total_moves;
        g.done = 0;
        g.moved = 0;
        g.pass += 1;
    }

    let mut moved_now = 0usize;
    for mv in moves {
        if state().is_shutdown() {
            break;
        }
        let cur_root_raw = util::full_path(&config::get_clip_dir());
        let cur_root = util::trim_trailing_sep(&cur_root_raw.to_string_lossy()).to_string();
        if !cur_root.eq_ignore_ascii_case(&root_str) {
            break;
        }
        let dir = root.join(&mv.folder);
        let dest = dir.join(&mv.name);
        let move_res = (|| -> std::io::Result<()> {
            fs::create_dir_all(&dir)?;
            if util::is_reparse_point(&dir) {
                return Err(std::io::Error::other("the folder is a link"));
            }
            library::register_folder(&root, &mv.folder);
            if dest.exists() {
                // two files of one name: the one in place keeps it, and this one is left where it is for good
                log::write(&format!(
                    "Clip folders: {} already has {}, left in place",
                    mv.folder, mv.name
                ));
                records.insert(mv.name.clone(), record_val(&mv.current, &mv.group));
            } else if clip_files::try_move_coordinated(&mv.file, &dest)? {
                let fid = clip_renames::identity(&dest);
                if !clip_renames::move_metadata(&root, &mv.file, &dest, fid.as_deref()) {
                    waiting = true;
                }
                records.insert(mv.name.clone(), record_val(&mv.folder, &mv.group));
                moved_now += 1;
            }
            Ok(())
        })();
        if let Err(e) = move_res {
            // open in a player, an editor or another program: the next pass tries it again
            let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
            if g.reported.insert(mv.name.to_ascii_lowercase()) {
                log::write(&format!("Clip folders: {} not moved yet: {e}", mv.name));
            }
        }
        {
            let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
            g.done += 1;
            g.moved = moved_now;
        }
        if records.len() >= DB_BATCH {
            flush_records(&root, &mut records);
        }
    }

    flush_records(&root, &mut records);
    library::forget_folder_cache();
    library::invalidate_cache();
    waiting |= moved_now < total_moves;
    let next_sig = pass_signature(&root);
    {
        let mut g = worker().lock.lock().unwrap_or_else(|e| e.into_inner());
        g.waiting = waiting;
        g.last_signature = next_sig;
    }
    log::write(&format!(
        "Clip folders: filed {moved_now} of {total_moves} clip(s)"
    ));
}

// native Win32 ReadDirectoryChangesW folder watcher for the clip directory
struct ActiveWatcher {
    path: String,
    handle: isize,
    stop: Arc<AtomicBool>,
}

fn watcher_gate() -> &'static Mutex<Option<ActiveWatcher>> {
    static WG: OnceLock<Mutex<Option<ActiveWatcher>>> = OnceLock::new();
    WG.get_or_init(|| Mutex::new(None))
}

fn stop_watcher_locked(wg: &mut Option<ActiveWatcher>) {
    if let Some(w) = wg.take() {
        w.stop.store(true, Ordering::SeqCst);
        if w.handle != 0 {
            // wake ReadDirectoryChangesW; watch_loop owns CloseHandle so the handle is never closed while still in use
            unsafe {
                let _ = CancelIoEx(HANDLE(w.handle as *mut c_void), None);
            }
        }
    }
    let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
    cm.clip_watcher_path.clear();
}

pub fn stop_watcher() {
    let mut wg = watcher_gate().lock().unwrap_or_else(|e| e.into_inner());
    stop_watcher_locked(&mut wg);
}

pub fn start_watcher() {
    let root = util::full_path(&config::get_clip_dir());
    let root_str = root.to_string_lossy().to_string();
    let mut wg = watcher_gate().lock().unwrap_or_else(|e| e.into_inner());
    if wg.as_ref().is_some_and(|w| w.path == root_str && !w.stop.load(Ordering::SeqCst)) {
        return;
    }
    stop_watcher_locked(&mut wg);
    if !root.is_dir() {
        return;
    }

    let wide = win32::to_wide(&root_str);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let Ok(h) = handle else {
        log::write(&format!("Clip watcher disabled for '{root_str}'"));
        return;
    };
    if h == INVALID_HANDLE_VALUE || h.is_invalid() {
        return;
    }

    let raw_handle = h.0 as isize;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    match std::thread::Builder::new()
        .name("clip-watcher".into())
        .spawn(move || watch_loop(raw_handle, stop_loop, root))
    {
        Ok(_) => {
            *wg = Some(ActiveWatcher {
                path: root_str.clone(),
                handle: raw_handle,
                stop,
            });
            let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
            cm.clip_watcher_path = root_str;
        }
        Err(_) => unsafe {
            let _ = CloseHandle(h);
        },
    }
}

fn watch_loop(raw_handle: isize, stop: Arc<AtomicBool>, root: PathBuf) {
    struct HandleGuard(isize);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(self.0 as *mut c_void));
                }
            }
        }
    }
    let _handle_guard = HandleGuard(raw_handle);
    let mut buf = vec![0u8; 64 * 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_CREATION;

    while !stop.load(Ordering::Relaxed) && !state().is_shutdown() {
        let mut bytes_returned = 0u32;
        let ok = unsafe {
            ReadDirectoryChangesW(
                HANDLE(raw_handle as *mut c_void),
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                true,
                filter,
                Some(&mut bytes_returned),
                None,
                None,
            )
            .is_ok()
        };
        if !ok || bytes_returned == 0 {
            if stop.load(Ordering::Relaxed) || state().is_shutdown() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        process_notify_buffer(&buf[..(bytes_returned as usize)], &root);
    }
}

fn process_notify_buffer(buf: &[u8], root: &Path) {
    let mut offset = 0usize;
    let mut invalidated = false;
    let mut poked = false;

    while offset + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName) <= buf.len() {
        let ptr = unsafe { buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION };
        let next_offset = unsafe { (*ptr).NextEntryOffset } as usize;
        let action = unsafe { (*ptr).Action };
        let name_bytes = unsafe { (*ptr).FileNameLength } as usize;
        let name_start = offset + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
        if name_start + name_bytes <= buf.len() {
            let u16_len = name_bytes / 2;
            let mut wide = Vec::with_capacity(u16_len);
            for i in 0..u16_len {
                let lo = buf[name_start + i * 2];
                let hi = buf[name_start + i * 2 + 1];
                wide.push(u16::from_le_bytes([lo, hi]));
            }
            let rel = OsString::from_wide(&wide).to_string_lossy().into_owned();
            let full = root.join(&rel);
            if !invalidated && in_library(&full, root) {
                library::invalidate_cache();
                let mut cm = state().clips_meta.lock().unwrap_or_else(|e| e.into_inner());
                cm.clip_index_repair_queued = true;
                invalidated = true;
            }
            if !poked
                && (action == FILE_ACTION_ADDED
                    || action == FILE_ACTION_RENAMED_NEW_NAME
                    || action == FILE_ACTION_RENAMED_OLD_NAME)
                && in_clip_folder(&full, root)
            {
                poke();
                poked = true;
            }
        }
        if next_offset == 0 {
            break;
        }
        offset += next_offset;
    }
}

fn in_clip_folder(path: &Path, root: &Path) -> bool {
    let root_lossy = root.to_string_lossy();
    let root_s = util::trim_trailing_sep(&root_lossy);
    let Some(dir) = path.parent() else {
        return false;
    };
    let dir_lossy = dir.to_string_lossy();
    let dir_s = util::trim_trailing_sep(&dir_lossy);
    if dir_s.eq_ignore_ascii_case(root_s) {
        return true;
    }
    dir.parent().is_some_and(|p| {
        util::trim_trailing_sep(&p.to_string_lossy()).eq_ignore_ascii_case(root_s)
    })
}

fn in_library(path: &Path, root: &Path) -> bool {
    let root_lossy = root.to_string_lossy();
    let root_s = util::trim_trailing_sep(&root_lossy);
    let Some(dir) = path.parent() else {
        return false;
    };
    let dir_lossy = dir.to_string_lossy();
    let dir_s = util::trim_trailing_sep(&dir_lossy);
    dir_s.eq_ignore_ascii_case(root_s) || library::is_game_folder(dir)
}
