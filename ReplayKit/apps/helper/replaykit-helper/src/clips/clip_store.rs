// cross-process mutex-locked JSON store with write-through atomic replacement and per-folder scoping
use crate::clips::util;
use crate::locales;
use crate::log;
use crate::win32;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use uuid::Uuid;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::core::PCWSTR;

const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const WAIT_OBJECT_0: u32 = 0;
const WAIT_ABANDONED: u32 = 0x0000_0080;

thread_local! {
    // Win32 named mutexes are reentrant on the owning thread; track active acquisitions per thread so nested updates fail instead of clobbering outer writes
    static HELD_FILE_MUTEXES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

struct FileMutex {
    handle: HANDLE,
    hash: String,
}

impl FileMutex {
    fn acquire(path: &Path) -> io::Result<Self> {
        let full = util::full_path(path);
        let hash = util::sha256_hex_upper(full.to_string_lossy().to_uppercase().as_bytes());
        let entered = HELD_FILE_MUTEXES.with(|s| s.borrow_mut().insert(hash.clone()));
        if !entered {
            return Err(io::Error::other(locales::message(
                "clips.clipDatabaseIsBusy",
                &[],
            )));
        }
        let name = win32::to_wide(&format!(r"Local\ReplayKit.Clips.{hash}"));
        let handle = match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
            Ok(h) => h,
            Err(e) => {
                HELD_FILE_MUTEXES.with(|s| s.borrow_mut().remove(&hash));
                return Err(io::Error::other(e.to_string()));
            }
        };
        let wait = unsafe { WaitForSingleObject(handle, 10_000) };
        if wait.0 == WAIT_OBJECT_0 || wait.0 == WAIT_ABANDONED {
            Ok(Self { handle, hash })
        } else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            HELD_FILE_MUTEXES.with(|s| s.borrow_mut().remove(&hash));
            Err(io::Error::other(locales::message(
                "clips.clipDatabaseIsBusy",
                &[],
            )))
        }
    }
}

impl Drop for FileMutex {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
        HELD_FILE_MUTEXES.with(|s| s.borrow_mut().remove(&self.hash));
    }
}

fn load_map(path: &Path, max_bytes: usize) -> io::Result<Map<String, Value>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    if max_bytes > 0 {
        let len = file.metadata()?.len() as usize;
        if len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                locales::message("clips.theSavedStateFileIsToo", &[]),
            ));
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    if clean.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(clean) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid json object",
        )),
    }
}

fn write_map(path: &Path, db: &Map<String, Value>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = Path::new(&format!(
        "{}.{}.tmp",
        path.to_string_lossy(),
        Uuid::new_v4().simple()
    ))
    .to_path_buf();
    let res = (|| -> io::Result<()> {
        let text = serde_json::to_string_pretty(&Value::Object(db.clone()))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .custom_flags(FILE_FLAG_WRITE_THROUGH)
                .open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
        }
        win32::move_file_replace(&temp, path)?;
        Ok(())
    })();
    if temp.exists()
        && let Err(e) = fs::remove_file(&temp)
    {
        log::write(&format!("ClipStore temp cleanup: {e}"));
    }
    res
}

pub fn with_lock<T>(path: &Path, action: impl FnOnce(&Path) -> Result<T, String>) -> Result<T, String> {
    let full = util::full_path(path);
    let _guard = FileMutex::acquire(&full).map_err(|e| e.to_string())?;
    action(&full)
}

pub fn read<T>(
    path: &Path,
    f: impl FnOnce(&Map<String, Value>) -> io::Result<T>,
    max_bytes: usize,
) -> io::Result<T> {
    let full = util::full_path(path);
    let _guard = FileMutex::acquire(&full)?;
    let db = load_map(&full, max_bytes)?;
    f(&db)
}

pub fn update(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> io::Result<bool>,
    max_bytes: usize,
) -> io::Result<bool> {
    let full = util::full_path(path);
    let _guard = FileMutex::acquire(&full)?;
    let mut db = load_map(&full, max_bytes)?;
    if !change(&mut db)? {
        return Ok(false);
    }
    write_map(&full, &db)?;
    Ok(true)
}

pub fn folder_key(folder: &Path) -> String {
    let norm = util::full_path(folder)
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_uppercase();
    util::sha256_hex_upper(norm.as_bytes())
}

fn ensure_folder_mut<'a>(
    db: &'a mut Map<String, Value>,
    folder: &Path,
) -> io::Result<(&'a mut Map<String, Value>, bool)> {
    let key = folder_key(folder);
    let mut created = false;
    if let Some(v) = db.get("_folders")
        && !v.is_object()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            locales::message("clips.invalidClipFolderMetadata", &[]),
        ));
    }
    if !db.contains_key("_folders") {
        // bind legacy filename-only state once; retain original fields for recovery
        let legacy = Value::Object(db.clone());
        let mut folders = Map::new();
        folders.insert(key.clone(), legacy);
        db.insert("_folders".into(), Value::Object(folders));
        created = true;
    }
    let folders = db
        .get_mut("_folders")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                locales::message("clips.invalidClipFolderMetadata", &[]),
            )
        })?;
    if let Some(v) = folders.get(&key)
        && !v.is_object()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            locales::message("clips.invalidClipFolderMetadata", &[]),
        ));
    }
    if !folders.contains_key(&key) {
        folders.insert(key.clone(), Value::Object(Map::new()));
        created = true;
    }
    let scoped = folders
        .get_mut(&key)
        .and_then(Value::as_object_mut)
        .unwrap();
    Ok((scoped, created))
}

