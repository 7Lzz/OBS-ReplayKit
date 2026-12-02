// verified OBS config backups (three kept), atomic handle-pinned rollback, and background cleanup of legacy backup folders and uninstall copies
use crate::config;
use crate::detached_spawn;
use crate::error::SetupError;
use crate::installer;
use crate::obs_versions;
use crate::prefs;
use crate::setup_locale;
use crate::setup_log;
use crate::version_info;
use crate::win32;
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Timelike, Utc};
use regex::Regex;
use replaykit_shared::state_layout;
use replaykit_shared::values::{REPLAYKIT_FOLDER_NAME, STATE_LAYOUT_FOLDER, STATE_LAYOUT_SHARE_COVER_DEFAULT_SOUND_FILE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_DISPOSITION_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_SHARE_DELETE,
    FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileAttributeTagInfo,
    FileBasicInfo, FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStandardInfo,
    FindClose, FindFirstFileW, FindNextFileW, GetFileAttributesW, GetFileInformationByHandleEx,
    OPEN_EXISTING, SetFileInformationByHandle, WIN32_FIND_DATAW,
};
use windows::core::PCWSTR;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const CLEAR_FLAG: &str = "--clear-old-backups";
const STAMP_FMT: &str = "%Y%m%d-%H%M%S";
const STAMP_PATTERN: &str = r"[0-9]{8}-[0-9]{6}";
const REASONS: &str = "install|reinstall|update|app-update|imported";
const MANIFEST_NAME: &str = "manifest.json";
const PARTIAL_SUFFIX: &str = ".partial";
const RETAINED: usize = 3;
const FILE_LIMIT: u64 = 50 * 1024 * 1024;
const MANIFEST_LIMIT: u64 = 16 * 1024 * 1024;
const SCENES: &str = "basic/scenes";
const INSTALLER_PREFS: &str = "installer-prefs.json";
const CACHED_PREFS: &str = "cached-installer-prefs.json";
const DELETING_SUFFIX: &str = ".deleting";
const IMPORT_REASON: &str = "imported";
const READ_ATTRIBUTES: u32 = 0x80;
const WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE_ACCESS: u32 = 0x10000;
const READ_CONTROL: u32 = 0x20000;
const WRITE_DAC: u32 = 0x40000;
const LIST_DIRECTORY: u32 = 0x1;
const READ_ACCESS: u32 = 0x8000_0000;
const WRITE_ACCESS: u32 = 0x4000_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const DIRECTORY_FILE: u32 = 0x1;
const SYNCHRONOUS_IO_NON_ALERT: u32 = 0x20;
const NON_DIRECTORY_FILE: u32 = 0x40;
const OPEN_REPARSE_POINT_NT: u32 = 0x0020_0000;
const CASE_INSENSITIVE: u32 = 0x40;
const DONT_REPARSE: u32 = 0x1000;

const ROOT_FILES: &[&str] = &["user.ini", "global.ini"];

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: isize,
    information: usize,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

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
        Regex::new(r"(?i)^(?:CON|CONIN\$|CONOUT\$|PRN|AUX|NUL|COM[0-9¹²³]|LPT[0-9¹²³]) *(?:\.|$)").unwrap()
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

fn capture(reason: &str, mut log: Option<&mut dyn FnMut(&str)>) -> Result<Snapshot, SetupError> {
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

fn reborrow<'a>(log: &'a mut Option<&mut dyn FnMut(&str)>) -> Option<&'a mut dyn FnMut(&str)> {
    match log {
        Some(f) => Some(&mut **f),
        None => None,
    }
}

fn save(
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
    sources.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));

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

