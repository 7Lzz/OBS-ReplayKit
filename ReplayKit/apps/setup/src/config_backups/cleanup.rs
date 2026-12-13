// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::config;
use crate::detached_spawn;
use crate::error::SetupError;
use crate::setup_locale;
use crate::setup_log;
use crate::win32;
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use super::*;
use super::archive::*;
use super::win32_fs::*;

pub fn start_cleanup() {
    let exe = win32::current_exe_path();
    if detached_spawn::start(&exe, CLEAR_FLAG, true) == 0 {
        setup_log::line("could not start old OBS backup cleanup");
    }
}

pub fn clear_old() -> i32 {
    let run = (|| -> Result<i32, SetupError> {
        let cache = &config::get().replaykit_setup_cache;
        let _pinned_cache = PinnedPath::new(cache, true)?;
        let lock_path = cache.join("old-backups.lock");
        let Some(_gate) = cleanup_lock(&lock_path)? else {
            return Ok(0);
        };

        setup_log::line("old OBS backup cleanup started");
        let mut bytes = 0u64;
        let mut folders = 0usize;
        if let Some(parent) = config::obs_config().parent()
            && plain_path(parent)?.is_some()
        {
            let _pinned = PinnedPath::new(parent, false)?;
            let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
            for entry in fs::read_dir(parent)?.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().into_owned();
                if let Some(caps) = legacy_name_re().captures(&fname) {
                    candidates.push((p, caps.name("deleting").is_some()));
                }
            }
            candidates.sort_by(|a, b| {
                b.0.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .cmp(a.0.file_name().and_then(|s| s.to_str()).unwrap_or(""))
            });
            let newest = candidates
                .iter()
                .find(|(_, del)| !*del)
                .map(|(p, _)| p.clone());
            let imported = import_legacy(newest.as_deref());
            for (cand_path, deleting) in candidates.into_iter().rev() {
                let was_imported = newest.as_ref() == Some(&cand_path);
                if was_imported && imported.is_none() {
                    continue;
                }
                if delete_legacy(
                    &cand_path,
                    deleting,
                    if was_imported { imported } else { None },
                    &mut bytes,
                ) {
                    folders += 1;
                }
            }
        }
        let uninstall_copies = clear_uninstall_copies(&mut bytes);
        setup_log::line(&format!(
            "old OBS backup cleanup removed {folders} folder(s) and {uninstall_copies} uninstall copy/copies, freeing {bytes} bytes"
        ));
        Ok(0)
    })();
    match run {
        Ok(rc) => rc,
        Err(e) => {
            setup_log::line(&format!("old OBS backup cleanup stopped: {}", e.english()));
            1
        }
    }
}

pub(super) fn cleanup_lock(path: &Path) -> Result<Option<File>, SetupError> {
    match open_stream(path, READ_ACCESS | WRITE_ACCESS, FILE_SHARE_MODE(0), 3, false) {
        Ok(f) => Ok(f),
        Err(e) => {
            let msg = e.english().to_ascii_lowercase();
            if msg.contains("being used") || msg.contains("sharing") || msg.contains("lock") {
                setup_log::line("old OBS backup cleanup is already running");
                return Ok(None);
            }
            Err(e)
        }
    }
}

