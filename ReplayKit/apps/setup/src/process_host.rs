// installs and restores the versioned OBS process host (replaykit-host\obs64.exe + patched obs-browser.dll + obs-browser-role.dll) with full SHA-256 verification and atomic rollback
use crate::config;
use crate::error::SetupError;
use crate::obs_versions;
use crate::setup_locale;
use crate::win32;
use replaykit_shared::state_layout;
use replaykit_shared::values::{OBS_EXIT_ROLE_HOST_FOLDER, STATE_LAYOUT_ROLE_HOST_STOPPED_FILE};
use replaykit_shared::windows_env;
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

const MANIFEST_NAME: &str = "manifest.json";
const PENDING_MANIFEST_NAME: &str = "manifest.pending.json";

fn root() -> &'static Path {
    config::programfiles_obs_dir()
}

// the role host obs64.exe, relative to the obs folder as the manifest lists it
fn launcher_rel() -> String {
    format!("bin/64bit/{OBS_EXIT_ROLE_HOST_FOLDER}/obs64.exe")
}

fn backup_root() -> Result<PathBuf, SetupError> {
    path_at(root(), "bin/64bit/replaykit-host-backup")
}

fn path_at(base: &Path, relative: &str) -> Result<PathBuf, SetupError> {
    let full_root = win32::full_path(base);
    let path = win32::full_path(&full_root.join(relative));
    if !win32::starts_with_dir(&path, &full_root) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.aProcessHostPathEscapesIts",
            &[],
        )));
    }
    let mut cur: Option<&Path> = Some(&path);
    while let Some(c) = cur {
        if c.exists() && win32::is_reparse_point(c) {
            let pstr = c.display().to_string();
            return Err(setup_locale::error(
                "setup.processHostFilesCannotUseALink",
                &[("path", pstr.as_str())],
            ));
        }
        cur = c.parent();
    }
    Ok(path)
}

fn hash_file(path: &Path) -> Result<String, SetupError> {
    Ok(windows_env::sha256_file_hex(path)?.to_ascii_uppercase())
}

fn current_version() -> Result<String, SetupError> {
    obs_versions::installed_version()
        .map(|v| v.to_string())
        .ok_or_else(|| SetupError::plain(setup_locale::message("setup.obsStudioIsMissing", &[])))
}

fn valid_hash(h: Option<&str>) -> bool {
    let Some(s) = h else { return false };
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'))
}

fn read_manifest(folder: &Path, version: &str, name: &str) -> Result<Map<String, Value>, SetupError> {
    let p = path_at(folder, name)?;
    let raw = fs::read_to_string(&p)?;
    let val: Value = serde_json::from_str(&raw)?;
    let Some(manifest) = val.as_object().cloned() else {
        return Err(setup_locale::error(
            "setup.theProcessHostListDoesNotMatchObs",
            &[("version", version)],
        ));
    };
    let line = obs_versions::lines()?
        .iter()
        .find(|item| item.tested.to_string() == version)
        .ok_or_else(|| setup_locale::error("setup.noProcessHostForObs", &[("version", version)]))?;
    let browser = if line.modern_plugins {
        "core/obs-browser/"
    } else {
        "obs-plugins/64bit/"
    };
    let expected_paths = [
        launcher_rel(),
        format!("{browser}obs-browser.dll"),
        format!("{browser}obs-browser-role.dll"),
    ];
    let files = manifest.get("Files").and_then(Value::as_array);
    if manifest.get("ObsVersion").and_then(Value::as_str) != Some(version)
        || files.map(|a| a.len()) != Some(expected_paths.len())
    {
        return Err(setup_locale::error(
            "setup.theProcessHostListDoesNotMatchObs",
            &[("version", version)],
        ));
    }
    let files = files.unwrap();
    for path in &expected_paths {
        let matches: Vec<&Map<String, Value>> = files
            .iter()
            .filter_map(Value::as_object)
            .filter(|item| item.get("Path").and_then(Value::as_str) == Some(path.as_str()))
            .collect();
        if matches.len() != 1 || !valid_hash(matches[0].get("Sha256").and_then(Value::as_str)) {
            return Err(setup_locale::error(
                "setup.theProcessHostListHasABadFile",
                &[("path", path.as_str())],
            ));
        }
        let is_original = path.ends_with("/obs-browser.dll");
        let orig_val = matches[0].get("OriginalSha256");
        let orig_ok = if is_original {
            valid_hash(orig_val.and_then(Value::as_str))
        } else {
            orig_val.is_none() || orig_val == Some(&Value::Null)
        };
        if !orig_ok {
            return Err(setup_locale::error(
                "setup.theProcessHostListHasABadOriginal",
                &[("path", path.as_str())],
            ));
        }
    }
    Ok(manifest)
}

