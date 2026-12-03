pub mod archive;
pub mod cleanup;
pub mod restore;
pub mod win32_fs;

pub use cleanup::*;
pub use restore::*;
use archive::capture;

// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::config;
use crate::error::SetupError;
use crate::setup_locale;
use crate::setup_log;
use regex::Regex;
use replaykit_shared::values::{REPLAYKIT_FOLDER_NAME, STATE_LAYOUT_FOLDER};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::PathBuf;
use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};

pub const CLEAR_FLAG: &str = "--clear-old-backups";
pub(super) const STAMP_FMT: &str = "%Y%m%d-%H%M%S";
pub(super) const STAMP_PATTERN: &str = r"[0-9]{8}-[0-9]{6}";
pub(super) const REASONS: &str = "install|reinstall|update|app-update|imported";
pub(super) const MANIFEST_NAME: &str = "manifest.json";
pub(super) const PARTIAL_SUFFIX: &str = ".partial";
pub(super) const RETAINED: usize = 3;
pub(super) const FILE_LIMIT: u64 = 50 * 1024 * 1024;
pub(super) const MANIFEST_LIMIT: u64 = 16 * 1024 * 1024;
pub(super) const SCENES: &str = "basic/scenes";
pub(super) const INSTALLER_PREFS: &str = "installer-prefs.json";
pub(super) const CACHED_PREFS: &str = "cached-installer-prefs.json";
pub(super) const DELETING_SUFFIX: &str = ".deleting";
pub(super) const IMPORT_REASON: &str = "imported";
pub(super) const READ_ATTRIBUTES: u32 = 0x80;
pub(super) const WRITE_ATTRIBUTES: u32 = 0x100;
pub(super) const DELETE_ACCESS: u32 = 0x10000;
pub(super) const READ_CONTROL: u32 = 0x20000;
pub(super) const WRITE_DAC: u32 = 0x40000;
pub(super) const LIST_DIRECTORY: u32 = 0x1;
pub(super) const READ_ACCESS: u32 = 0x8000_0000;
pub(super) const WRITE_ACCESS: u32 = 0x4000_0000;
pub(super) const SYNCHRONIZE: u32 = 0x0010_0000;
pub(super) const DIRECTORY_FILE: u32 = 0x1;
pub(super) const SYNCHRONOUS_IO_NON_ALERT: u32 = 0x20;
pub(super) const NON_DIRECTORY_FILE: u32 = 0x40;
pub(super) const OPEN_REPARSE_POINT_NT: u32 = 0x0020_0000;
pub(super) const CASE_INSENSITIVE: u32 = 0x40;
pub(super) const DONT_REPARSE: u32 = 0x1000;

pub(super) const ROOT_FILES: &[&str] = &["user.ini", "global.ini"];


fn state_rel() -> String {
    format!("{REPLAYKIT_FOLDER_NAME}/{STATE_LAYOUT_FOLDER}")
}

fn trees() -> Vec<String> {
    vec![
        "basic/profiles".into(),
        "plugin_manager".into(),
        "plugin_config/obs-websocket".into(),
        state_rel(),
    ]
}

fn legacy_top() -> HashSet<String> {
    let mut s = HashSet::new();
    for t in trees() {
        if let Some(first) = t.split('/').next() {
            s.insert(first.to_ascii_lowercase());
        }
    }
    s.insert("basic".into());
    for f in ROOT_FILES {
        s.insert(f.to_ascii_lowercase());
    }
    s.insert(INSTALLER_PREFS.to_ascii_lowercase());
    s.insert(CACHED_PREFS.to_ascii_lowercase());
    s
}

fn folder() -> PathBuf {
    config::get().replaykit_setup_cache.join("backups")
}

fn archive_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"^(?P<stamp>{STAMP_PATTERN})(?P<fraction>-[0-9]{{7}})?-(?P<reason>{REASONS})\.zip$"
        ))
        .unwrap()
    })
}

fn legacy_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let base = config::obs_config()
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("obs-studio");
        Regex::new(&format!(
            r"^{}\.bak\.(?P<stamp>{STAMP_PATTERN})(?P<fraction>-[0-9]{{7}})?(?P<deleting>\.deleting)?$",
            regex::escape(base)
        ))
        .unwrap()
    })
}

fn uninstall_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"(?i)^(?P<original>.+)\.replaykit-uninstall(?:-{STAMP_PATTERN})?\.bak$"
        ))
        .unwrap()
    })
}

fn hash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-fA-F]{64}$").unwrap())
}

fn device_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:CON|CONIN\$|CONOUT\$|PRN|AUX|NUL|COM[0-9Â¹Â²Â³]|LPT[0-9Â¹Â²Â³]) *(?:\.|$)").unwrap()
    })
}

fn archive_name_matches(name: &str) -> Option<(String, String, String)> {
    let caps = archive_name_re().captures(name)?;
    let reason = caps.name("reason")?.as_str().to_string();
    let frac = caps.name("fraction").map(|m| m.as_str()).unwrap_or("");
    if !frac.is_empty() && reason != IMPORT_REASON {
        return None;
    }
    Some((
        caps.name("stamp")?.as_str().to_string(),
        frac.to_string(),
        reason,
    ))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    format: i32,
    created: String,
    reason: String,
    #[serde(rename = "replaykitVersion")]
    replaykit_version: String,
    #[serde(rename = "obsVersion")]
    obs_version: Option<String>,
    files: Vec<ArchivedFile>,
    omitted: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ArchivedFile {
    path: String,
    size: u64,
    sha256: String,
}

pub struct Snapshot {
    pub path: PathBuf,
    pub reason: String,
    file: File,
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
    fn into_file(mut self) -> File {
        let h = self.0;
        self.0 = INVALID_HANDLE_VALUE;
        unsafe { File::from_raw_handle(h.0 as RawHandle) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume: u64,
    id: [u8; 16],
}

pub fn create(reason: &str, log: Option<&mut dyn FnMut(&str)>) -> Result<Snapshot, SetupError> {
    match capture(reason, log) {
        Ok(snap) => Ok(snap),
        Err(e) => {
            setup_log::line(&format!("could not back up OBS settings: {}", e.english()));
            Err(setup_locale::error("setup.backupObsSettingsFailed", &[]))
        }
    }
}

