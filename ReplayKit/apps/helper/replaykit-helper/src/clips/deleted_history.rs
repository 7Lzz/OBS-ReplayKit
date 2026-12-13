// deleted clips and screenshots wait here for the days the storage settings keep them, so a delete can be taken back; the file moves into a hidden folder of its own clip folder (the same drive, so the move is instant) under an id, and where it came from, with its row of the clips db, lives in deleted_history.json
use crate::clips::{clip_files, clip_store, gif_exports, library, screenshots, util, SafeClipPath};
use crate::config;
use crate::editor::drafts;
use crate::games;
use crate::locales;
use crate::log;
use crate::shared::state_layout;
use crate::shared_values::{STATE_LAYOUT_DELETED_HISTORY_FILE, STATE_LAYOUT_DELETED_HISTORY_FOLDER};
use crate::state::state;
use crate::upload::uploader;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use uuid::Uuid;

const FOLDER_NAME: &str = STATE_LAYOUT_DELETED_HISTORY_FOLDER;
const PURGE_SECS: u64 = 3600;

struct HistoryState {
    started: bool,
    recovered_roots: HashSet<String>,
}

fn gate() -> &'static Mutex<HistoryState> {
    static G: OnceLock<Mutex<HistoryState>> = OnceLock::new();
    G.get_or_init(|| {
        Mutex::new(HistoryState {
            started: false,
            recovered_roots: HashSet::new(),
        })
    })
}

fn store_path() -> PathBuf {
    state_layout::resolve(&config::get_replaykit_root(), STATE_LAYOUT_DELETED_HISTORY_FILE)
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

// what an item is: a clip, a screenshot of the Screenshots folder or a gif of the GIFs folder; the last two sit one folder below the library and keep no row of the clips db
fn kind_of(entry: &Map<String, Value>) -> &'static str {
    match entry.get("kind").and_then(Value::as_str) {
        Some("screenshot") => "screenshot",
        Some("gif") => "gif",
        _ => "clip",
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn has_backup(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let prefix = format!("{fname}.broken-");
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(&prefix))
    })
}

// keep a damaged record aside and recover the unindexed files of each library when that library is selected
fn heal_locked(st: &mut HistoryState) {
    let mut store = store_path();
    if let Err(e) = clip_store::read(&store, |_| Ok(()), 0)
        && e.kind() == io::ErrorKind::InvalidData
    {
        let aside = PathBuf::from(format!(
            "{}.broken-{}",
            store.to_string_lossy(),
            Uuid::new_v4().simple()
        ));
        if fs::rename(&store, &aside).is_ok() {
            store = store_path();
            st.recovered_roots.clear();
            let aname = aside.file_name().and_then(|s| s.to_str()).unwrap_or("");
            log::write(&format!(
                "Deleted history: kept the unreadable record as {aname}"
            ));
        }
    }

    let root = util::full_path(&config::get_clip_dir());
    let key = format!(
        "{}\n{}",
        store.to_string_lossy().to_ascii_lowercase(),
        util::trim_trailing_sep(&root.to_string_lossy()).to_ascii_lowercase()
    );
    if st.recovered_roots.contains(&key) {
        return;
    }
    let any_backup = state_layout::all_paths(
        &config::get_replaykit_root(),
        STATE_LAYOUT_DELETED_HISTORY_FILE,
    )
    .iter()
    .any(|p| has_backup(p));
    if !any_backup {
        st.recovered_roots.insert(key);
        return;
    }

    let dir = root.join(FOLDER_NAME);
    let mut recovered = Map::new();
    if dir.is_dir() && !util::is_reparse_point(&dir) {
        let days = util::deleted_history_days().max(1);
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
            for file in files {
                if !file.is_file() || util::is_reparse_point(&file) {
                    continue;
                }
                let Some(fname) = file.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Some(stem) = file.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !valid_id(stem) {
                    continue;
                }
                let ext = file
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|s| format!(".{}", s.to_ascii_lowercase()))
                    .unwrap_or_default();
                let shot = ext == ".png";
                let gif = ext == ".gif";
                if !shot && !gif && library::get_safe_filename(fname).is_none() {
                    continue;
                }
                let size = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
                let idx = recovered.len() + 1;
                recovered.insert(
                    stem.to_string(),
                    json!({
                        "kind": if shot { "screenshot" } else if gif { "gif" } else { "clip" },
                        "name": format!("Recovered {idx}{ext}"),
                        "folder": root.join(if shot { "Screenshots" } else if gif { "GIFs" } else { "Unassigned" }).to_string_lossy().to_string(),
                        "stored": file.to_string_lossy().to_string(),
                        "size": size,
                        "deletedAt": util::now_unix_secs(),
                        "keepDays": days,
                    }),
                );
            }
        }
    }

    let mut added = 0usize;
    if !recovered.is_empty() {
        let _ = clip_store::update(
            &store,
            |db| {
                for (k, v) in &recovered {
                    if db.contains_key(k) {
                        continue;
                    }
                    db.insert(k.clone(), v.clone());
                    added += 1;
                }
                Ok(added > 0)
            },
            0,
        );
    }
    st.recovered_roots.insert(key);
    if added > 0 {
        log::write(&format!(
            "Deleted history: recovered {added} item(s) from the hidden folder"
        ));
    }
}