fn entry_for<'a>(manifest: Option<&'a Map<String, Value>>, path: &str) -> Option<&'a Map<String, Value>> {
    manifest?
        .get("Files")?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .find(|f| f.get("Path").and_then(Value::as_str) == Some(path))
}

fn bundle() -> Result<(PathBuf, Map<String, Value>), SetupError> {
    let version = current_version()?;
    let assets = config::assets_dir()?;
    let folder = path_at(&assets, &format!("process-host-roles/{version}"))?;
    let manifest = read_manifest(&folder, &version, MANIFEST_NAME)?;
    if let Some(files) = manifest.get("Files").and_then(Value::as_array) {
        for f in files {
            let p = f.get("Path").and_then(Value::as_str).unwrap_or("");
            let expected = f.get("Sha256").and_then(Value::as_str).unwrap_or("");
            if hash_file(&path_at(&folder, p)?)? != expected {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.aBundledProcessHostFileFailed",
                    &[],
                )));
            }
        }
    }
    Ok((folder, manifest))
}

// the patched browser saves a stop of the role host and then runs the pages without it, so running the setup window is how the host gets tried again
pub fn forget_stopped(mut log: Option<&mut dyn FnMut(&str)>) {
    let path = state_layout::folder_path(config::replaykit_config()).join(STATE_LAYOUT_ROLE_HOST_STOPPED_FILE);
    if !path.is_file() {
        return;
    }
    if fs::remove_file(&path).is_ok()
        && let Some(ref mut l) = log
    {
        l("cleared the saved stop of the OBS role host, OBS tries the host again on its next start");
    }
}

fn require_closed() -> Result<(), SetupError> {
    for proc in win32::list_processes_by_names(&["obs64.exe", "obs-browser-page.exe"]) {
        if let Some(ref img) = proc.image_path
            && win32::starts_with_dir(img, root())
        {
            return Err(SetupError::plain(setup_locale::message(
                "setup.closeObsAndItsBrowserAnd",
                &[],
            )));
        }
    }
    Ok(())
}

fn copy_verified(source: &Path, target: &Path, expected: &str) -> Result<(), SetupError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        target.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res: Result<(), SetupError> = (|| {
        fs::copy(source, &temporary)?;
        if hash_file(&temporary)? != expected {
            return Err(SetupError::plain(setup_locale::message(
                "setup.processHostCopyVerificationFailed",
                &[],
            )));
        }
        win32::move_file_replace(&temporary, target)?;
        Ok(())
    })();
    if temporary.exists() {
        let _ = fs::remove_file(&temporary);
    }
    res
}

fn save_manifest(path: &Path, manifest: &Map<String, Value>) -> Result<(), SetupError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        path.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res: Result<(), SetupError> = (|| {
        let bytes = serde_json::to_string_pretty(&Value::Object(manifest.clone()))?;
        let mut f = File::create_new(&temporary)?;
        f.write_all(bytes.as_bytes())?;
        f.sync_all()?;
        drop(f);
        win32::move_file_replace(&temporary, path)?;
        Ok(())
    })();
    if temporary.exists() {
        let _ = fs::remove_file(&temporary);
    }
    res
}

