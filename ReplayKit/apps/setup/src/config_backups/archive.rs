// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::config;
use crate::error::SetupError;
use crate::installer;
use crate::obs_versions;
use crate::prefs;
use crate::setup_locale;
use crate::setup_log;
use crate::version_info;
use crate::win32;
use chrono::{DateTime, Timelike, Utc};
use replaykit_shared::state_layout;
use replaykit_shared::values::{REPLAYKIT_FOLDER_NAME, STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE,
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileAttributesW,
};
use windows::core::PCWSTR;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;
use super::cleanup::*;
use super::restore::*;
use super::win32_fs::*;

pub(super) fn capture(reason: &str, mut log: Option<&mut dyn FnMut(&str)>) -> Result<Snapshot, SetupError> {
    let dir = folder();
    let _pinned = PinnedPath::new(&dir, true)?;
    remove_partials(false)?;
    let existing = archives()?;
    let now = Utc::now();
    let mut stamp = now;
    if let Some(first) = existing.first()
        && let Some(fname) = first.file_name().and_then(|s| s.to_str())
        && let Some((st, _, _)) = archive_name_matches(fname)
        && let Some(newest) = try_stamp(&st)
    {
        let now_sec = now.with_nanosecond(0).unwrap_or(now);
        if newest >= now_sec {
            stamp = newest + chrono::Duration::seconds(1);
        }
    }
    let path = dir.join(format!("{}-{reason}.zip", stamp.format(STAMP_FMT)));
    let compare = existing.first().map(PathBuf::as_path);
    let saved = save(
        &path,
        reason,
        now,
        config::obs_config(),
        None,
        compare,
        reborrow(&mut log),
    )?;
    if saved.path == path {
        prune(log);
    }
    Ok(saved)
}

pub(super) fn reborrow<'a>(log: &'a mut Option<&mut dyn FnMut(&str)>) -> Option<&'a mut dyn FnMut(&str)> {
    match log {
        Some(f) => Some(&mut **f),
        None => None,
    }
}

pub(super) fn save(
    path: &Path,
    reason: &str,
    created: DateTime<Utc>,
    root: &Path,
    legacy: Option<&Path>,
    compare: Option<&Path>,
    mut log: Option<&mut dyn FnMut(&str)>,
) -> Result<Snapshot, SetupError> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let Some((_, _, parsed_reason)) = archive_name_matches(fname) else {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigBackupNameIsInvalid",
            &[],
        )));
    };
    if parsed_reason != reason {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigBackupNameIsInvalid",
            &[],
        )));
    }

    let partial = PathBuf::from(format!("{}{PARTIAL_SUFFIX}", path.display()));
    let mut manifest = Manifest {
        format: 1,
        created: created.to_rfc3339(),
        reason: reason.to_string(),
        replaykit_version: version_info::version().to_string(),
        obs_version: obs_versions::installed_version().map(|v| v.to_string()),
        files: Vec::new(),
        omitted: Vec::new(),
    };
    let mut sources = config_files(root, legacy, true)?;
    sources.sort_by_key(|a| a.0.to_ascii_lowercase());

    if let Some(cmp_path) = compare {
        capture_files(&mut manifest, &sources, None)?;
        if let Some(dup) = open_matching_backup(&manifest, cmp_path) {
            log_omissions(&manifest, reborrow(&mut log));
            if let Some(ref mut l) = log {
                let name = cmp_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                l(&format!("OBS config already backed up in {name}"));
            }
            return Ok(dup);
        }
        manifest.files.clear();
        manifest.omitted.clear();
    }

    let mut output = open_stream(
        &partial,
        READ_ACCESS | WRITE_ACCESS | DELETE_ACCESS,
        FILE_SHARE_MODE(0),
        2, // CreateNew
        false,
    )?
    .unwrap();
    let res: Result<(), SetupError> = (|| {
        {
            let mut zip = ZipWriter::new(&mut output);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            capture_files(&mut manifest, &sources, Some((&mut zip, opts)))?;
            log_omissions(&manifest, reborrow(&mut log));
            zip.start_file(MANIFEST_NAME, opts)?;
            let mjson = serde_json::to_string(&manifest)?;
            zip.write_all(mjson.as_bytes())?;
            zip.finish()?;
        }
        output.sync_all()?;
        let verified = read_archive(&mut output, reason, None)?;
        if !same_files(&manifest, &verified) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theObsConfigBackupChangedWhileChecked",
                &[],
            )));
        }
        rename_file_handle(file_raw_handle(&output), path)?;
        Ok(())
    })();
    if let Err(e) = res {
        discard(file_raw_handle(&output), &partial);
        return Err(e);
    }
    if let Some(ref mut l) = log {
        l(&format!("verified OBS config backup {fname}"));
    }
    Ok(Snapshot {
        path: path.to_path_buf(),
        reason: reason.to_string(),
        file: output,
    })
}