// moves the file into the history and says so; false when deleted history is off, and the caller then deletes it for good
pub fn keep(
    path: &Path,
    kind: &str,
    library_root: &Path,
    record: Option<Map<String, Value>>,
) -> io::Result<bool> {
    let days = util::deleted_history_days();
    if days <= 0 {
        return Ok(false);
    }
    let dir = util::full_path(library_root).join(FOLDER_NAME);
    fs::create_dir_all(&dir)?;
    if util::is_reparse_point(&dir) {
        return Err(io::Error::other(locales::message(
            "storage.theDeletedHistoryFolderCannotBe",
            &[],
        )));
    }
    let _ = util::set_hidden_attribute(&dir);

    let meta = fs::metadata(path)?;
    let id = Uuid::new_v4().simple().to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    let stored = dir.join(format!("{id}{ext}"));
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let folder = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut entry = Map::new();
    entry.insert("kind".into(), Value::String(kind.to_string()));
    entry.insert("name".into(), Value::String(fname.to_string()));
    entry.insert("folder".into(), Value::String(folder));
    entry.insert(
        "stored".into(),
        Value::String(stored.to_string_lossy().to_string()),
    );
    entry.insert("size".into(), json!(meta.len()));
    entry.insert("deletedAt".into(), json!(util::now_unix_secs()));
    entry.insert("keepDays".into(), json!(days));
    if let Some(rec) = record {
        entry.insert("record".into(), Value::Object(rec));
    }

    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    heal_locked(&mut st);
    clip_files::move_when_free(path, &stored)?;
    if let Err(e) = clip_store::update(
        &store_path(),
        |db| {
            db.insert(id.clone(), Value::Object(entry.clone()));
            Ok(true)
        },
        0,
    ) {
        // a file the history has no record of could never be restored, so the delete is undone and fails the way it would have
        let _ = clip_files::move_when_free(&stored, path);
        return Err(e);
    }
    Ok(true)
}

// the days an item is kept: the setting now, or the days it was deleted with once history was turned off, so turning it off never removes what is already there
fn days_for(entry: &Map<String, Value>, setting_days: i32) -> i32 {
    if setting_days > 0 {
        setting_days
    } else {
        entry
            .get("keepDays")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1) as i32
    }
}