pub fn install(
    mut log: Option<&mut dyn FnMut(&str)>,
    mut before_change: Option<&mut dyn FnMut()>,
) -> Result<(), SetupError> {
    let (bundle_folder, manifest) = bundle()?;
    let version = manifest
        .get("ObsVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let backup = path_at(&backup_root()?, &version)?;
    let record = path_at(&backup, MANIFEST_NAME)?;
    let pending = path_at(&backup, PENDING_MANIFEST_NAME)?;
    let previous = if record.is_file() {
        Some(read_manifest(&backup, &version, MANIFEST_NAME)?)
    } else {
        None
    };
    let interrupted = if pending.is_file() {
        Some(read_manifest(&backup, &version, PENDING_MANIFEST_NAME)?)
    } else {
        None
    };
    require_closed()?;
    let files: Vec<Map<String, Value>> = manifest
        .get("Files")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();

    for file in &files {
        let relative = file.get("Path").and_then(Value::as_str).unwrap_or("");
        let Some(original) = file.get("OriginalSha256").and_then(Value::as_str) else {
            continue;
        };
        let target = path_at(root(), relative)?;
        let current = hash_file(&target)?;
        let saved = path_at(&backup, relative)?;
        let file_sha = file.get("Sha256").and_then(Value::as_str).unwrap_or("");
        let inter_sha = entry_for(interrupted.as_ref(), relative)
            .and_then(|e| e.get("Sha256"))
            .and_then(Value::as_str);

        if let Some(ref prev) = previous {
            let old = entry_for(Some(prev), relative).ok_or_else(|| {
                SetupError::plain(setup_locale::message(
                    "setup.theOriginalObsBackupFailedVerification",
                    &[],
                ))
            })?;
            let old_orig = old.get("OriginalSha256").and_then(Value::as_str).unwrap_or("");
            let old_sha = old.get("Sha256").and_then(Value::as_str).unwrap_or("");
            if old_orig != original || !saved.is_file() || hash_file(&saved)? != original {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theOriginalObsBackupFailedVerification",
                    &[],
                )));
            }
            if current != original
                && current != old_sha
                && Some(current.as_str()) != inter_sha
                && current != file_sha
            {
                let pstr = target.display().to_string();
                return Err(setup_locale::error(
                    "setup.anObsHostFileChangedOutsideReplaykit",
                    &[("path", pstr.as_str())],
                ));
            }
        } else if current == original {
            copy_verified(&target, &saved, original)?;
        } else if (current != file_sha && Some(current.as_str()) != inter_sha)
            || !saved.is_file()
            || hash_file(&saved)? != original
        {
            return Err(setup_locale::error(
                "setup.originalObsFilesRequired",
                &[("version", version.as_str())],
            ));
        }
    }

    let mut needed = Vec::new();
    for file in &files {
        let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
        let sha = file.get("Sha256").and_then(Value::as_str).unwrap_or("");
        let target = path_at(root(), rel)?;
        if !target.is_file() || hash_file(&target)? != sha {
            needed.push(file.clone());
        }
    }
    if needed.is_empty() {
        if previous.as_ref() != Some(&manifest) {
            save_manifest(&record, &manifest)?;
        }
        let _ = fs::remove_file(&pending);
        if let Some(ref mut l) = log {
            l(&format!("shared OBS {version} process host already current"));
        }
        return Ok(());
    }
    if let Some(ref mut cb) = before_change {
        cb();
    }
    if let Some(ref inter) = interrupted {
        if inter != &manifest {
            return Err(SetupError::plain(setup_locale::message(
                "setup.finishTheInterruptedProcessHostUpdate",
                &[],
            )));
        }
    } else {
        save_manifest(&pending, &manifest)?;
    }

    change_files(
        &needed,
        |file| {
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let sha = file.get("Sha256").and_then(Value::as_str).unwrap_or("");
            copy_verified(&path_at(&bundle_folder, rel)?, &path_at(root(), rel)?, sha)
        },
        || save_manifest(&record, &manifest),
    )?;
    let _ = fs::remove_file(&pending);
    if let Some(ref mut l) = log {
        l(&format!("installed the shared OBS {version} process host"));
    }
    Ok(())
}