fn capture_files(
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

fn log_omissions(manifest: &Manifest, mut log: Option<&mut dyn FnMut(&str)>) {
    for p in &manifest.omitted {
        if let Some(ref mut l) = log {
            l(&format!(
                "OBS config backup excludes a file over {} MB: {p}",
                FILE_LIMIT / (1024 * 1024)
            ));
        }
    }
}

fn open_matching_backup(manifest: &Manifest, path: &Path) -> Option<Snapshot> {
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

fn config_files(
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

fn existing_file(relative: &str, path: &Path) -> Result<Option<(String, PathBuf)>, SetupError> {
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

fn folder_files(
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
        let attrs = file_attributes(&path).ok_or_else(|| io::Error::last_os_error())?;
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

fn is_directory(attrs: u32) -> bool {
    (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

fn is_cache(name: &str) -> bool {
    name.eq_ignore_ascii_case("cache") || name.eq_ignore_ascii_case("caches")
}

fn under(path: &str, directory: &str) -> bool {
    let pref = format!("{directory}/");
    path.len() >= pref.len() && path[..pref.len()].eq_ignore_ascii_case(&pref)
}

fn in_scope(path: &str) -> bool {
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

fn file_attributes(path: &Path) -> Option<u32> {
    let w = win32::wide_path(path);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    if attrs == u32::MAX {
        None
    } else {
        Some(attrs)
    }
}

fn require_plain(path: &Path, attrs: u32) -> Result<(), SetupError> {
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        let pstr = path.display().to_string();
        return Err(setup_locale::error(
            "setup.obsConfigBackupsCannotFollowALink",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(())
}

fn plain_path(path: &Path) -> Result<Option<u32>, SetupError> {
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

fn open_source(path: &Path) -> Result<File, SetupError> {
    Ok(open_stream(
        path,
        READ_ACCESS,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        1,
        false,
    )?
    .unwrap())
}

fn hash_file(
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

fn safe_entry(path: &str) -> bool {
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

fn read_archive(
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

fn stage_file(staging: &Path, relative: &str) -> Result<File, SetupError> {
    let path = staging.join(relative.replace('/', "\\"));
    if let Some(parent) = path.parent() {
        let _pinned = PinnedPath::new(parent, true)?;
    }
    Ok(open_stream(&path, WRITE_ACCESS, FILE_SHARE_MODE(0), 2, false)?.unwrap())
}

struct RestoreChange {
    target: PathBuf,
    source: Option<ArchivedFile>,
    incoming: Option<File>,
    previous: Option<OwnedHandle>,
    moved_previous: bool,
    installed: bool,
}

fn target_for(relative: &str) -> PathBuf {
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

fn restore(snapshot: &mut Snapshot, mut log: Option<&mut dyn FnMut(&str)>) -> Result<(), SetupError> {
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

fn delete_staging(path: &Path, expected: FileIdentity) {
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

fn same_files(left: &Manifest, right: &Manifest) -> bool {
    let mut lo: Vec<String> = left.omitted.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut ro: Vec<String> = right.omitted.iter().map(|s| s.to_ascii_lowercase()).collect();
    lo.sort();
    ro.sort();
    if lo != ro || left.files.len() != right.files.len() {
        return false;
    }
    let mut lf = left.files.clone();
    let mut rf = right.files.clone();
    lf.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    rf.sort_by(|a, b| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()));
    lf.iter().zip(rf.iter()).all(|(a, b)| same_file(a, b))
}

fn same_file(left: &ArchivedFile, right: &ArchivedFile) -> bool {
    left.path == right.path
        && left.size == right.size
        && left.sha256.eq_ignore_ascii_case(&right.sha256)
}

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

fn cleanup_lock(path: &Path) -> Result<Option<File>, SetupError> {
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

fn import_legacy(path: Option<&Path>) -> Option<FileIdentity> {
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
            .ok_or_else(|| SetupError::plain("Invalid legacy OBS backup timestamp."))?;
        let stamp_str = caps.name("stamp").map(|m| m.as_str()).unwrap_or("");
        let frac = caps.name("fraction").map(|m| m.as_str()).unwrap_or("");
        let naive = NaiveDateTime::parse_from_str(stamp_str, STAMP_FMT)
            .map_err(|_| SetupError::plain("Invalid legacy OBS backup timestamp."))?;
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

fn check_legacy(path: &Path, entries: &[PathBuf]) -> bool {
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

fn delete_legacy(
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
            return Err(SetupError::plain("Legacy OBS backup changed after its import."));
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

fn pin_directory(path: &Path) -> Result<(OwnedHandle, bool), SetupError> {
    // deny rename or replacement while a directory is being walked
    let npath = win32::wide(&native_path(path));
    let handle = unsafe {
        CreateFileW(
            PCWSTR(npath.as_ptr()),
            READ_ATTRIBUTES | LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    if let Ok(h) = handle {
        let owned = OwnedHandle(h);
        if let Ok(attrs) = file_attributes_of(owned.raw())
            && is_directory(attrs)
        {
            let is_link = (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            return Ok((owned, is_link));
        }
    }
    let pstr = path.display().to_string();
    Err(setup_locale::error(
        "setup.anObsConfigBackupFolderCouldNotBeOpened",
        &[("path", pstr.as_str())],
    ))
}

fn file_error(code: u32) -> SetupError {
    SetupError::plain(io::Error::from_raw_os_error(code as i32).to_string())
}

// resolve one name from the directory handle, without reopening its pathname
#[allow(clippy::too_many_arguments)]
fn open_child(
    parent: HANDLE,
    name: &str,
    access: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    file_type: u32,
    missing_okay: bool,
    allow_link: bool,
) -> Result<Option<OwnedHandle>, SetupError> {
    if !win32::is_valid_filename_segment(name) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigFileNameIsInvalid",
            &[],
        )));
    }
    let wname: Vec<u16> = name.encode_utf16().collect();
    let byte_len = u16::try_from(wname.len() * 2).map_err(|_| SetupError::plain("name too long"))?;
    let ustr = UnicodeString {
        length: byte_len,
        maximum_length: byte_len,
        buffer: wname.as_ptr(),
    };
    let oa = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: parent,
        object_name: &ustr,
        attributes: CASE_INSENSITIVE | if allow_link { 0 } else { DONT_REPARSE },
        security_descriptor: std::ptr::null(),
        security_quality_of_service: std::ptr::null(),
    };
    let mut handle = INVALID_HANDLE_VALUE;
    let mut iosb = IoStatusBlock {
        status: 0,
        information: 0,
    };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access | READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            share.0,
            disposition,
            file_type | OPEN_REPARSE_POINT_NT | SYNCHRONOUS_IO_NON_ALERT,
            std::ptr::null(),
            0,
        )
    };
    if status >= 0 && !handle.is_invalid() {
        return Ok(Some(OwnedHandle(handle)));
    }
    if !handle.is_invalid() && !handle.0.is_null() {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
    let err = unsafe { RtlNtStatusToDosError(status) };
    if missing_okay && (err == 2 || err == 3) {
        return Ok(None);
    }
    Err(file_error(err))
}

fn open_regular(
    path: &Path,
    access: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    missing_okay: bool,
) -> Result<Option<OwnedHandle>, SetupError> {
    let full = win32::full_path(path);
    let Some(parent) = full.parent() else {
        return Err(SetupError::plain("missing parent path"));
    };
    let pinned = PinnedPath::new(parent, false)?;
    let fname = full.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let Some(handle) = open_child(
        pinned.directory(parent)?,
        fname,
        access,
        share,
        disposition,
        NON_DIRECTORY_FILE,
        missing_okay,
        false,
    )?
    else {
        return Ok(None);
    };
    require_plain(path, file_attributes_of(handle.raw())?)?;
    let mut standard = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle.raw(),
            FileStandardInfo,
            &mut standard as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    if standard.NumberOfLinks != 1 {
        let pstr = path.display().to_string();
        return Err(setup_locale::error(
            "setup.obsConfigBackupsCannotUseAHardLink",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(Some(handle))
}

fn open_stream(
    path: &Path,
    rights: u32,
    share: FILE_SHARE_MODE,
    disposition: u32,
    missing_okay: bool,
) -> Result<Option<File>, SetupError> {
    let Some(handle) = open_regular(path, rights, share, disposition, missing_okay)? else {
        return Ok(None);
    };
    Ok(Some(handle.into_file()))
}

fn file_raw_handle(f: &File) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    HANDLE(f.as_raw_handle() as *mut c_void)
}

fn rename_file_handle(file: HANDLE, path: &Path) -> Result<(), SetupError> {
    let npath = native_path(path);
    let wide_name: Vec<u16> = npath.encode_utf16().chain(std::iter::once(0)).collect();
    let name_bytes_len = (wide_name.len() - 1) * 2;
    let header_size = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<u32>();
    let total_size = header_size + wide_name.len() * 2;
    let mut buf = vec![0u8; total_size];
    let len_offset = 2 * std::mem::size_of::<usize>();
    buf[len_offset..len_offset + 4].copy_from_slice(&(name_bytes_len as u32).to_ne_bytes());
    for (i, ch) in wide_name.iter().enumerate() {
        let off = header_size + i * 2;
        buf[off..off + 2].copy_from_slice(&ch.to_ne_bytes());
    }
    unsafe {
        SetFileInformationByHandle(
            file,
            FileRenameInfo,
            buf.as_ptr() as *const c_void,
            total_size as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(())
}

fn mark_for_deletion(file: HANDLE) -> Result<(), SetupError> {
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            file,
            FileDispositionInfo,
            &disp as *const _ as *const c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(())
}

fn file_attributes_of(file: HANDLE) -> Result<u32, SetupError> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(info.FileAttributes)
}

fn file_identity(file: HANDLE) -> Result<FileIdentity, SetupError> {
    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            file,
            FileIdInfo,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .map_err(|_| file_error(GetLastError().0))?;
    }
    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        id: info.FileId.Identifier,
    })
}

fn copy_permissions(source: HANDLE, destination: HANDLE) -> Result<(), SetupError> {
    let mut dacl = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let err = unsafe {
        GetSecurityInfo(
            source,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            Some(&mut sd),
        )
    };
    if err.is_err() {
        return Err(file_error(err.0));
    }
    let res = (|| -> Result<(), SetupError> {
        let mut control = 0u16;
        let mut revision = 0u32;
        unsafe {
            GetSecurityDescriptorControl(sd, &mut control, &mut revision)
                .map_err(|_| file_error(GetLastError().0))?;
        }
        let inheritance = if (control & SE_DACL_PROTECTED.0) != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        let err2 = unsafe {
            SetSecurityInfo(
                destination,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                None,
                None,
                Some(dacl),
                None,
            )
        };
        if err2.is_err() {
            return Err(file_error(err2.0));
        }
        Ok(())
    })();
    if !sd.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
    }
    res
}

fn discard(file: HANDLE, path: &Path) {
    if let Err(e) = mark_for_deletion(file) {
        setup_log::line(&format!(
            "could not remove temporary OBS config file {}: {}",
            path.display(),
            e.english()
        ));
    }
}

fn native_path(path: &Path) -> String {
    let full = if path.is_absolute() {
        path.to_string_lossy().replace('/', "\\")
    } else {
        win32::full_path_str(path).replace('/', "\\")
    };
    if full.starts_with(r"\\?\") {
        full
    } else if let Some(rest) = full.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{rest}")
    } else {
        format!(r"\\?\{full}")
    }
}

fn children(path: &Path) -> Result<Vec<PathBuf>, SetupError> {
    let mut out = Vec::new();
    let pattern = win32::wide(&format!("{}\\*", native_path(path)));
    let mut data = WIN32_FIND_DATAW::default();
    let find = unsafe { FindFirstFileW(PCWSTR(pattern.as_ptr()), &mut data) };
    let Ok(handle) = find else {
        let err = unsafe { GetLastError().0 };
        if err == 2 {
            return Ok(out);
        }
        return Err(file_error(err));
    };
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..len]);
        if name != "." && name != ".." {
            out.push(path.join(&name));
        }
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            let err = unsafe { GetLastError().0 };
            unsafe {
                let _ = FindClose(handle);
            }
            if err != 18 {
                return Err(file_error(err));
            }
            break;
        }
    }
    Ok(out)
}

struct PinnedPath {
    order: Vec<String>,
    directories: HashMap<String, OwnedHandle>,
}

impl PinnedPath {
    fn empty() -> Self {
        Self {
            order: Vec::new(),
            directories: HashMap::new(),
        }
    }

    fn new(path: &Path, create: bool) -> Result<Self, SetupError> {
        let mut p = Self::empty();
        p.pin(path, create)?;
        Ok(p)
    }

    fn pin(&mut self, path: &Path, create: bool) -> Result<(), SetupError> {
        let full = win32::full_path(path);
        let mut ancestors = Vec::new();
        let mut cur: Option<&Path> = Some(&full);
        while let Some(c) = cur {
            ancestors.push(c.to_path_buf());
            cur = c.parent();
        }
        ancestors.reverse();
        for ancestor in ancestors {
            let key = win32::full_path_str(&ancestor).to_ascii_lowercase();
            if self.directories.contains_key(&key) {
                continue;
            }
            match ancestor.parent() {
                None => {
                    let (dir, is_link) = pin_directory(&ancestor)?;
                    self.order.push(key.clone());
                    self.directories.insert(key, dir);
                    if is_link {
                        let pstr = ancestor.display().to_string();
                        return Err(setup_locale::error(
                            "setup.obsConfigBackupsCannotFollowALink",
                            &[("path", pstr.as_str())],
                        ));
                    }
                }
                Some(parent) => {
                    let pkey = win32::full_path_str(parent).to_ascii_lowercase();
                    let ph = self.directories.get(&pkey).ok_or_else(|| SetupError::plain("parent not pinned"))?.raw();
                    let name = ancestor.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let dir = open_child(
                        ph,
                        name,
                        LIST_DIRECTORY,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        if create { 3 } else { 1 },
                        DIRECTORY_FILE,
                        false,
                        false,
                    )?
                    .unwrap();
                    let attrs = file_attributes_of(dir.raw())?;
                    self.order.push(key.clone());
                    self.directories.insert(key, dir);
                    require_plain(&ancestor, attrs)?;
                }
            }
        }
        Ok(())
    }

    fn directory(&self, path: &Path) -> Result<HANDLE, SetupError> {
        let key = win32::full_path_str(path).to_ascii_lowercase();
        self.directories
            .get(&key)
            .map(OwnedHandle::raw)
            .ok_or_else(|| SetupError::plain("directory not pinned"))
    }
}

impl Drop for PinnedPath {
    fn drop(&mut self) {
        for key in self.order.iter().rev() {
            self.directories.remove(key);
        }
    }
}

fn delete_tree(parent: HANDLE, path: &Path, log: fn(&str), bytes: &mut u64) -> bool {
    let run = (|| -> Result<bool, SetupError> {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Some(node) = open_child(
            parent,
            fname,
            DELETE_ACCESS | WRITE_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            1,
            0,
            true,
            true,
        )?
        else {
            return Ok(true);
        };
        let attrs = file_attributes_of(node.raw())?;
        if is_directory(attrs) {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
                let kids: Vec<String> = children(path)?
                    .into_iter()
                    .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
                    .collect();
                if !delete_children(node.raw(), path, &kids, log, bytes) {
                    return Ok(false);
                }
            }
            mark_for_deletion(node.raw())?;
        } else {
            *bytes += delete_file_handle(node.raw(), attrs)?;
        }
        Ok(true)
    })();
    match run {
        Ok(v) => v,
        Err(e) => {
            log(&format!("could not delete {}: {}", path.display(), e.english()));
            false
        }
    }
}

fn delete_children(
    directory: HANDLE,
    path: &Path,
    kids: &[String],
    log: fn(&str),
    bytes: &mut u64,
) -> bool {
    let mut complete = true;
    for name in kids {
        if !delete_tree(directory, &path.join(name), log, bytes) {
            complete = false;
        }
    }
    complete
}

fn delete_file_handle(file: HANDLE, attrs: u32) -> Result<u64, SetupError> {
    if is_directory(attrs) {
        return Err(SetupError::plain(setup_locale::message(
            "setup.anObsConfigBackupFileIsAFolder",
            &[],
        )));
    }
    let mut size = 0u64;
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0 {
        let mut standard = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                file,
                FileStandardInfo,
                &mut standard as *mut _ as *mut c_void,
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
            .map_err(|_| file_error(GetLastError().0))?;
        }
        if standard.NumberOfLinks == 1 {
            size = standard.EndOfFile.max(0) as u64;
        }
        if (attrs & FILE_ATTRIBUTE_READONLY.0) != 0 {
            if standard.NumberOfLinks > 1 {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.aReadOnlyHardLinkWasNotRemoved",
                    &[],
                )));
            }
            let mut next_attrs = attrs & !FILE_ATTRIBUTE_READONLY.0;
            if next_attrs == 0 {
                next_attrs = FILE_ATTRIBUTE_NORMAL.0;
            }
            let basic = FILE_BASIC_INFO {
                FileAttributes: next_attrs,
                ..Default::default()
            };
            unsafe {
                SetFileInformationByHandle(
                    file,
                    FileBasicInfo,
                    &basic as *const _ as *const c_void,
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
                .map_err(|_| file_error(GetLastError().0))?;
            }
        }
    }
    mark_for_deletion(file)?;
    Ok(size)
}

fn clear_uninstall_copies(bytes: &mut u64) -> usize {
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

fn try_stamp(stamp: &str) -> Option<DateTime<Utc>> {
    let naive = NaiveDateTime::parse_from_str(stamp, STAMP_FMT).ok()?;
    Some(Utc.from_utc_datetime(&naive))
}

fn archives() -> Result<Vec<PathBuf>, SetupError> {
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

fn remove_partials(imported: bool) -> Result<(), SetupError> {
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

fn prune(mut log: Option<&mut dyn FnMut(&str)>) {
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