pub fn list() -> io::Result<Value> {
    purge();
    let days = util::deleted_history_days();
    let db = {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        heal_locked(&mut st);
        clip_store::read(&store_path(), |d| Ok(d.clone()), 0)?
    };
    let mut rows: Vec<(i64, String, Map<String, Value>)> = db
        .into_iter()
        .filter_map(|(k, v)| {
            let o = v.as_object()?.clone();
            let del_at = o.get("deletedAt").and_then(Value::as_i64).unwrap_or(0);
            Some((del_at, k, o))
        })
        .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut items = Vec::new();
    let mut total = 0u64;
    for (deleted_at, id, entry) in rows {
        let Some(stored) = entry.get("stored").and_then(Value::as_str) else {
            continue;
        };
        let stored_path = Path::new(stored);
        if stored.is_empty() || !stored_path.is_file() {
            continue;
        }
        let size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
        total += size;
        let kind = kind_of(&entry);
        let record = entry.get("record").and_then(Value::as_object);
        let capture = match kind {
            "clip" => record
                .and_then(|r| r.get("capture"))
                .and_then(Value::as_object),
            "screenshot" => record,
            _ => None,
        };
        let expires_at = deleted_at + (days_for(&entry, days) as i64) * 86_400;
        items.push(json!({
            "id": id,
            "kind": kind,
            "name": entry.get("name").and_then(Value::as_str).unwrap_or(""),
            "size": size,
            "mtime": deleted_at,
            "deletedAt": deleted_at,
            "expiresAt": expires_at,
            "capture": games::public_summary(capture, stored_path),
        }));
    }
    Ok(json!({
        "ok": true,
        "days": days,
        "bytes": total,
        "items": items,
    }))
}

// the file of an item for its picture; None for an id the history does not hold
pub fn stored_file(id: &str) -> Option<(PathBuf, &'static str)> {
    if !valid_id(id) {
        return None;
    }
    let _st = gate().lock().unwrap_or_else(|e| e.into_inner());
    let entry = clip_store::read(
        &store_path(),
        |db| Ok(db.get(id).and_then(Value::as_object).cloned()),
        0,
    )
    .ok()??;
    let stored = entry.get("stored").and_then(Value::as_str)?;
    let p = PathBuf::from(stored);
    if stored.is_empty() || !p.is_file() {
        return None;
    }
    Some((p, kind_of(&entry)))
}

pub fn preview_file(id: &str) -> Option<SafeClipPath> {
    let (stored, kind) = stored_file(id)?;
    if !stored.is_absolute() {
        return None;
    }
    let fname = stored.file_name().and_then(|s| s.to_str())?;
    let ext = stored
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    if kind == "clip" {
        library::get_safe_filename(fname)?;
    } else if kind != "gif" || ext != ".gif" {
        return None;
    }
    if fname != format!("{id}{ext}") {
        return None;
    }
    let dir = stored.parent()?;
    if dir.file_name().and_then(|s| s.to_str()) != Some(FOLDER_NAME)
        || util::is_reparse_point(dir)
        || util::is_reparse_point(&stored)
    {
        return None;
    }
    Some(SafeClipPath {
        name: fname.to_string(),
        full: util::full_path(&stored),
        rel: fname.to_string(),
    })
}

// the name the item had, or the first "(restored)" one that no clip of the library and no file of the folder has
fn free_name(folder: &Path, root: &Path, name: &str, screenshot_or_gif: bool) -> Option<String> {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{s}"))
        .unwrap_or_default();
    for n in 1..=100 {
        let cand = if n == 1 {
            name.to_string()
        } else if n == 2 {
            format!("{stem} (restored){ext}")
        } else {
            format!("{stem} (restored {}){ext}", n - 1)
        };
        let full = folder.join(&cand);
        if full.to_string_lossy().len() >= 260 {
            return None;
        }
        if full.exists() {
            continue;
        }
        if !screenshot_or_gif && library::name_taken(&cand, Some(root)) {
            continue;
        }
        return Some(cand);
    }
    None
}

fn forget(id: &str) {
    let _ = clip_store::update(&store_path(), |db| Ok(db.remove(id).is_some()), 0);
}

