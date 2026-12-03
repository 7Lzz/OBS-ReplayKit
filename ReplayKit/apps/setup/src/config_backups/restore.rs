// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::config;
use crate::error::SetupError;
use crate::prefs;
use crate::setup_locale;
use crate::setup_log;
use crate::win32;
use chrono::DateTime;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use zip::ZipArchive;

use super::*;
use super::archive::*;
use super::win32_fs::*;

pub(super) fn read_archive(
    file: &mut File,
    reason: &str,
    staging: Option<&Path>,
) -> Result<Manifest, SetupError> {
    file.seek(SeekFrom::Start(0))?;
    let mut zip = ZipArchive::new(file)?;
    let mut entries: HashMap<String, (String, usize, u64)> = HashMap::new();
    for i in 0..zip.len() {
        let entry = zip.by_index(i)?;
        let name = entry.name().to_string();
        let lower = name.to_ascii_lowercase();
        if (name != MANIFEST_NAME && !safe_entry(&name)) || entries.contains_key(&lower) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theObsConfigBackupHasABadEntry",
                &[],
            )));
        }
        entries.insert(lower, (name, i, entry.size()));
    }
    let Some((_, manifest_idx, manifest_len)) = entries.get(&MANIFEST_NAME.to_ascii_lowercase()).cloned() else {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theObsConfigBackupListIsMissing",
            &[],
        )));
    };
    if manifest_len > MANIFEST_LIMIT {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theObsConfigBackupListIsMissing",
            &[],
        )));
    }

    let manifest: Manifest = {
        let mut entry = zip.by_index(manifest_idx)?;
        let mut buf = Cursor::new(Vec::new());
        hash_file(MANIFEST_NAME, &mut entry, Some(&mut buf), manifest_len)?;
        let raw = String::from_utf8(buf.into_inner())
            .map_err(|_| SetupError::plain(setup_locale::message("setup.theObsConfigBackupListIsInvalid", &[])))?;
        let mut de = serde_json::Deserializer::from_str(&raw);
        let parsed = Manifest::deserialize(&mut de)?;
        if de.end().is_err() {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theObsConfigBackupListHasExtraData",
                &[],
            )));
        }
        parsed
    };

    let created_ok = DateTime::parse_from_rfc3339(&manifest.created)
        .map(|dt| dt.offset().local_minus_utc() == 0)
        .unwrap_or(false);
    if manifest.format != 1
        || manifest.reason != reason
        || manifest.replaykit_version.trim().is_empty()
        || !created_ok
        || manifest.files.len() != entries.len().saturating_sub(1)
    {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theObsConfigBackupListIsInvalid",
            &[],
        )));
    }
    let mut seen = HashSet::new();
    for omitted in &manifest.omitted {
        if !safe_entry(omitted) || !seen.insert(omitted.to_ascii_lowercase()) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theObsConfigBackupListHasABadSkippedFile",
                &[],
            )));
        }
    }
    for item in &manifest.files {
        let lower = item.path.to_ascii_lowercase();
        let Some((exact_name, idx, entry_size)) = entries.get(&lower).cloned() else {
            return Err(SetupError::plain(setup_locale::message(
                "setup.anObsConfigBackupEntryDoesNotMatchItsList",
                &[],
            )));
        };
        if !safe_entry(&item.path)
            || !seen.insert(lower)
            || item.size > FILE_LIMIT
            || !hash_re().is_match(&item.sha256)
            || item.path != exact_name
            || item.size != entry_size
        {
            return Err(SetupError::plain(setup_locale::message(
                "setup.anObsConfigBackupEntryDoesNotMatchItsList",
                &[],
            )));
        }
        let mut input = zip.by_index(idx)?;
        let checked = if let Some(stg) = staging {
            let mut out = stage_file(stg, &item.path)?;
            let c = hash_file(&item.path, &mut input, Some(&mut out), item.size)?;
            out.sync_all()?;
            c
        } else {
            hash_file(&item.path, &mut input, None, item.size)?
        };
        if !same_file(item, &checked) {
            return Err(setup_locale::error(
                "setup.anObsConfigBackupFileFailedItsCheck",
                &[("path", item.path.as_str())],
            ));
        }
    }
    Ok(manifest)
}

pub(super) fn stage_file(staging: &Path, relative: &str) -> Result<File, SetupError> {
    let path = staging.join(relative.replace('/', "\\"));
    if let Some(parent) = path.parent() {
        let _pinned = PinnedPath::new(parent, true)?;
    }
    Ok(open_stream(&path, WRITE_ACCESS, FILE_SHARE_MODE(0), 2, false)?.unwrap())
}

pub(super) struct RestoreChange {
    target: PathBuf,
    source: Option<ArchivedFile>,
    incoming: Option<File>,
    previous: Option<OwnedHandle>,
    moved_previous: bool,
    installed: bool,
}

