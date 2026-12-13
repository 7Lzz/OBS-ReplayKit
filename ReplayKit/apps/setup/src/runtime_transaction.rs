// transactional staging, backup, journal, and recovery for replacing ReplayKit runtime files
use crate::config;
use crate::error::SetupError;
use crate::installer;
use crate::setup_locale;
use crate::win32;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub struct RuntimeTransaction {
    runtime: PathBuf,
    work: PathBuf,
    _gate: File,
}

impl RuntimeTransaction {
    pub fn open() -> Result<Self, SetupError> {
        let program_files = std::env::var("ProgramFiles").unwrap_or_default();
        let pf_path = PathBuf::from(&program_files);
        if program_files.is_empty() || !pf_path.is_absolute() {
            return Err(SetupError::plain(setup_locale::message(
                "setup.windowsProgramFilesWasNotFound",
                &[],
            )));
        }
        let runtime = win32::full_path(config::replaykit_config());
        let mut h = Sha256::new();
        h.update(runtime.to_string_lossy().to_uppercase().as_bytes());
        let key: String = h.finalize().iter().map(|b| format!("{b:02X}")).collect();
        let dir = path_at(&pf_path, &format!("OBS ReplayKit Recovery\\{key}"))?;
        Self::new(runtime, dir)
    }

    pub fn new(runtime: PathBuf, directory: PathBuf) -> Result<Self, SetupError> {
        fs::create_dir_all(&directory)?;
        let work = path_at(&directory, "runtime")?;
        let lock_path = path_at(&directory, "install.lock")?;
        let gate = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lock_path)?;
        Ok(Self {
            runtime,
            work,
            _gate: gate,
        })
    }

    pub fn target(&self, relative: &str) -> Result<PathBuf, SetupError> {
        path_at(&self.runtime, relative)
    }

    pub fn stage(&self, relative: &str) -> Result<PathBuf, SetupError> {
        path_at(&self.work, &format!("stage\\{relative}"))
    }

    fn backup(&self, relative: &str) -> Result<PathBuf, SetupError> {
        path_at(&self.work, &format!("backup\\{relative}"))
    }

    fn journal(&self) -> Result<PathBuf, SetupError> {
        path_at(&self.work, "changes.json")
    }

    pub fn pending(&self) -> bool {
        self.journal().map(|p| p.is_file()).unwrap_or(false)
    }

    pub fn prepare(&self, paths: &[String]) -> Result<(), SetupError> {
        let mut entries = Vec::new();
        for relative in paths {
            let target = self.target(relative)?;
            let existed = target.is_file();
            if existed {
                let backup = self.backup(relative)?;
                if let Some(parent) = backup.parent() {
                    fs::create_dir_all(parent)?;
                }
                let target_len = fs::metadata(&target)?.len();
                let copied = installer::copy_buffered(&target, &backup)?;
                if copied != target_len
                    || fs::metadata(&backup).map(|m| m.len()).ok() != Some(target_len)
                {
                    let pstr = backup.display().to_string();
                    return Err(setup_locale::error(
                        "setup.aCopiedFileDoesNotMatchItsSource",
                        &[("path", pstr.as_str())],
                    ));
                }
                installer::flush_file(&backup)?;
            }
            entries.push(json!({ "path": relative, "existed": existed }));
        }
        let pending_path = path_at(&self.work, "preparing.json")?;
        fs::write(&pending_path, Value::Array(entries).to_string())?;
        installer::flush_file(&pending_path)?;
        fs::rename(&pending_path, self.journal()?)?;
        Ok(())
    }

    pub fn recover(&self, mut log: Option<&mut dyn FnMut(&str)>) -> Result<(), SetupError> {
        if !self.work.is_dir() {
            return Ok(());
        }
        if self.pending() {
            let journal = self.journal()?;
            let raw = fs::read_to_string(&journal)?;
            let entries: Vec<Value> = serde_json::from_str(&raw)?;
            for entry in entries.iter().rev() {
                let Some(obj) = entry.as_object() else {
                    return Err(SetupError::plain(setup_locale::message(
                        "setup.theInterruptedUpdateRecordIsInvalid",
                        &[],
                    )));
                };
                let (Some(relative), Some(existed)) = (
                    obj.get("path").and_then(Value::as_str),
                    obj.get("existed").and_then(Value::as_bool),
                ) else {
                    return Err(SetupError::plain(setup_locale::message(
                        "setup.theInterruptedUpdateRecordIsInvalid",
                        &[],
                    )));
                };
                let target = self.target(relative)?;
                let exists = target.is_file();
                let backup = if existed { Some(self.backup(relative)?) } else { None };
                if exists
                    && let Some(ref b) = backup
                    && installer::files_match(b, &target)
                {
                    continue;
                }
                if exists && !installer::files_match(&self.stage(relative)?, &target) {
                    return Err(setup_locale::error(
                        "setup.aReplaykitFileChangedOutsideTheUpdate",
                        &[("path", relative)],
                    ));
                }
                if let Some(ref b) = backup {
                    installer::replace_file(b, &target, &uuid::Uuid::new_v4().simple().to_string())?;
                } else if exists {
                    fs::remove_file(&target)?;
                }
            }
            if let Some(ref mut l) = log {
                l("recovered the previous ReplayKit runtime update");
            }
        }
        self.complete(log)?;
        if self.work.is_dir() {
            return Err(SetupError::plain(setup_locale::message(
                "setup.thePreviousUpdateFilesCouldNotBeCleared",
                &[],
            )));
        }
        Ok(())
    }

    pub fn complete(&self, mut log: Option<&mut dyn FnMut(&str)>) -> Result<(), SetupError> {
        if self.pending() {
            fs::rename(self.journal()?, path_at(&self.work, "complete.json")?)?;
        }
        if let Err(e) = fs::remove_dir_all(&self.work)
            && let Some(ref mut l) = log
        {
            l(&format!(
                "warn: could not remove completed runtime update staging: {e}"
            ));
        }
        Ok(())
    }
}

fn path_at(root: &Path, relative: &str) -> Result<PathBuf, SetupError> {
    if relative.trim().is_empty()
        || relative.split(['\\', '/']).any(|part| {
            part.is_empty()
                || part.ends_with('.')
                || part.ends_with(' ')
                || !win32::is_valid_filename_segment(part)
        })
    {
        return Err(SetupError::plain(setup_locale::message(
            "setup.aReplaykitFilePathIsInvalid",
            &[],
        )));
    }
    let full_root = win32::full_path(root);
    let path = win32::full_path(&full_root.join(relative));
    if !win32::starts_with_dir(&path, &full_root) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.aReplaykitFilePathEscapesItsFolder",
            &[],
        )));
    }
    // check only inside and up to the managed root so junctioned user profiles (e.g. C:\Users or AppData on another volume) do not break installs or updates
    let mut cur: Option<&Path> = Some(&path);
    while let Some(c) = cur {
        if c.exists() && win32::is_reparse_point(c) {
            let pstr = c.display().to_string();
            return Err(setup_locale::error(
                "setup.replaykitFilesCannotBeUpdatedThroughALink",
                &[("path", pstr.as_str())],
            ));
        }
        if c == full_root.as_path() {
            break;
        }
        cur = c.parent();
    }
    Ok(path)
}