fn change_files(
    files: &[Map<String, Value>],
    mut action: impl FnMut(&Map<String, Value>) -> Result<(), SetupError>,
    commit: impl FnOnce() -> Result<(), SetupError>,
) -> Result<(), SetupError> {
    let staging = path_at(&backup_root()?, &format!("update-{}", uuid::Uuid::new_v4().simple()))?;
    fs::create_dir_all(&staging)?;
    let mut snapshots: Vec<(PathBuf, PathBuf, Option<String>)> = Vec::new();
    let mut changed: Vec<(PathBuf, PathBuf, Option<String>)> = Vec::new();

    let res: Result<(), SetupError> = (|| {
        for file in files {
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let target = path_at(root(), rel)?;
            let saved = path_at(&staging, rel)?;
            let hash = if target.is_file() {
                Some(hash_file(&target)?)
            } else {
                None
            };
            if let Some(ref h) = hash {
                copy_verified(&target, &saved, h)?;
            }
            snapshots.push((target, saved, hash));
        }
        // install the browser last so it always points at complete components
        let mut ordered: Vec<&Map<String, Value>> = files.iter().collect();
        ordered.sort_by_key(|item| {
            item.get("Path")
                .and_then(Value::as_str)
                .is_some_and(|p| p.ends_with("/obs-browser.dll"))
        });
        for file in ordered {
            action(file)?;
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let target = path_at(root(), rel)?;
            if let Some(snap) = snapshots.iter().find(|s| s.0 == target).cloned() {
                changed.push(snap);
            }
        }
        commit()
    })();

    if let Err(failure) = res {
        let mut rollback_failed = false;
        for (target, saved, hash) in changed.into_iter().rev() {
            let rb = match hash {
                Some(h) => copy_verified(&saved, &target, &h),
                None => {
                    if target.is_file() {
                        fs::remove_file(&target).map_err(SetupError::from)
                    } else {
                        Ok(())
                    }
                }
            };
            if rb.is_err() {
                rollback_failed = true;
            }
        }
        if rollback_failed {
            let pstr = staging.display().to_string();
            let t = setup_locale::pair(
                "setup.theProcessHostUpdateAndRollbackFailed",
                &[("path", pstr.as_str())],
            );
            return Err(SetupError::aggregate(t.shown, t.english));
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(failure);
    }
    let _ = fs::remove_dir_all(&staging);
    Ok(())
}

pub fn restore(mut log: Option<&mut dyn FnMut(&str)>) -> Result<bool, SetupError> {
    if !path_at(root(), "bin/64bit/obs64.exe")?.is_file() {
        return Ok(true);
    }
    let version = current_version()?;
    let backup = path_at(&backup_root()?, &version)?;
    let record = path_at(&backup, MANIFEST_NAME)?;
    let pending = path_at(&backup, PENDING_MANIFEST_NAME)?;
    let interrupted = if pending.is_file() {
        Some(read_manifest(&backup, &version, PENDING_MANIFEST_NAME)?)
    } else {
        None
    };
    let manifest = if record.is_file() {
        read_manifest(&backup, &version, MANIFEST_NAME)?
    } else if let Some(ref inter) = interrupted {
        inter.clone()
    } else {
        let launcher = path_at(root(), &launcher_rel())?;
        if !launcher.is_file() {
            return Ok(true);
        }
        if !obs_versions::lines()?
            .iter()
            .any(|line| line.tested.to_string() == version)
        {
            return remove_stale(&version, log);
        }
        let m = bundle()?.1;
        let browser_path = m
            .get("Files")
            .and_then(Value::as_array)
            .and_then(|a| {
                a.iter()
                    .filter_map(Value::as_object)
                    .find(|f| f.get("OriginalSha256").and_then(Value::as_str).is_some())
            })
            .and_then(|f| f.get("Path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let saved_browser = path_at(&backup, browser_path)?;
        if !saved_browser.is_file() {
            return remove_stale(&version, log);
        }
        m
    };

    require_closed()?;
    let files: Vec<Map<String, Value>> = manifest
        .get("Files")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
        .unwrap_or_default();
    for file in &files {
        let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
        let orig = file.get("OriginalSha256").and_then(Value::as_str);
        let sha = file.get("Sha256").and_then(Value::as_str);
        let target = path_at(root(), rel)?;
        let current = if target.is_file() {
            Some(hash_file(&target)?)
        } else {
            None
        };
        // antivirus can remove the role host files, and gone is what restoring makes of them anyway
        if current.is_none() && orig.is_none() {
            continue;
        }
        let inter_sha = entry_for(interrupted.as_ref(), rel)
            .and_then(|e| e.get("Sha256"))
            .and_then(Value::as_str);
        if current.as_deref() != sha && current.as_deref() != orig && current.as_deref() != inter_sha {
            let pstr = target.display().to_string();
            return Err(setup_locale::error(
                "setup.anObsHostFileChangedOutsideReplaykit",
                &[("path", pstr.as_str())],
            ));
        }
        if let Some(o) = orig {
            let saved = path_at(&backup, rel)?;
            if !saved.is_file() || hash_file(&saved)? != o {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theOriginalObsBackupFailedVerification",
                    &[],
                )));
            }
        }
    }

    change_files(
        &files,
        |file| {
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let target = path_at(root(), rel)?;
            if let Some(orig) = file.get("OriginalSha256").and_then(Value::as_str) {
                copy_verified(&path_at(&backup, rel)?, &target, orig)?;
            } else if target.is_file() {
                fs::remove_file(&target)?;
            }
            Ok(())
        },
        || {
            if record.is_file() {
                fs::remove_file(&record)?;
            }
            Ok(())
        },
    )?;
    let _ = fs::remove_file(&pending);
    for file in &files {
        if file.get("OriginalSha256").and_then(Value::as_str).is_some() {
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let _ = fs::remove_file(path_at(&backup, rel)?);
        }
    }
    if let Some(ref mut l) = log {
        l(&format!("restored the original OBS {version} browser"));
    }
    Ok(true)
}