pub fn read_folder<T>(
    path: &Path,
    folder: &Path,
    f: impl FnOnce(&Map<String, Value>) -> io::Result<T>,
) -> io::Result<T> {
    let full = util::full_path(path);
    let _guard = FileMutex::acquire(&full)?;
    let mut db = load_map(&full, 0)?;
    let (res, created) = {
        let (scoped, created) = ensure_folder_mut(&mut db, folder)?;
        (f(scoped)?, created)
    };
    if created {
        write_map(&full, &db)?;
    }
    Ok(res)
}

pub fn update_folder(
    path: &Path,
    folder: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> io::Result<bool>,
) -> io::Result<bool> {
    update(
        path,
        |db| {
            let (scoped, created) = ensure_folder_mut(db, folder)?;
            Ok(change(scoped)? || created)
        },
        0,
    )
}

pub fn set_transcode_checked(path: &Path, shortcode: &str, status: i32, percent: i32) -> io::Result<bool> {
    if shortcode.is_empty() {
        return Ok(false);
    }
    let mut found = false;
    let url_match = format!("https://streamable.com/{shortcode}");
    update(
        path,
        |db| {
            let mut changed = false;
            let update_owner = |owner: &mut Map<String, Value>,
                                found: &mut bool,
                                changed: &mut bool| {
                for (_, val) in owner.iter_mut() {
                    let Some(entry) = val.as_object_mut() else {
                        continue;
                    };
                    let matches = if let Some(sc) = entry.get("shortcode").and_then(Value::as_str) {
                        sc == shortcode
                    } else {
                        entry.get("url").and_then(Value::as_str) == Some(url_match.as_str())
                    };
                    if !matches {
                        continue;
                    }
                    *found = true;
                    let cur = entry
                        .get("transcode_status")
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32;
                    if cur >= 2 && (status < 2 || status == 4) {
                        continue;
                    }
                    entry.insert("transcode_status".into(), Value::from(status));
                    entry.insert("transcode_percent".into(), Value::from(percent));
                    entry.insert("ready".into(), Value::Bool(status == 2));
                    entry.insert("failed".into(), Value::Bool(status == 3));
                    if status == 4 {
                        entry.insert(
                            "transcode_error".into(),
                            Value::String(locales::message("clips.streamableCheckTimedOut", &[])),
                        );
                    } else {
                        entry.remove("transcode_error");
                    }
                    *changed = true;
                }
            };
            if let Some(folders) = db.get_mut("_folders").and_then(Value::as_object_mut) {
                for (_, fv) in folders.iter_mut() {
                    if let Some(fm) = fv.as_object_mut() {
                        update_owner(fm, &mut found, &mut changed);
                    }
                }
            }
            update_owner(db, &mut found, &mut changed);
            Ok(changed)
        },
        0,
    )?;
    Ok(found)
}

pub fn set_transcode(path: &Path, shortcode: &str, status: i32, percent: i32) -> bool {
    set_transcode_checked(path, shortcode, status, percent).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reentrant_with_lock_fails_fast_with_busy_message() {
        let dir = std::env::temp_dir().join(format!("rk_clip_store_reent_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("clips_db.json");
        let expected = locales::message("clips.clipDatabaseIsBusy", &[]);
        let res = with_lock(&db, |p| {
            let inner = with_lock(p, |_| Ok(()));
            assert_eq!(inner.unwrap_err(), expected);
            Ok(())
        });
        assert!(res.is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reentrant_read_and_update_fail_fast_and_release_guard_on_error() {
        let dir = std::env::temp_dir().join(format!("rk_clip_store_reent2_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("clips_db.json");
        let alt_db = dir.join(".").join("CLIPS_DB.JSON");
        let folder = dir.join("clips");
        let expected = locales::message("clips.clipDatabaseIsBusy", &[]);

        let err_res: Result<(), String> = with_lock(&db, |_| {
            let r_err = read(&alt_db, |_| Ok(()), 0).unwrap_err();
            assert_eq!(r_err.to_string(), expected);
            let u_err = update(&alt_db, |_| Ok(false), 0).unwrap_err();
            assert_eq!(u_err.to_string(), expected);
            let rf_err = read_folder(&alt_db, &folder, |_| Ok(())).unwrap_err();
            assert_eq!(rf_err.to_string(), expected);
            let uf_err = update_folder(&alt_db, &folder, |_| Ok(false)).unwrap_err();
            assert_eq!(uf_err.to_string(), expected);
            Err("outer-error".to_string())
        });
        assert_eq!(err_res.unwrap_err(), "outer-error");

        // thread-local guard must be cleared after outer error so subsequent lock succeeds
        let after = with_lock(&db, |_| Ok(99));
        assert_eq!(after.unwrap(), 99);
        let _ = fs::remove_dir_all(&dir);
    }
}