pub(super) fn import_legacy(path: Option<&Path>) -> Option<FileIdentity> {
    let run = (|| -> Result<Option<FileIdentity>, SetupError> {
        let dir = folder();
        let _pinned = PinnedPath::new(&dir, true)?;
        remove_partials(true)?;
        let Some(p) = path else { return Ok(None) };
        let source = PinnedPath::new(p, false)?;
        if !check_legacy(p, &children(p)?) {
            return Ok(None);
        }
        let identity = file_identity(source.directory(p)?)?;
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let caps = legacy_name_re()
            .captures(fname)
            .ok_or_else(|| setup_locale::error("setup.legacyBackupInvalidTimestamp", &[]))?;
        let stamp_str = caps.name("stamp").map(|m| m.as_str()).unwrap_or("");
        let frac = caps.name("fraction").map(|m| m.as_str()).unwrap_or("");
        let naive = NaiveDateTime::parse_from_str(stamp_str, STAMP_FMT)
            .map_err(|_| setup_locale::error("setup.legacyBackupInvalidTimestamp", &[]))?;
        // the old folders were stamped in local time while every archive name is utc, so the import takes its utc time to keep the newest-first order that prune and the duplicate check read
        let created_utc: DateTime<Utc> = Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|| Utc.from_utc_datetime(&naive));
        let archive = dir.join(format!(
            "{}{frac}-{IMPORT_REASON}.zip",
            created_utc.format(STAMP_FMT)
        ));
        let compare = file_attributes(&archive).map(|_| archive.clone());
        let mut log_fn = |msg: &str| setup_log::line(msg);
        let _snap = save(
            &archive,
            IMPORT_REASON,
            created_utc,
            p,
            Some(p),
            compare.as_deref(),
            Some(&mut log_fn),
        )?;
        setup_log::line(&format!("imported legacy OBS backup {fname}"));
        prune(Some(&mut log_fn));
        Ok(Some(identity))
    })();
    match run {
        Ok(id) => id,
        Err(e) => {
            let name = path
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            setup_log::line(&format!(
                "could not import legacy OBS backup {name}: {}",
                e.english()
            ));
            None
        }
    }
}

pub(super) fn check_legacy(path: &Path, entries: &[PathBuf]) -> bool {
    let allowed = legacy_top();
    for entry in entries {
        let name = entry.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if allowed.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let dir_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        setup_log::line(&format!(
            "left legacy OBS backup with an unexpected top-level entry: {dir_name}/{name}"
        ));
        return false;
    }
    true
}

pub(super) fn delete_legacy(
    path: &Path,
    deleting: bool,
    expected: Option<FileIdentity>,
    bytes: &mut u64,
) -> bool {
    let run = (|| -> Result<bool, SetupError> {
        let Some(parent) = path.parent() else { return Ok(false) };
        let pinned = PinnedPath::new(parent, false)?;
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Some(directory) = open_child(
            pinned.directory(parent)?,
            fname,
            DELETE_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            1,
            DIRECTORY_FILE,
            true,
            false,
        )?
        else {
            return Ok(false);
        };
        require_plain(path, file_attributes_of(directory.raw())?)?;
        if let Some(exp) = expected
            && file_identity(directory.raw())? != exp
        {
            return Err(setup_locale::error(
                "setup.legacyBackupChangedAfterImport",
                &[],
            ));
        }
        let kids_paths = children(path)?;
        if !check_legacy(path, &kids_paths) {
            return Ok(false);
        }
        let target = if deleting {
            path.to_path_buf()
        } else {
            PathBuf::from(format!("{}{DELETING_SUFFIX}", path.display()))
        };
        if !deleting {
            rename_file_handle(directory.raw(), &target)?;
        }
        let before = *bytes;
        let kids: Vec<String> = kids_paths
            .into_iter()
            .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
            .collect();
        let done = delete_children(directory.raw(), &target, &kids, setup_log::line, bytes);
        if done {
            mark_for_deletion(directory.raw())?;
        }
        let tname = target.file_name().and_then(|s| s.to_str()).unwrap_or("");
        setup_log::line(&format!(
            "{}{tname} ({} bytes)",
            if done { "removed " } else { "partially removed " },
            *bytes - before
        ));
        Ok(done)
    })();
    match run {
        Ok(v) => v,
        Err(e) => {
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            setup_log::line(&format!(
                "could not remove legacy OBS backup {fname}: {}",
                e.english()
            ));
            false
        }
    }
}