pub(super) fn capture_files(
    manifest: &mut Manifest,
    sources: &[(String, PathBuf)],
    mut zip: Option<(&mut ZipWriter<&mut File>, SimpleFileOptions)>,
) -> Result<(), SetupError> {
    for (rel, full) in sources {
        let mut input = open_source(full)?;
        let len = input.metadata()?.len();
        if len > FILE_LIMIT {
            manifest.omitted.push(rel.clone());
            continue;
        }
        let info = if let Some((ref mut zw, opts)) = zip {
            zw.start_file(rel, opts)?;
            hash_file(rel, &mut input, Some(zw), FILE_LIMIT)?
        } else {
            hash_file(rel, &mut input, None, FILE_LIMIT)?
        };
        manifest.files.push(info);
    }
    Ok(())
}

pub(super) fn log_omissions(manifest: &Manifest, mut log: Option<&mut dyn FnMut(&str)>) {
    for p in &manifest.omitted {
        if let Some(ref mut l) = log {
            l(&format!(
                "OBS config backup excludes a file over {} MB: {p}",
                FILE_LIMIT / (1024 * 1024)
            ));
        }
    }
}

pub(super) fn open_matching_backup(manifest: &Manifest, path: &Path) -> Option<Snapshot> {
    let fname = path.file_name()?.to_str()?;
    let (_, _, reason) = archive_name_matches(fname)?;
    let res: Result<Option<Snapshot>, SetupError> = (|| {
        let mut stream = open_stream(path, READ_ACCESS, FILE_SHARE_READ, 1, false)?.unwrap();
        let existing = read_archive(&mut stream, &reason, None)?;
        if !same_files(manifest, &existing) {
            return Ok(None);
        }
        Ok(Some(Snapshot {
            path: path.to_path_buf(),
            reason,
            file: stream,
        }))
    })();
    match res {
        Ok(s) => s,
        Err(e) => {
            setup_log::line(&format!(
                "could not reuse OBS config backup {fname}: {}",
                e.english()
            ));
            None
        }
    }
}

pub(super) fn config_files(
    root: &Path,
    legacy: Option<&Path>,
    include_old_state: bool,
) -> Result<Vec<(String, PathBuf)>, SetupError> {
    let mut out = Vec::new();
    for &name in ROOT_FILES {
        if let Some(f) = existing_file(name, &root.join(name))? {
            out.push(f);
        }
    }
    let mut all_trees = trees();
    all_trees.push(SCENES.into());
    for rel in all_trees {
        let dir = root.join(rel.replace('/', "\\"));
        let Some(attrs) = plain_path(&dir)? else {
            continue;
        };
        if !is_directory(attrs) {
            return Err(setup_locale::error(
                "setup.anObsConfigPathShouldBeAFolder",
                &[("path", rel.as_str())],
            ));
        }
        folder_files(&dir, &rel, &mut out)?;
    }

    if include_old_state {
        // capture older state under its current name so rollback preserves data moved by the installer
        let rk_root = root.join(REPLAYKIT_FOLDER_NAME);
        let st_rel = state_rel();
        for name in state_layout::files() {
            let relative = format!("{st_rel}/{name}");
            if !in_scope(&relative) {
                continue;
            }
            let targets = state_layout::all_paths(&rk_root, name);
            if file_attributes(&targets[0]).is_some() {
                continue;
            }
            let mut candidates: Vec<PathBuf> = targets.into_iter().skip(1).collect();
            if let Some(legacy_streamable) = installer::legacy_streamable_state_path(root, name) {
                candidates.push(legacy_streamable);
            }
            for cand in candidates {
                if let Some(f) = existing_file(&relative, &cand)? {
                    out.push(f);
                    break;
                }
            }
        }
    }

    let prefs_p = match legacy {
        None => prefs::prefs_file(),
        Some(l) => l.join(INSTALLER_PREFS),
    };
    let cached_p = match legacy {
        None => prefs::setup_cache_prefs_file(),
        Some(l) => l.join(CACHED_PREFS),
    };
    if !win32::eq_path(&prefs_p, &cached_p)
        && let Some(f) = existing_file(&format!("prefs/{INSTALLER_PREFS}"), &prefs_p)?
    {
        out.push(f);
    }
    if let Some(f) = existing_file(&format!("prefs/{CACHED_PREFS}"), &cached_p)? {
        out.push(f);
    }
    Ok(out)
}