// puts the file back where it was deleted from, under its own name unless another file took it since, with its row of the clips db
pub fn restore(id: &str) -> io::Result<Value> {
    if !valid_id(id) {
        return Ok(fail(locales::message(
            "storage.thatDeletedItemWasNotFound",
            &[],
        )));
    }
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    heal_locked(&mut st);
    let entry = clip_store::read(
        &store_path(),
        |db| Ok(db.get(id).and_then(Value::as_object).cloned()),
        0,
    )?;
    let Some(entry) = entry else {
        return Ok(fail(locales::message(
            "storage.thatDeletedItemIsNoLonger",
            &[],
        )));
    };
    let stored_str = entry.get("stored").and_then(Value::as_str).unwrap_or("");
    let stored = Path::new(stored_str);
    if stored_str.is_empty() || !stored.is_file() {
        forget(id);
        return Ok(fail(locales::message(
            "storage.thatDeletedItemIsNoLonger",
            &[],
        )));
    }
    let kind = kind_of(&entry);
    let gif = kind == "gif";
    // a screenshot and a gif live in a folder of their own under the library, and both are restored the same way
    let screenshot = kind == "screenshot" || gif;
    let folder_str = entry.get("folder").and_then(Value::as_str).unwrap_or("");
    let folder = Path::new(folder_str);
    let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
    let valid_name = if gif {
        gif_exports::valid_name(name)
    } else if screenshot {
        screenshots::valid_name(name)
    } else {
        library::get_safe_filename(name).is_some()
    };
    if !folder.is_absolute() || !valid_name {
        return Ok(fail(locales::message(
            "storage.whereThatItemCameFromIs",
            &[],
        )));
    }
    fs::create_dir_all(folder)?;
    if util::is_reparse_point(folder) {
        return Ok(fail(locales::message(
            "storage.theFolderItCameFromIs",
            &[],
        )));
    }
    let root = stored
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new(""));
    // a game folder that was removed once it was empty joins the library again
    if !screenshot {
        let f_full = util::full_path(folder);
        let r_full = util::full_path(root);
        let f_trim = f_full.to_string_lossy();
        let r_trim = r_full.to_string_lossy();
        if !f_trim
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(r_trim.trim_end_matches('\\'))
            && let Some(sub) = f_full.file_name().and_then(|s| s.to_str())
        {
            library::register_folder(&r_full, sub);
        }
    }
    let Some(restored) = free_name(folder, root, name, screenshot) else {
        return Ok(fail(locales::message("storage.thereIsNoFreeNameTo", &[])));
    };
    let target = folder.join(&restored);
    // reserve the destination in the coordinator and move with no-clobber so a racing save/rename can never be overwritten
    let req_id = crate::upload::upload_state::new_request_id();
    let _res = match crate::editor::job_coordinator::try_reserve(
        &req_id,
        &restored,
        &target,
        "rename",
        None,
        None,
    ) {
        Ok(r) => r,
        Err(busy) => return Ok(fail(busy)),
    };
    if let Err(e) = replaykit_shared::win32_common::move_file_no_clobber(stored, &target) {
        if e.kind() == io::ErrorKind::AlreadyExists
            || matches!(e.raw_os_error(), Some(80 | 183))
            || target.exists()
        {
            return Ok(fail(locales::message(
                "storage.anotherClipJustTookThatName",
                &[],
            )));
        }
        return Err(e);
    }
    forget(id);

    let record = entry.get("record").and_then(Value::as_object).cloned();
    if gif {
        // gifs keep no clips_db entry
    } else if screenshot {
        if let Some(rec) = record {
            games::write_capture(&target, &rec, false);
        }
    } else if let Some(rec) = record {
        let rec_val = Value::Object(rec.clone());
        let _ = library::update_library_db(
            |db| {
                db.insert(restored.clone(), rec_val.clone());
                true
            },
            root,
        );
        let _ = uploader::resume_transcode_poll(&restored, &rec, false);
    } else {
        library::invalidate_cache();
    }
    Ok(json!({ "ok": true, "name": restored, "kind": kind }))
}

// a stored file that cannot be deleted right now (open in another program) returns an error, and its record stays for the next try
fn delete_stored(entry: &Map<String, Value>) -> io::Result<()> {
    let Some(stored) = entry.get("stored").and_then(Value::as_str) else {
        return Ok(());
    };
    let p = Path::new(stored);
    if stored.is_empty() || !p.is_file() {
        return Ok(());
    }
    if util::is_reparse_point(p) {
        return Err(io::Error::other(locales::message(
            "storage.aDeletedItemIsALink",
            &[],
        )));
    }
    fs::remove_file(p)?;
    forget_draft(entry);
    Ok(())
}