pub(super) fn clear_uninstall_copies(bytes: &mut u64) -> usize {
    let mut removed = 0usize;
    let obs_cfg = config::obs_config().to_path_buf();
    for dir in [obs_cfg.clone(), obs_cfg.join(SCENES.replace('/', "\\"))] {
        let run = (|| -> Result<(), SetupError> {
            if plain_path(&dir)?.is_none() {
                return Ok(());
            }
            let pinned = PinnedPath::new(&dir, false)?;
            for entry in fs::read_dir(&dir)?.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let fname = entry.file_name().to_string_lossy().into_owned();
                if !fname.to_ascii_lowercase().ends_with(".bak") {
                    continue;
                }
                let Some(caps) = uninstall_name_re().captures(&fname) else {
                    continue;
                };
                let orig = caps.name("original").map(|m| m.as_str()).unwrap_or("");
                let expected = if win32::eq_path(&dir, &obs_cfg) {
                    ROOT_FILES.iter().any(|f| f.eq_ignore_ascii_case(orig))
                } else {
                    orig.to_ascii_lowercase().ends_with(".json")
                };
                if !expected {
                    continue;
                }
                match open_child(
                    pinned.directory(&dir)?,
                    &fname,
                    DELETE_ACCESS | WRITE_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    1,
                    NON_DIRECTORY_FILE,
                    true,
                    true,
                ) {
                    Ok(Some(file)) => {
                        match file_attributes_of(file.raw())
                            .and_then(|a| delete_file_handle(file.raw(), a))
                        {
                            Ok(sz) => {
                                *bytes += sz;
                                removed += 1;
                                setup_log::line(&format!("removed legacy uninstall copy {fname}"));
                            }
                            Err(e) => setup_log::line(&format!(
                                "could not delete legacy uninstall copy {fname}: {}",
                                e.english()
                            )),
                        }
                    }
                    Ok(None) => {}
                    Err(e) => setup_log::line(&format!(
                        "could not delete legacy uninstall copy {fname}: {}",
                        e.english()
                    )),
                }
            }
            Ok(())
        })();
        if let Err(e) = run {
            setup_log::line(&format!(
                "could not scan for OBS uninstall copies: {}",
                e.english()
            ));
        }
    }
    removed
}

pub(super) fn try_stamp(stamp: &str) -> Option<DateTime<Utc>> {
    let naive = NaiveDateTime::parse_from_str(stamp, STAMP_FMT).ok()?;
    Some(Utc.from_utc_datetime(&naive))
}

pub(super) fn archives() -> Result<Vec<PathBuf>, SetupError> {
    let mut out = Vec::new();
    for entry in fs::read_dir(folder())?.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if let Some((st, _, _)) = archive_name_matches(&fname)
            && try_stamp(&st).is_some()
        {
            out.push(p);
        }
    }
    out.sort_by(|a, b| {
        b.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .cmp(a.file_name().and_then(|s| s.to_str()).unwrap_or(""))
    });
    Ok(out)
}

pub(super) fn remove_partials(imported: bool) -> Result<(), SetupError> {
    for entry in fs::read_dir(folder())?.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        let Some(base) = fname.strip_suffix(PARTIAL_SUFFIX) else {
            continue;
        };
        if let Some((st, _, reason)) = archive_name_matches(base)
            && (reason == IMPORT_REASON) == imported
            && try_stamp(&st).is_some()
            && let Some(file) = open_regular(&p, DELETE_ACCESS, FILE_SHARE_MODE(0), 1, true)?
        {
            mark_for_deletion(file.raw())?;
        }
    }
    Ok(())
}

pub(super) fn prune(mut log: Option<&mut dyn FnMut(&str)>) {
    let Ok(list) = archives() else { return };
    for path in list.into_iter().skip(RETAINED) {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        match open_regular(&path, DELETE_ACCESS, FILE_SHARE_MODE(0), 1, true)
            .and_then(|f| {
                if let Some(h) = f {
                    mark_for_deletion(h.raw())?;
                }
                Ok(())
            }) {
            Ok(()) => {
                if let Some(ref mut l) = log {
                    l(&format!("pruned OBS config backup {fname}"));
                }
            }
            Err(e) => {
                setup_log::line(&format!(
                    "could not prune OBS config backup {fname}: {}",
                    e.english()
                ));
            }
        }
    }
}