pub(super) fn existing_file(relative: &str, path: &Path) -> Result<Option<(String, PathBuf)>, SetupError> {
    let Some(attrs) = plain_path(path)? else {
        return Ok(None);
    };
    if is_directory(attrs) {
        return Err(setup_locale::error(
            "setup.anObsConfigPathShouldBeAFile",
            &[("path", relative)],
        ));
    }
    Ok(Some((relative.to_string(), path.to_path_buf())))
}

pub(super) fn folder_files(
    directory: &Path,
    relative: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), SetupError> {
    let _pinned = PinnedPath::new(directory, false)?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = format!("{relative}/{name}");
        let attrs = file_attributes(&path).ok_or_else(io::Error::last_os_error)?;
        if is_directory(attrs) {
            if relative.eq_ignore_ascii_case(SCENES) || is_cache(&name) {
                continue;
            }
            require_plain(&path, attrs)?;
            folder_files(&path, &child, out)?;
        } else if in_scope(&child) {
            require_plain(&path, attrs)?;
            out.push((child, path));
        }
    }
    Ok(())
}

pub(super) fn is_directory(attrs: u32) -> bool {
    (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

pub(super) fn is_cache(name: &str) -> bool {
    name.eq_ignore_ascii_case("cache") || name.eq_ignore_ascii_case("caches")
}

pub(super) fn under(path: &str, directory: &str) -> bool {
    let pref = format!("{directory}/");
    path.len() >= pref.len() && path[..pref.len()].eq_ignore_ascii_case(&pref)
}

pub(super) fn in_scope(path: &str) -> bool {
    if ROOT_FILES.iter().any(|f| f.eq_ignore_ascii_case(path))
        || path.eq_ignore_ascii_case(&format!("prefs/{INSTALLER_PREFS}"))
        || path.eq_ignore_ascii_case(&format!("prefs/{CACHED_PREFS}"))
    {
        return true;
    }
    if under(path, SCENES) {
        return path.to_ascii_lowercase().ends_with(".json") && path.rfind('/') == Some(SCENES.len());
    }
    let st = state_rel();
    if !trees().iter().any(|r| under(path, r))
        || path.eq_ignore_ascii_case(&format!("{st}/{STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE}"))
    {
        return false;
    }
    if !under(path, &st) && path.to_ascii_lowercase().ends_with(".bak") {
        return false;
    }
    let parts: Vec<&str> = path.split('/').collect();
    !parts[..parts.len().saturating_sub(1)].iter().any(|p| is_cache(p))
}

pub(super) fn file_attributes(path: &Path) -> Option<u32> {
    let w = win32::wide_path(path);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if attrs == u32::MAX {
        None
    } else {
        Some(attrs)
    }
}

pub(super) fn require_plain(path: &Path, attrs: u32) -> Result<(), SetupError> {
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        let pstr = path.display().to_string();
        return Err(setup_locale::error(
            "setup.obsConfigBackupsCannotFollowALink",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(())
}

pub(super) fn plain_path(path: &Path) -> Result<Option<u32>, SetupError> {
    let full = win32::full_path(path);
    let leaf = file_attributes(&full);
    let mut cur: Option<&Path> = Some(&full);
    while let Some(c) = cur {
        let attrs = if win32::eq_path(c, &full) {
            leaf
        } else {
            file_attributes(c)
        };
        if let Some(a) = attrs {
            require_plain(c, a)?;
        }
        cur = c.parent();
    }
    Ok(leaf)
}

pub(super) fn open_source(path: &Path) -> Result<File, SetupError> {
    Ok(open_stream(
        path,
        READ_ACCESS,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        1,
        false,
    )?
    .unwrap())
}

pub(super) fn hash_file(
    path: &str,
    input: &mut dyn Read,
    mut output: Option<&mut dyn Write>,
    limit: u64,
) -> Result<ArchivedFile, SetupError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut length = 0u64;
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        length += n as u64;
        if length > limit {
            return Err(setup_locale::error(
                "setup.anObsConfigBackupEntryIsTooLarge",
                &[("path", path)],
            ));
        }
        hasher.update(&buf[..n]);
        if let Some(ref mut out) = output {
            out.write_all(&buf[..n])?;
        }
    }
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02X}")).collect();
    Ok(ArchivedFile {
        path: path.to_string(),
        size: length,
        sha256: hex,
    })
}

pub(super) fn safe_entry(path: &str) -> bool {
    if path.is_empty() || Path::new(path).is_absolute() || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    for part in path.split('/') {
        if part.is_empty()
            || part.ends_with('.')
            || part.ends_with(' ')
            || !win32::is_valid_filename_segment(part)
            || device_name_re().is_match(part)
        {
            return false;
        }
    }
    in_scope(path)
}