pub(super) fn target_for(relative: &str) -> PathBuf {
    if relative.eq_ignore_ascii_case(&format!("prefs/{INSTALLER_PREFS}")) {
        return prefs::prefs_file();
    }
    if relative.eq_ignore_ascii_case(&format!("prefs/{CACHED_PREFS}")) {
        return prefs::setup_cache_prefs_file();
    }
    config::obs_config().join(relative.replace('/', "\\"))
}

pub fn rollback(
    snapshot: &mut Snapshot,
    error: &SetupError,
    mut log: Option<&mut dyn FnMut(&str)>,
) -> (SetupError, bool) {
    if let Some(ref mut l) = log {
        l(&format!(
            "restoring OBS config after setup failed: {}",
            error.english()
        ));
    }
    if let Err(rb_err) = restore(snapshot, reborrow(&mut log)) {
        if let Some(ref mut l) = log {
            l(&format!("OBS config rollback failed: {}", rb_err.english()));
        }
        let rb_shown = setup_locale::message("setup.restoreObsSettingsFailed", &[]);
        return (
            SetupError::plain(setup_locale::message(
                "setup.theUpdateFailedAndCouldNotRollBack",
                &[("error", error.shown.as_str()), ("rollbackError", rb_shown.as_str())],
            )),
            false,
        );
    }
    (
        SetupError::plain(setup_locale::message(
            "setup.theUpdateFailedAndObsSettingsWereRestored",
            &[("error", error.shown.as_str())],
        )),
        true,
    )
}

pub(super) fn restore(snapshot: &mut Snapshot, mut log: Option<&mut dyn FnMut(&str)>) -> Result<(), SetupError> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let staging = config::get()
        .replaykit_setup_cache
        .join(format!("config-restore-{id}"));
    let mut changes: Vec<RestoreChange> = Vec::new();
    let mut pinned_targets = PinnedPath::empty();
    let mut staging_identity: Option<FileIdentity> = None;

    let res: Result<(), SetupError> = (|| {
        {
            let pinned_staging = PinnedPath::new(&staging, true)?;
            staging_identity = Some(file_identity(pinned_staging.directory(&staging)?)?);
            let manifest = read_archive(&mut snapshot.file, &snapshot.reason, Some(&staging))?;
            let mut included: HashSet<String> = manifest
                .files
                .iter()
                .map(|f| f.path.to_ascii_lowercase())
                .collect();
            for om in &manifest.omitted {
                included.insert(om.to_ascii_lowercase());
            }
            for f in manifest.files {
                changes.push(RestoreChange {
                    target: target_for(&f.path),
                    source: Some(f),
                    incoming: None,
                    previous: None,
                    moved_previous: false,
                    installed: false,
                });
            }
            for (key, val) in config_files(config::obs_config(), None, false)? {
                if !included.contains(&key.to_ascii_lowercase()) {
                    changes.push(RestoreChange {
                        target: val,
                        source: None,
                        incoming: None,
                        previous: None,
                        moved_previous: false,
                        installed: false,
                    });
                }
            }
        }

        let mut targets = HashSet::new();
        changes.sort_by(|a, b| {
            a.target
                .to_string_lossy()
                .to_ascii_lowercase()
                .cmp(&b.target.to_string_lossy().to_ascii_lowercase())
        });
        for change in &mut changes {
            let full = win32::full_path_str(&change.target).to_ascii_lowercase();
            if !targets.insert(full) {
                let pstr = change.target.display().to_string();
                return Err(setup_locale::error(
                    "setup.twoObsConfigRestoresTargetOnePlace",
                    &[("path", pstr.as_str())],
                ));
            }
            if let Some(parent) = change.target.parent() {
                pinned_targets.pin(parent, change.source.is_some())?;
            }
            let Some(ref src) = change.source else {
                continue;
            };
            if let Some(mut cur) = open_stream(&change.target, READ_ACCESS, FILE_SHARE_READ, 1, true)?
                && cur.metadata()?.len() == src.size
                && same_file(src, &hash_file(&src.path, &mut cur, None, src.size)?)
            {
                continue;
            }
            let staged_file = staging.join(src.path.replace('/', "\\"));
            let mut input = open_stream(&staged_file, READ_ACCESS, FILE_SHARE_READ, 1, false)?.unwrap();
            let incoming_path = PathBuf::from(format!("{}.restore-{id}.tmp", change.target.display()));
            let mut incoming = open_stream(
                &incoming_path,
                WRITE_ACCESS | DELETE_ACCESS | WRITE_DAC,
                FILE_SHARE_MODE(0),
                2,
                false,
            )?
            .unwrap();
            if !same_file(src, &hash_file(&src.path, &mut input, Some(&mut incoming), src.size)?) {
                return Err(setup_locale::error(
                    "setup.aPreparedObsConfigFileFailedItsCheck",
                    &[("path", src.path.as_str())],
                ));
            }
            incoming.sync_all()?;
            change.incoming = Some(incoming);
        }

        let swap_res: Result<(), SetupError> = (|| {
            for change in &mut changes {
                if change.source.is_some() && change.incoming.is_none() {
                    continue;
                }
                change.previous = open_regular(
                    &change.target,
                    DELETE_ACCESS | WRITE_ATTRIBUTES | READ_CONTROL,
                    FILE_SHARE_MODE(0),
                    1,
                    true,
                )?;
                if let Some(ref prev) = change.previous {
                    if let Some(ref inc) = change.incoming {
                        copy_permissions(prev.raw(), file_raw_handle(inc))?;
                    }
                    let prev_dst = PathBuf::from(format!("{}.restore-{id}.previous", change.target.display()));
                    rename_file_handle(prev.raw(), &prev_dst)?;
                    change.moved_previous = true;
                }
                if let Some(ref inc) = change.incoming {
                    rename_file_handle(file_raw_handle(inc), &change.target)?;
                    change.installed = true;
                }
            }
            Ok(())
        })();

        if let Err(e) = swap_res {
            for change in changes.iter_mut().rev() {
                if change.installed
                    && let Some(inc) = change.incoming.take()
                {
                    let h = file_raw_handle(&inc);
                    if let Ok(attrs) = file_attributes_of(h) {
                        let _ = delete_file_handle(h, attrs);
                    }
                    drop(inc);
                }
                if change.moved_previous
                    && let Some(ref prev) = change.previous
                    && let Err(undo_err) = rename_file_handle(prev.raw(), &change.target)
                {
                    setup_log::line(&format!(
                        "could not undo OBS config rollback at {}: {}",
                        change.target.display(),
                        undo_err.english()
                    ));
                }
            }
            return Err(e);
        }

        for change in &changes {
            if change.moved_previous
                && let Some(ref prev) = change.previous
            {
                let prev_path = PathBuf::from(format!("{}.restore-{id}.previous", change.target.display()));
                discard(prev.raw(), &prev_path);
            }
        }
        if let Some(ref mut l) = log {
            let name = snapshot.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            l(&format!("restored OBS config from {name}"));
        }
        Ok(())
    })();

    for change in &mut changes {
        if let Some(inc) = change.incoming.take() {
            if !change.installed {
                let inc_path = PathBuf::from(format!("{}.restore-{id}.tmp", change.target.display()));
                discard(file_raw_handle(&inc), &inc_path);
            }
            drop(inc);
        }
        change.previous.take();
    }
    if let Some(expected) = staging_identity {
        delete_staging(&staging, expected);
    }
    res
}

