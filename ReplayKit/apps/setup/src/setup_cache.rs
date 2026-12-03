// keeps a verified copy of this setup exe where the in-app uninstall and the discord screenshare buttons can run it; the sidecar next to the copy (sha256, size, version) is what the helper checks before it starts the copy elevated, so a half written or damaged file is told apart from a good one
use crate::config;
use crate::installer;
use crate::version_info;
use crate::win32;
use chrono::Utc;
use replaykit_shared::windows_env;
use serde_json::json;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

// the floor the updater also puts on a download: a build without its payload falls far under it
pub const MIN_EXE_BYTES: u64 = replaykit_shared::values::MIN_INSTALLER_EXE_BYTES;

pub fn meta_path(exe_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.json", exe_path.display()))
}

// the running exe itself, which also survives a renamed download
pub fn provision(log: Option<&mut dyn FnMut(&str)>) -> bool {
    let source = win32::current_exe_path();
    let target = config::get().replaykit_setup_exe.clone();
    provision_paths(&source, &target, log)
}

pub fn provision_paths(source: &Path, target: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    if source.as_os_str().is_empty() || !source.is_file() {
        if let Some(ref mut l) = log {
            l("warn: the running setup exe was not found, so it was not cached for in-app cleanup");
        }
        return false;
    }
    let size = match fs::metadata(source) {
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    if size < MIN_EXE_BYTES {
        if let Some(ref mut l) = log {
            l(&format!(
                "warn: {} is not the packaged setup exe ({size} bytes), so it was not cached for in-app cleanup",
                source.display()
            ));
        }
        return false;
    }
    let run = (|| -> io::Result<bool> {
        let hash = sha256_upper(source)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let same = win32::eq_path(source, target)
            || (target.is_file()
                && fs::metadata(target).map(|m| m.len()).unwrap_or(0) == size
                && sha256_upper(target)
                    .map(|h| h.eq_ignore_ascii_case(&hash))
                    .unwrap_or(false));
        if !same {
            copy_verified(source, target, &hash, size)?;
        }
        write_meta(target, &hash, size)?;
        Ok(same)
    })();
    match run {
        Ok(same) => {
            if let Some(ref mut l) = log {
                let prefix = if same {
                    "setup executable already cached -> "
                } else {
                    "cached setup executable -> "
                };
                l(&format!("{prefix}{}", target.display()));
            }
            true
        }
        Err(e) => {
            if let Some(ref mut l) = log {
                l(&format!("warn: setup executable cache failed: {e}"));
            }
            false
        }
    }
}

// the copy is written beside the target, checked against the source, and only then swapped in, so a copy that stops half way never replaces a good file
fn copy_verified(source: &Path, target: &Path, hash: &str, size: u64) -> io::Result<()> {
    let temp = PathBuf::from(format!("{}.new", target.display()));
    let res = (|| -> io::Result<()> {
        fs::copy(source, &temp)?;
        if fs::metadata(&temp)?.len() != size || !sha256_upper(&temp)?.eq_ignore_ascii_case(hash) {
            return Err(io::Error::other(
                "the copy of the setup exe did not match the original",
            ));
        }
        installer::write_with_retry(|| win32::move_file_replace(&temp, target))
    })();
    if temp.exists() {
        let _ = fs::remove_file(&temp);
    }
    res
}

fn write_meta(exe_path: &Path, hash: &str, size: u64) -> io::Result<()> {
    let meta = json!({
        "sha256": hash,
        "size": size,
        "version": version_info::version(),
        "cachedAt": Utc::now().to_rfc3339(),
    });
    let path = meta_path(exe_path);
    let temp = PathBuf::from(format!("{}.new", path.display()));
    let text = format!("{}\n", serde_json::to_string_pretty(&meta).unwrap());
    installer::write_with_retry(|| {
        fs::write(&temp, text.as_bytes())?;
        win32::move_file_replace(&temp, &path)
    })
}

pub fn sha256_upper(path: &Path) -> io::Result<String> {
    Ok(windows_env::sha256_file_hex(path)?.to_ascii_uppercase())
}