fn remove_stale(version: &str, mut log: Option<&mut dyn FnMut(&str)>) -> Result<bool, SetupError> {
    require_closed()?;
    let launcher = path_at(root(), &launcher_rel())?;
    let launcher_hash = hash_file(&launcher)?;
    for line in obs_versions::lines()? {
        let older = line.tested.to_string();
        if older == version {
            continue;
        }
        let folder = path_at(&backup_root()?, &older)?;
        let record = path_at(&folder, MANIFEST_NAME)?;
        if !record.is_file() {
            continue;
        }
        let manifest = read_manifest(&folder, &older, MANIFEST_NAME)?;
        let files: Vec<Map<String, Value>> = manifest
            .get("Files")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();
        let lrel = launcher_rel();
        let matches_launcher = files
            .iter()
            .find(|f| f.get("Path").and_then(Value::as_str) == Some(lrel.as_str()))
            .and_then(|f| f.get("Sha256"))
            .and_then(Value::as_str)
            == Some(launcher_hash.as_str());
        if !matches_launcher {
            continue;
        }
        for file in &files {
            let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
            let target = path_at(root(), rel)?;
            let hash = if target.is_file() {
                Some(hash_file(&target)?)
            } else {
                None
            };
            if file.get("OriginalSha256").and_then(Value::as_str).is_some()
                && hash.as_deref() == file.get("Sha256").and_then(Value::as_str)
            {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theCurrentObsBrowserIsNot",
                    &[],
                )));
            }
        }
        change_files(
            &files,
            |file| {
                let rel = file.get("Path").and_then(Value::as_str).unwrap_or("");
                let target = path_at(root(), rel)?;
                if file.get("OriginalSha256").and_then(Value::as_str).is_none()
                    && target.is_file()
                    && Some(hash_file(&target)?.as_str()) == file.get("Sha256").and_then(Value::as_str)
                {
                    fs::remove_file(&target)?;
                }
                Ok(())
            },
            || {
                if record.is_file() {
                    fs::remove_file(&record)?;
                }
                Ok(())
            },
        )?;
        if let Some(ref mut l) = log {
            l(&format!(
                "removed verified OBS {older} process roles; the current OBS {version} browser was preserved"
            ));
        }
        return Ok(true);
    }
    Err(SetupError::plain(setup_locale::message(
        "setup.theProcessRoleBackupIsMissing",
        &[],
    )))
}