pub(super) fn delete_staging(path: &Path, expected: FileIdentity) {
    let run = (|| -> Result<(), SetupError> {
        let Some(parent) = path.parent() else { return Ok(()) };
        let pinned = PinnedPath::new(parent, false)?;
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Some(directory) = open_child(
            pinned.directory(parent)?,
            name,
            DELETE_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            1,
            DIRECTORY_FILE,
            true,
            false,
        )?
        else {
            return Ok(());
        };
        require_plain(path, file_attributes_of(directory.raw())?)?;
        if file_identity(directory.raw())? != expected {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theObsConfigRestoreFolderWasReplaced",
                &[],
            )));
        }
        let mut bytes = 0u64;
        let kids: Vec<String> = children(path)?
            .into_iter()
            .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
            .collect();
        if delete_children(directory.raw(), path, &kids, setup_log::line, &mut bytes) {
            mark_for_deletion(directory.raw())?;
        }
        Ok(())
    })();
    if let Err(e) = run {
        setup_log::line(&format!(
            "could not remove OBS config rollback temporary path {}: {}",
            path.display(),
            e.english()
        ));
    }
}

pub(super) fn same_files(left: &Manifest, right: &Manifest) -> bool {
    let mut lo: Vec<String> = left.omitted.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut ro: Vec<String> = right.omitted.iter().map(|s| s.to_ascii_lowercase()).collect();
    lo.sort();
    ro.sort();
    if lo != ro || left.files.len() != right.files.len() {
        return false;
    }
    let mut lf = left.files.clone();
    let mut rf = right.files.clone();
    lf.sort_by_key(|a| a.path.to_ascii_lowercase());
    rf.sort_by_key(|a| a.path.to_ascii_lowercase());
    lf.iter().zip(rf.iter()).all(|(a, b)| same_file(a, b))
}

pub(super) fn same_file(left: &ArchivedFile, right: &ArchivedFile) -> bool {
    left.path == right.path
        && left.size == right.size
        && left.sha256.eq_ignore_ascii_case(&right.sha256)
}