// the draft of a clip stays while the clip can still be restored; once it is gone for good the draft goes too, unless a clip has taken its path since
fn forget_draft(entry: &Map<String, Value>) {
    if kind_of(entry) != "clip" {
        return;
    }
    let folder = entry.get("folder").and_then(Value::as_str).unwrap_or("");
    let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
    let folder_path = Path::new(folder);
    if !folder_path.is_absolute() || library::get_safe_filename(name).is_none() {
        return;
    }
    let original = folder_path.join(name);
    if !original.exists() {
        drafts::forget(&original);
    }
}

pub fn remove(id: &str) -> io::Result<Value> {
    if !valid_id(id) {
        return Ok(fail(locales::message(
            "storage.thatDeletedItemWasNotFound",
            &[],
        )));
    }
    let entry = {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        heal_locked(&mut st);
        clip_store::read(
            &store_path(),
            |db| Ok(db.get(id).and_then(Value::as_object).cloned()),
            0,
        )?
    };
    let Some(entry) = entry else {
        return Ok(fail(locales::message(
            "storage.thatDeletedItemWasNotFound",
            &[],
        )));
    };
    delete_stored(&entry)?;
    let _st = gate().lock().unwrap_or_else(|e| e.into_inner());
    forget(id);
    Ok(json!({ "ok": true }))
}

pub fn empty() -> io::Result<Value> {
    let db = {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        heal_locked(&mut st);
        clip_store::read(&store_path(), |d| Ok(d.clone()), 0)?
    };
    let mut gone: Vec<String> = Vec::new();
    let mut err: Option<io::Error> = None;
    for (id, val) in db {
        if let Some(entry) = val.as_object()
            && let Err(e) = delete_stored(entry)
        {
            err = Some(e);
            break;
        }
        gone.push(id);
    }
    // drop the records already deleted even if a later file is open in another program
    if !gone.is_empty() {
        let _st = gate().lock().unwrap_or_else(|e| e.into_inner());
        let _ = clip_store::update(
            &store_path(),
            |data| {
                let mut changed = false;
                for id in &gone {
                    changed |= data.remove(id).is_some();
                }
                Ok(changed)
            },
            0,
        );
    }
    if let Some(e) = err {
        return Err(e);
    }
    Ok(json!({ "ok": true, "removed": gone.len() }))
}

// deletes for good what has been kept its days, and drops records whose file is gone
pub fn purge() {
    let days = util::deleted_history_days();
    let now = util::now_unix_secs();
    let db = {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        heal_locked(&mut st);
        match clip_store::read(&store_path(), |d| Ok(d.clone()), 0) {
            Ok(d) => d,
            Err(e) => {
                log::write(&format!("Deleted history: could not be read: {e}"));
                return;
            }
        }
    };
    let mut gone = Vec::new();
    for (id, val) in db {
        let Some(entry) = val.as_object() else {
            gone.push(id);
            continue;
        };
        let stored = entry.get("stored").and_then(Value::as_str).unwrap_or("");
        let missing = stored.is_empty() || !Path::new(stored).is_file();
        let deleted_at = entry.get("deletedAt").and_then(Value::as_i64).unwrap_or(0);
        let expired = now - deleted_at >= (days_for(entry, days) as i64) * 86_400;
        if !missing && !expired {
            continue;
        }
        if !missing
            && let Err(e) = delete_stored(entry)
        {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            log::write(&format!("Deleted history: {name} not removed yet: {e}"));
            continue;
        }
        gone.push(id);
    }
    if gone.is_empty() {
        return;
    }
    let count = gone.len();
    let _st = gate().lock().unwrap_or_else(|e| e.into_inner());
    let _ = clip_store::update(
        &store_path(),
        |data| {
            let mut changed = false;
            for id in &gone {
                changed |= data.remove(id).is_some();
            }
            Ok(changed)
        },
        0,
    );
    log::write(&format!(
        "Deleted history: removed {count} item(s) for good"
    ));
}

pub fn start() {
    {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        if st.started {
            return;
        }
        st.started = true;
    }
    let _ = std::thread::Builder::new()
        .name("deleted-history".into())
        .spawn(|| {
            // after the startup chores, then once an hour
            for _ in 0..60 {
                if state().is_shutdown() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            while !state().is_shutdown() {
                purge();
                for _ in 0..PURGE_SECS {
                    if state().is_shutdown() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
}
