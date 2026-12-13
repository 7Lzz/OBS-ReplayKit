// self-update check, GitHub release caching, verified HTTPS download, watchdog and updater launch
use crate::config;
use crate::locales;
use crate::log;
use crate::notifications;
use crate::pipe_client;
use crate::process_args;
use crate::process_host;
use crate::shared::windows_env;
use crate::shared_values::{
    REPLAYKIT_FOLDER_NAME, REPLAYKIT_REPO_NAME, REPLAYKIT_REPO_OWNER,
    STATE_LAYOUT_UPDATE_PENDING_FILE, TEMP_LAYOUT_UPDATE_ATTEMPT_FILE,
    TEMP_LAYOUT_UPDATE_FOLDER_PREFIX, TEMP_LAYOUT_UPDATE_PID_FILE,
    TEMP_LAYOUT_UPDATE_RESULT_FILE, WINDOW_LAYOUT_UPDATE_TITLE,
};
use crate::state::{constants, state};
use crate::update::watchdog;
use crate::win32;
use chrono::{DateTime, Local, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_OPTION_URL,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpQueryOption, WinHttpReadData,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::PCWSTR;

pub const INSTALLER_ASSET: &str = "OBSReplayKit.exe";
pub const CHECKSUMS_ASSET: &str = "OBSReplayKit.exe.sha256";
pub const MIN_INSTALLER_BYTES: u64 = crate::shared_values::MIN_INSTALLER_EXE_BYTES;
const UPDATE_WINDOW_FOLDER_PREFIX: &str = "update-window-";
const FAILURE_QUIET_SECS: i64 = 3600;
const RELEASE_CACHE_TTL_SECS: u64 = 30 * 60;
const MANUAL_CACHE_TTL_SECS: u64 = 60;
const POLL_INTERVAL_SECS: u64 = 30 * 60;

pub fn release_page() -> String {
    format!("https://github.com/{REPLAYKIT_REPO_OWNER}/{REPLAYKIT_REPO_NAME}/releases/latest")
}

pub fn write_update_debug(msg: &str) {
    let line = format!(
        "[{}] PID={} helper {msg}",
        Local::now().to_rfc3339(),
        std::process::id()
    );
    let _g = state().log_lock.lock().unwrap_or_else(|e| e.into_inner());
    log::append_capped(&constants::update_debug_log_path(), &line);
}

pub fn get_replaykit_root_dir() -> PathBuf {
    if let Some(script_dir) = config::get_script_dir() {
        let trimmed = script_dir.trim_end_matches(['\\', '/']);
        if let Some(root) = Path::new(trimmed).parent().and_then(|p| p.parent()) {
            return root.to_path_buf();
        }
    }
    config::get_replaykit_root()
}

pub fn get_version_path() -> PathBuf {
    get_replaykit_root_dir().join("version.json")
}

pub fn get_installed_version_result() -> Result<String, String> {
    let path = get_version_path();
    if !path.is_file() {
        return Ok("0.0.0".into());
    }
    let text = fs::read_to_string(&path)
        .map_err(|_| locales::message("update.installedReplaykitVersionFileIsInvalid", &[]))?;
    let clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let data: Value = serde_json::from_str(clean)
        .map_err(|_| locales::message("update.installedReplaykitVersionFileIsInvalid", &[]))?;
    if let Some(v) = data.get("version").and_then(Value::as_str)
        && !v.is_empty()
    {
        return Ok(v.to_string());
    }
    Err(locales::message("update.installedReplaykitVersionFileIsMissing", &[]))
}

pub fn get_installed_version() -> String {
    get_installed_version_result().unwrap_or_else(|_| "0.0.0".into())
}

pub fn normalize_version(version: &str) -> Result<String, String> {
    let mut v = version.trim();
    if let Some(rest) = v.strip_prefix('v').or_else(|| v.strip_prefix('V')) {
        v = rest;
    }
    static VER_RE: OnceLock<Regex> = OnceLock::new();
    let re = VER_RE.get_or_init(|| Regex::new(r"^\d+(?:\.\d+){0,3}").unwrap());
    if let Some(m) = re.find(v) {
        Ok(m.as_str().to_string())
    } else {
        Err(locales::message(
            "update.versionIsNotValid",
            &[("version", version.to_string())],
        ))
    }
}

pub fn compare_version(left: &str, right: &str) -> Result<i32, String> {
    let a: Vec<u32> = normalize_version(left)?
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0))
        .collect();
    let b: Vec<u32> = normalize_version(right)?
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0))
        .collect();
    for i in 0..4 {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        if av < bv {
            return Ok(-1);
        }
        if av > bv {
            return Ok(1);
        }
    }
    Ok(0)
}

#[derive(Clone, Debug)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub latest_version: String,
    pub html_url: String,
    pub installer_url: String,
    pub checksums_url: String,
    pub body: String,
    pub name: String,
}

#[derive(Debug)]
pub enum GitHubError {
    HttpStatus(u16, String),
    Other(String),
}

impl std::fmt::Display for GitHubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitHubError::HttpStatus(_, m) | GitHubError::Other(m) => write!(f, "{m}"),
        }
    }
}

struct WinHttpGuard(*mut c_void);
impl Drop for WinHttpGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn parse_https_url_parts(url: &str) -> Result<(String, u16, String), String> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(locales::message("update.updateDownloadUrlMustUseGithub", &[]));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') {
        return Err(locales::message("update.updateDownloadUrlMustUseGithub", &[]));
    }
    let (host, port) = match authority.rfind(':') {
        Some(idx) => {
            let p = authority[idx + 1..]
                .parse::<u16>()
                .map_err(|_| locales::message("update.updateDownloadUrlMustUseGithub", &[]))?;
            (authority[..idx].to_string(), p)
        }
        None => (authority.to_string(), INTERNET_DEFAULT_HTTPS_PORT),
    };
    if host.is_empty() {
        return Err(locales::message("update.updateDownloadUrlMustUseGithub", &[]));
    }
    Ok((host, port, path_and_query))
}

pub fn validate_github_download_url(url: &str) -> Result<(String, u16, String), String> {
    let (host, port, pq) = parse_https_url_parts(url)?;
    if !host.eq_ignore_ascii_case("github.com") {
        return Err(locales::message("update.updateDownloadUrlMustUseGithub", &[]));
    }
    Ok((host, port, pq))
}

fn winhttp_get_text(url: &str, user_agent: &str, extra_headers: &[(&str, &str)], timeout_ms: i32) -> Result<(u16, String), String> {
    let (host, port, pq) = parse_https_url_parts(url)?;
    let wa = wide(user_agent);
    let session = WinHttpGuard(unsafe {
        WinHttpOpen(
            PCWSTR(wa.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        log::write("WinHttpOpen failed");
        return Err(locales::message("update.networkRequestFailed", &[]));
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
    }
    let wh = wide(&host);
    let conn = WinHttpGuard(unsafe { WinHttpConnect(session.0, PCWSTR(wh.as_ptr()), port, 0) });
    if conn.0.is_null() {
        log::write(&format!("WinHttpConnect failed for {host}"));
        return Err(locales::message("update.networkRequestFailed", &[]));
    }
    let wg = wide("GET");
    let wp = wide(&pq);
    let req = WinHttpGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(wg.as_ptr()),
            PCWSTR(wp.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if req.0.is_null() {
        log::write("WinHttpOpenRequest failed");
        return Err(locales::message("update.networkRequestFailed", &[]));
    }
    let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_ne_bytes();
    unsafe {
        let _ = WinHttpSetOption(Some(req.0 as *const c_void), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy));
    }
    for (k, v) in extra_headers {
        let h = wide(&format!("{k}: {v}\r\n"));
        unsafe {
            let _ = WinHttpAddRequestHeaders(
                req.0,
                &h[..h.len() - 1],
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }
    }
    if unsafe { WinHttpSendRequest(req.0, None, None, 0, 0, 0) }.is_err() {
        log::write("WinHttpSendRequest failed");
        return Err(locales::message("update.networkRequestFailed", &[]));
    }
    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        log::write("WinHttpReceiveResponse failed");
        return Err(locales::message("update.networkRequestFailed", &[]));
    }
    let mut status = 0u32;
    let mut slen = 4u32;
    unsafe {
        let _ = WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut slen,
            std::ptr::null_mut(),
        );
    }
    const MAX_HTTP_TEXT_BYTES: usize = 4 * 1024 * 1024;
    let mut out = Vec::new();
    let mut buf = [0u8; 32768];
    loop {
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() {
            log::write("WinHttpQueryDataAvailable failed");
            return Err(locales::message("update.networkRequestFailed", &[]));
        }
        if avail == 0 {
            break;
        }
        let want = (avail as usize).min(buf.len()) as u32;
        let mut got = 0u32;
        if unsafe { WinHttpReadData(req.0, buf.as_mut_ptr() as *mut c_void, want, &mut got) }.is_err() {
            log::write("WinHttpReadData failed");
            return Err(locales::message("update.networkRequestFailed", &[]));
        }
        if got == 0 {
            break;
        }
        if out.len().saturating_add(got as usize) > MAX_HTTP_TEXT_BYTES {
            log::write(&format!("WinHTTP text response exceeded {MAX_HTTP_TEXT_BYTES} bytes"));
            return Err(locales::message("update.networkResponseTooLarge", &[]));
        }
        out.extend_from_slice(&buf[..got as usize]);
    }
    Ok((status as u16, String::from_utf8_lossy(&out).into_owned()))
}

fn invoke_github_api(url: &str) -> Result<Value, GitHubError> {
    let (status, body) = winhttp_get_text(url, "OBSReplayKit-Updater", &[], 60_000)
        .map_err(GitHubError::Other)?;
    if !(200..300).contains(&status) {
        let snip: String = body.chars().take(300).collect();
        write_update_debug(&format!("github api {status} for {url}: {snip}"));
        let msg = locales::message("update.githubAnsweredWithError", &[("status", status.to_string())]);
        return Err(GitHubError::HttpStatus(status, msg));
    }
    serde_json::from_str::<Value>(&body).map_err(|e| GitHubError::Other(e.to_string()))
}

fn get_release_asset<'a>(release: &'a Value, name: &str) -> Option<&'a Value> {
    release
        .get("assets")
        .and_then(Value::as_array)?
        .iter()
        .find(|a| a.get("name").and_then(Value::as_str) == Some(name))
}

struct ReleaseCache {
    info: Option<ReleaseInfo>,
    at: Option<Instant>,
}

fn release_cache() -> &'static Mutex<ReleaseCache> {
    static CACHE: OnceLock<Mutex<ReleaseCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ReleaseCache { info: None, at: None }))
}

pub fn get_latest_release(manual: bool) -> Result<ReleaseInfo, GitHubError> {
    let max_age = Duration::from_secs(if manual {
        MANUAL_CACHE_TTL_SECS
    } else {
        RELEASE_CACHE_TTL_SECS
    });
    {
        let c = release_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(info), Some(at)) = (&c.info, c.at)
            && at.elapsed() < max_age
        {
            return Ok(info.clone());
        }
    }
    let fetched = fetch_latest_release()?;
    {
        let mut c = release_cache().lock().unwrap_or_else(|e| e.into_inner());
        c.info = Some(fetched.clone());
        c.at = Some(Instant::now());
    }
    Ok(fetched)
}

fn fetch_latest_release() -> Result<ReleaseInfo, GitHubError> {
    let url = format!(
        "https://api.github.com/repos/{REPLAYKIT_REPO_OWNER}/{REPLAYKIT_REPO_NAME}/releases/latest"
    );
    let release = invoke_github_api(&url)?;
    let tag_name = release
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            GitHubError::Other(locales::message("update.latestReleaseDidNotIncludeA", &[]))
        })?;
    let installer = get_release_asset(&release, INSTALLER_ASSET);
    let installer_url = installer
        .and_then(|a| a.get("browser_download_url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            GitHubError::Other(locales::message(
                "update.latestReleaseIsMissingFile",
                &[("file", INSTALLER_ASSET.into())],
            ))
        })?;
    let checksums_url = get_release_asset(&release, CHECKSUMS_ASSET)
        .and_then(|a| a.get("browser_download_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let latest_version = normalize_version(tag_name).map_err(GitHubError::Other)?;
    Ok(ReleaseInfo {
        tag_name: tag_name.to_string(),
        latest_version,
        html_url: release.get("html_url").and_then(Value::as_str).unwrap_or("").into(),
        installer_url: installer_url.to_string(),
        checksums_url,
        body: release.get("body").and_then(Value::as_str).unwrap_or("").into(),
        name: release.get("name").and_then(Value::as_str).unwrap_or("").into(),
    })
}

fn replaykit_cache_dir() -> PathBuf {
    constants::obs_config_dir()
        .join(REPLAYKIT_FOLDER_NAME)
        .join("cache")
}

fn release_cache_path(version: &str) -> PathBuf {
    replaykit_cache_dir().join(format!("update-{version}.txt"))
}

pub fn get_release_for_version(version: &str) -> Result<Option<ReleaseInfo>, String> {
    let norm = normalize_version(version)?;
    let cache_path = release_cache_path(&norm);
    if cache_path.is_file() {
        match fs::read_to_string(&cache_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        {
            Some(cached) => {
                return Ok(Some(ReleaseInfo {
                    tag_name: cached.get("tagName").and_then(Value::as_str).unwrap_or("").into(),
                    latest_version: norm,
                    html_url: cached.get("url").and_then(Value::as_str).unwrap_or("").into(),
                    installer_url: String::new(),
                    checksums_url: String::new(),
                    body: cached.get("notes").and_then(Value::as_str).unwrap_or("").into(),
                    name: cached.get("name").and_then(Value::as_str).unwrap_or("").into(),
                }));
            }
            None => write_update_debug(&format!("release cache for {norm} unreadable, refetching")),
        }
    }

    for tag in [format!("v{norm}"), norm.clone()] {
        let url = format!(
            "https://api.github.com/repos/{REPLAYKIT_REPO_OWNER}/{REPLAYKIT_REPO_NAME}/releases/tags/{tag}"
        );
        let Ok(release) = invoke_github_api(&url) else {
            continue;
        };
        let Some(tag_name) = release.get("tag_name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let latest_version = normalize_version(tag_name).unwrap_or_else(|_| norm.clone());
        let info = ReleaseInfo {
            tag_name: tag_name.to_string(),
            latest_version,
            html_url: release.get("html_url").and_then(Value::as_str).unwrap_or("").into(),
            installer_url: String::new(),
            checksums_url: String::new(),
            body: release.get("body").and_then(Value::as_str).unwrap_or("").into(),
            name: release.get("name").and_then(Value::as_str).unwrap_or("").into(),
        };
        let _ = fs::create_dir_all(replaykit_cache_dir());
        let to_cache = json!({
            "tagName": info.tag_name,
            "url": info.html_url,
            "notes": info.body,
            "name": info.name,
        });
        if let Ok(pretty) = serde_json::to_string_pretty(&to_cache)
            && let Err(e) = config::write_utf8(&cache_path, &pretty)
        {
            write_update_debug(&format!("release cache for {norm} could not be written: {e}"));
        }
        return Ok(Some(info));
    }
    Ok(None)
}

fn needs_repair(version: &str) -> bool {
    if get_replaykit_root_dir()
        .join(STATE_LAYOUT_UPDATE_PENDING_FILE)
        .is_file()
    {
        return true;
    }
    if !windows_env::video_tools_installed(&constants::helper_root()) {
        return true;
    }
    let result = get_install_result(None);
    result.get("present").and_then(Value::as_bool) == Some(true)
        && result.get("installOk").and_then(Value::as_bool) == Some(false)
        && result.get("stage").and_then(Value::as_str) == Some("incomplete")
        && result
            .get("version")
            .and_then(Value::as_str)
            .and_then(|v| normalize_version(v).ok())
            .as_deref()
            == Some(version)
}

pub fn get_update_status(manual: bool) -> Value {
    let installed_res = get_installed_version_result().and_then(|v| normalize_version(&v));
    let installed = match installed_res {
        Ok(v) => v,
        Err(msg) => {
            return json!({ "ok": false, "message": msg, "releaseUrl": release_page() });
        }
    };
    match get_latest_release(manual) {
        Ok(latest) => {
            let cmp = match compare_version(&installed, &latest.latest_version) {
                Ok(c) => c,
                Err(msg) => return json!({ "ok": false, "message": msg, "releaseUrl": release_page() }),
            };
            if cmp < 0 {
                notifications::announce_update(&latest.latest_version, &latest.body, &latest.html_url);
            }
            json!({
                "ok": true,
                "installedVersion": installed,
                "latestVersion": latest.latest_version,
                "tagName": latest.tag_name,
                "releaseUrl": latest.html_url,
                "releaseName": latest.name,
                "releaseNotes": latest.body,
                "updateAvailable": cmp < 0,
                "repairRequired": cmp == 0 && needs_repair(&installed),
                "hashRequired": true,
            })
        }
        Err(GitHubError::HttpStatus(404, _)) => json!({
            "ok": true,
            "installedVersion": installed,
            "latestVersion": "",
            "tagName": "",
            "releaseUrl": release_page(),
            "releaseName": "",
            "releaseNotes": "",
            "updateAvailable": false,
            "hashRequired": true,
            "message": locales::message("update.noGithubReleaseHasBeenPublished", &[]),
        }),
        Err(e) => json!({
            "ok": false,
            "message": e.to_string(),
            "releaseUrl": release_page(),
        }),
    }
}

static POLL_STOP: AtomicBool = AtomicBool::new(false);
static POLL_STARTED: AtomicBool = AtomicBool::new(false);
static POLL_RUNNING: AtomicBool = AtomicBool::new(false);

fn ready_version_store() -> &'static Mutex<String> {
    static RV: OnceLock<Mutex<String>> = OnceLock::new();
    RV.get_or_init(|| Mutex::new(String::new()))
}

fn set_ready(version: &str) {
    let changed = {
        let mut rv = ready_version_store().lock().unwrap_or_else(|e| e.into_inner());
        if *rv == version {
            false
        } else {
            *rv = version.to_string();
            true
        }
    };
    if changed {
        pipe_client::send_poll_settings();
    }
}

pub fn ready_version() -> String {
    ready_version_store().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn preview_badge(version: &str) -> Value {
    let trimmed = version.trim();
    static BADGE_RE: OnceLock<Regex> = OnceLock::new();
    let re = BADGE_RE.get_or_init(|| Regex::new(r"^[0-9A-Za-z.\-]{1,32}$").unwrap());
    if !trimmed.is_empty() && !re.is_match(trimmed) {
        return json!({ "ok": false, "message": locales::message("update.badVersion", &[]) });
    }
    set_ready(trimmed);
    write_update_debug(&format!(
        "sdk: badge {}",
        if !trimmed.is_empty() {
            format!("shows {trimmed}")
        } else {
            "cleared".into()
        }
    ));
    json!({ "ok": true, "updateReady": trimmed })
}

pub fn show_badge(status: &Value) {
    if status.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let ready = status.get("updateAvailable").and_then(Value::as_bool) == Some(true)
        || status.get("repairRequired").and_then(Value::as_bool) == Some(true);
    let version = if ready {
        status.get("latestVersion").and_then(Value::as_str).unwrap_or("")
    } else {
        ""
    };
    if version != ready_version() {
        write_update_debug(&format!(
            "update check: badge {}",
            if !version.is_empty() {
                format!("shows {version}")
            } else {
                "cleared".into()
            }
        ));
    }
    set_ready(version);
}

pub fn start_polling() {
    let _g = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
    if POLL_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    POLL_STOP.store(false, Ordering::Relaxed);
    let _ = std::thread::Builder::new()
        .name("update-poller".into())
        .spawn(|| {
            while !POLL_STOP.load(Ordering::Relaxed) && !state().is_shutdown() {
                for _ in 0..POLL_INTERVAL_SECS {
                    if POLL_STOP.load(Ordering::Relaxed) || state().is_shutdown() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                poll_updates_once();
            }
        });
}

pub fn stop_polling() {
    let _g = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
    POLL_STOP.store(true, Ordering::Relaxed);
    POLL_STARTED.store(false, Ordering::SeqCst);
}

fn poll_updates_once() {
    if POLL_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let should_skip = {
        let uc = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
        POLL_STOP.load(Ordering::Relaxed) || uc.update_apply_in_progress
    };
    if !should_skip {
        let status = get_auto_update_status(true);
        if status.get("ok").and_then(Value::as_bool) != Some(true) {
            let msg = status.get("message").and_then(Value::as_str).unwrap_or("");
            write_update_debug(&format!("periodic update check failed: {msg}"));
        } else {
            show_badge(&status);
            clear_stale_update_folders();
        }
    }
    POLL_RUNNING.store(false, Ordering::SeqCst);
}

pub fn get_auto_update_status(manual: bool) -> Value {
    let settings = config::read_settings_raw();
    let mut status = get_update_status(manual);
    let mut prompt = false;
    let ok = status.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let avail = status.get("updateAvailable").and_then(Value::as_bool).unwrap_or(false)
        || status.get("repairRequired").and_then(Value::as_bool).unwrap_or(false);
    let latest = status
        .get("latestVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ok && avail && !latest.trim().is_empty() {
        let dismissed_raw = settings
            .get("lastUpdatePromptVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let dismissed = if dismissed_raw.is_empty() {
            String::new()
        } else {
            normalize_version(dismissed_raw).unwrap_or_default()
        };
        prompt = dismissed != latest;
    }
    if let Some(obj) = status.as_object_mut() {
        obj.insert("prompt".into(), Value::Bool(prompt));
    }
    status
}

pub fn get_startup_update_status() -> Value {
    let already_claimed = {
        let mut uc = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
        let prev = uc.startup_update_checked;
        uc.startup_update_checked = true;
        prev
    };
    write_update_debug(&format!(
        "GetStartupUpdateStatus invoked (alreadyChecked={already_claimed} admin={})",
        win32::is_admin()
    ));
    if already_claimed {
        write_update_debug("returning alreadyChecked");
        return json!({
            "ok": true,
            "prompt": false,
            "startupCheck": true,
            "alreadyChecked": true,
            "message": locales::message("update.startupUpdateCheckAlreadyRan", &[]),
        });
    }

    let mut status = get_update_status(false);
    let ok = status.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let avail = status.get("updateAvailable").and_then(Value::as_bool).unwrap_or(false)
        || status.get("repairRequired").and_then(Value::as_bool).unwrap_or(false);
    let has_latest = status
        .get("latestVersion")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let mut prompt = ok && avail && has_latest;
    if prompt
        && let Some(suppress) = startup_update_suppressed_because()
    {
        prompt = false;
        if let Some(obj) = status.as_object_mut() {
            obj.insert("message".into(), Value::String(suppress.clone()));
        }
        write_update_debug(&format!("automatic startup update suppressed: {suppress}"));
    }
    if let Some(obj) = status.as_object_mut() {
        obj.insert("startupCheck".into(), Value::Bool(true));
        obj.insert("admin".into(), Value::Bool(win32::is_admin()));
        obj.insert("prompt".into(), Value::Bool(prompt));
    }
    state().update_check.lock().unwrap_or_else(|e| e.into_inner()).startup_update_pending = prompt;
    let mut brief = status.clone();
    if let Some(obj) = brief.as_object_mut() {
        obj.remove("releaseNotes");
    }
    write_update_debug(&format!("startup-check result: {brief}"));
    status
}

fn startup_update_suppressed_because() -> Option<String> {
    if win32::window_with_title_exists(WINDOW_LAYOUT_UPDATE_TITLE) {
        return Some(locales::message("update.updateWindowAlreadyOpen", &[]));
    }
    let path = latest_result_path();
    let text = fs::read_to_string(&path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    if data.get("ok").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let finished_utc = data
        .get("finishedAt")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| {
            fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(DateTime::<Utc>::from)
        })?;
    if (Utc::now() - finished_utc).num_seconds() >= FAILURE_QUIET_SECS {
        return None;
    }
    Some(locales::message("update.autoUpdatesPaused", &[]))
}

pub fn update_settings_fields<F: FnOnce(&mut Map<String, Value>)>(mutate: F) -> Result<(), String> {
    crate::settings::store::with_gate(|| {
        let path = config::get_settings_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut map = config::read_settings_raw();
        mutate(&mut map);
        let body = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
        config::write_utf8(&path, &body).map_err(|e| e.to_string())
    })
}

pub fn set_update_prompt_dismissed(version: &str) -> Result<Value, String> {
    if version.trim().is_empty() {
        return Err(locales::message("update.missingUpdateVersion", &[]));
    }
    let normalized = normalize_version(version)?;
    let n_clone = normalized.clone();
    update_settings_fields(|s| {
        s.insert("lastUpdatePromptVersion".into(), Value::String(n_clone));
    })?;
    Ok(json!({ "ok": true, "version": normalized }))
}

pub fn install_result_path(attempt_id: Option<&str>) -> PathBuf {
    let fname = windows_env::update_file(TEMP_LAYOUT_UPDATE_RESULT_FILE, attempt_id.unwrap_or(""))
        .unwrap_or_else(|_| TEMP_LAYOUT_UPDATE_RESULT_FILE.into());
    constants::log_dir().join(fname)
}

pub fn install_pid_path(attempt_id: Option<&str>) -> PathBuf {
    let fname = windows_env::update_file(TEMP_LAYOUT_UPDATE_PID_FILE, attempt_id.unwrap_or(""))
        .unwrap_or_else(|_| TEMP_LAYOUT_UPDATE_PID_FILE.into());
    constants::log_dir().join(fname)
}

pub fn attempt_path() -> PathBuf {
    constants::log_dir().join(TEMP_LAYOUT_UPDATE_ATTEMPT_FILE)
}

pub fn read_install_attempt() -> Option<String> {
    let text = fs::read_to_string(attempt_path()).ok()?;
    let id = text.trim();
    if windows_env::valid_attempt(id) {
        Some(id.to_string())
    } else {
        None
    }
}

fn write_install_attempt(id: Option<&str>) -> Result<(), String> {
    let path = attempt_path();
    let Some(val) = id else {
        let _ = fs::remove_file(&path);
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!(
        "{}.{}",
        path.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = fs::write(&tmp, val.as_bytes())
        .and_then(|_| win32::move_file_replace(&tmp, &path))
        .map_err(|e| e.to_string());
    let _ = fs::remove_file(&tmp);
    res
}

fn latest_result_path() -> PathBuf {
    let legacy = install_result_path(None);
    let Some(attempt_id) = read_install_attempt() else {
        return legacy;
    };
    let scoped = install_result_path(Some(&attempt_id));
    if legacy.is_file() {
        let leg_m = fs::metadata(&legacy).and_then(|m| m.modified()).ok();
        let sc_m = fs::metadata(&scoped).and_then(|m| m.modified()).ok();
        if !scoped.is_file() || leg_m > sc_m {
            return legacy;
        }
    }
    scoped
}

pub fn get_install_result(attempt_id: Option<&str>) -> Value {
    let installed = get_installed_version_result()
        .and_then(|v| normalize_version(&v))
        .unwrap_or_default();
    let mut result = json!({
        "ok": true,
        "present": false,
        "installedVersion": installed,
        "releaseUrl": release_page(),
    });
    let clean_attempt = attempt_id.filter(|s| !s.is_empty());
    if let Some(aid) = clean_attempt
        && !windows_env::valid_attempt(aid)
    {
        return result;
    }
    let path = match clean_attempt {
        Some(aid) => install_result_path(Some(aid)),
        None => latest_result_path(),
    };
    if !path.is_file() {
        return result;
    }
    match fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        Some(data) => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("present".into(), Value::Bool(true));
                obj.insert(
                    "installOk".into(),
                    Value::Bool(data.get("ok").and_then(Value::as_bool).unwrap_or(false)),
                );
                obj.insert(
                    "stage".into(),
                    Value::String(data.get("stage").and_then(Value::as_str).unwrap_or("").into()),
                );
                obj.insert(
                    "message".into(),
                    Value::String(data.get("message").and_then(Value::as_str).unwrap_or("").into()),
                );
                obj.insert(
                    "version".into(),
                    Value::String(data.get("version").and_then(Value::as_str).unwrap_or("").into()),
                );
                obj.insert(
                    "finishedAt".into(),
                    Value::String(data.get("finishedAt").and_then(Value::as_str).unwrap_or("").into()),
                );
                obj.insert(
                    "releaseUrl".into(),
                    Value::String(
                        data.get("releaseUrl")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(release_page),
                    ),
                );
                obj.insert(
                    "seen".into(),
                    Value::Bool(data.get("seen").and_then(Value::as_bool).unwrap_or(false)),
                );
            }
        }
        None => write_update_debug("install-result unreadable"),
    }
    result
}

pub fn mark_install_result_seen(attempt_id: Option<&str>) -> Value {
    let clean_attempt = attempt_id.filter(|s| !s.is_empty());
    if let Some(aid) = clean_attempt
        && !windows_env::valid_attempt(aid)
    {
        return json!({ "ok": false });
    }
    let path = match clean_attempt {
        Some(aid) => install_result_path(Some(aid)),
        None => latest_result_path(),
    };
    if !path.is_file() {
        return json!({ "ok": true, "present": false });
    }
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return json!({ "ok": false, "message": e.to_string() }),
    };
    let mut data: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "message": e.to_string() }),
    };
    if let Some(obj) = data.as_object_mut() {
        obj.insert("seen".into(), Value::Bool(true));
    }
    let out = format!(
        "{}\n",
        serde_json::to_string_pretty(&data).unwrap_or_else(|_| "{}".into())
    );
    match replaykit_shared::win32_common::write_file_atomic(&path, out.as_bytes()) {
        Ok(()) => json!({ "ok": true, "present": true }),
        Err(e) => json!({ "ok": false, "message": e.to_string() }),
    }
}

fn clear_install_result() -> Option<String> {
    let path = install_result_path(None);
    let previous = fs::read_to_string(&path).ok();
    let _ = fs::remove_file(install_pid_path(None));
    let _ = fs::remove_file(&path);
    previous
}

fn restore_install_result(previous: Option<&str>) {
    let Some(prev) = previous else { return };
    let path = install_result_path(None);
    if let Ok(mut f) = OpenOptions::new().write(true).create_new(true).open(&path) {
        let _ = f.write_all(prev.as_bytes());
    }
}

fn own_temp_folders() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn create_own_temp_folder(path: &Path) -> Result<(), String> {
    let _g = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        own_temp_folders().lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_ascii_lowercase());
    }
    Ok(())
}

fn remove_own_temp_folder(path: &Path) {
    let _ = fs::remove_dir_all(path);
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        own_temp_folders().lock().unwrap_or_else(|e| e.into_inner()).remove(&name.to_ascii_lowercase());
    }
}

// copies OBSReplayKit.exe, replaykit_helper.dll and icon into a temp folder so the update window outlives updates (WebView2Loader is statically linked)
fn update_window_executable() -> PathBuf {
    let source = process_host::helper_executable();
    let helper_root = constants::helper_root();
    let dir = constants::temp_root().join(format!(
        "{UPDATE_WINDOW_FOLDER_PREFIX}{}",
        uuid::Uuid::new_v4().simple()
    ));
    let copy = dir.join("OBSReplayKit-update.exe");
    let res = (|| -> Result<(), String> {
        create_own_temp_folder(&dir)?;
        fs::copy(&source, &copy).map_err(|e| e.to_string())?;
        let dll_src = helper_root.join("replaykit_helper.dll");
        if dll_src.is_file() {
            fs::copy(&dll_src, dir.join("replaykit_helper.dll")).map_err(|e| e.to_string())?;
        }
        let icon = constants::obs_icon_path();
        if icon.is_file()
            && let Some(fname) = icon.file_name()
        {
            let _ = fs::copy(&icon, dir.join(fname));
        }
        Ok(())
    })();
    match res {
        Ok(()) => copy,
        Err(e) => {
            remove_own_temp_folder(&dir);
            write_update_debug(&format!(
                "update window copy failed, opening it from the helper folder: {e}"
            ));
            source
        }
    }
}

fn resolve_theme_bg_hex() -> String {
    if let Some(colorref) = crate::hooks::window_bg_colorref() {
        let r = colorref & 0xFF;
        let g = (colorref >> 8) & 0xFF;
        let b = (colorref >> 16) & 0xFF;
        return format!("#{r:02X}{g:02X}{b:02X}");
    }
    let raw = config::read_settings_raw();
    let theme = raw.get("theme").and_then(Value::as_str).unwrap_or("default");
    match theme.to_ascii_lowercase().as_str() {
        "obs-darker" => "#14161B".into(),
        "obs-black" => "#0A0B0F".into(),
        "medal" => "#09090B".into(),
        "discord" => "#1E1F22".into(),
        "light" => "#F2F3F5".into(),
        "custom" => raw
            .get("themeCustom")
            .and_then(|c| c.get("bg"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with('#') && s.len() == 7)
            .unwrap_or("#1D1F26")
            .to_string(),
        other if other.starts_with("user/") => {
            let name = other.trim_start_matches("user/");
            let safe_stem = !name.is_empty()
                && !name.contains(['/', '\\', ':', '.'])
                && Path::new(name).file_stem().and_then(|s| s.to_str()) == Some(name);
            if !safe_stem {
                return "#1D1F26".into();
            }
            let p = constants::user_themes_dir().join(format!("{name}.json"));
            if replaykit_shared::win32_common::is_reparse_point(&p) {
                return "#1D1F26".into();
            }
            fs::read_to_string(&p)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| v.get("bg").and_then(Value::as_str).map(ToOwned::to_owned))
                .filter(|s| s.starts_with('#') && s.len() == 7)
                .unwrap_or_else(|| "#1D1F26".into())
        }
        _ => "#1D1F26".into(),
    }
}

pub fn open_update_prompt_window_json(version: &str) -> Value {
    if win32::window_with_title_exists(WINDOW_LAYOUT_UPDATE_TITLE) {
        win32::focus_window_by_exact_title(WINDOW_LAYOUT_UPDATE_TITLE);
        write_update_debug("update window already open; focused it instead of opening another");
        return json!({ "ok": true, "alreadyOpen": true });
    }
    let exe = update_window_executable();
    let mut arg_list: Vec<String> = vec!["--update-window".into()];
    if !version.trim().is_empty() {
        arg_list.push("-Version".into());
        arg_list.push(version.to_string());
    }
    let bg = resolve_theme_bg_hex();
    if !bg.is_empty() {
        arg_list.push("-BgColor".into());
        arg_list.push(bg);
    }
    let refs: Vec<&str> = arg_list.iter().map(String::as_str).collect();
    let cmd_line = format!(
        "{} {}",
        process_args::quote(&exe.to_string_lossy()),
        process_args::join(&refs)
    );
    let pid = win32::spawn_detached(&cmd_line, Some(&constants::temp_root()));
    if pid == 0 {
        let msg = locales::message("update.spawndetachedReturned0ForTheUpdate", &[]);
        write_update_debug(&format!("update window spawn failed: {msg}"));
        return json!({
            "ok": false,
            "message": locales::message("update.couldNotOpenTheUpdateWindow", &[("error", msg)]),
        });
    }
    write_update_debug(&format!("update window spawned detached pid={pid}"));
    json!({ "ok": true, "processId": pid })
}

pub fn assert_safe_update_temp(path: &Path) -> Result<(), String> {
    let root = constants::temp_root()
        .to_string_lossy()
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let full = path
        .to_string_lossy()
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    static DIR_RE: OnceLock<Regex> = OnceLock::new();
    let re = DIR_RE.get_or_init(|| {
        Regex::new(&format!(
            "(?i)^{}[a-f0-9]{{32}}$",
            regex::escape(TEMP_LAYOUT_UPDATE_FOLDER_PREFIX)
        ))
        .unwrap()
    });
    if !re.is_match(name) {
        return Err(locales::message("update.updateTempFolderNameIsInvalid", &[]));
    }
    let prefix = format!("{root}\\");
    if !full.starts_with(&prefix) {
        return Err(locales::message("update.updateTempFolderResolvedOutsideTemp", &[]));
    }
    Ok(())
}

pub fn clear_stale_update_folders() {
    let root = constants::temp_root();
    if !root.is_dir() {
        return;
    }
    let _g = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
    let own = own_temp_folders().lock().unwrap_or_else(|e| e.into_inner()).clone();
    static STALE_RE: OnceLock<Regex> = OnceLock::new();
    let re = STALE_RE.get_or_init(|| {
        Regex::new(&format!(
            "(?i)^({}|watchdog-|{})[a-f0-9]{{32}}$",
            regex::escape(TEMP_LAYOUT_UPDATE_FOLDER_PREFIX),
            regex::escape(UPDATE_WINDOW_FOLDER_PREFIX),
        ))
        .unwrap()
    });
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if own.contains(&name.to_ascii_lowercase()) || !re.is_match(name) {
            continue;
        }
        // try deleting exes and dlls first so a folder still held by a running process stays intact
        let mut locked = false;
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                let fp = f.path();
                if let Some(ext) = fp.extension().and_then(|s| s.to_str())
                    && (ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"))
                    && fs::remove_file(&fp).is_err()
                {
                    locked = true;
                    break;
                }
            }
        }
        if !locked {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

pub fn create_update_temp(attempt_id: Option<&str>) -> Result<PathBuf, String> {
    let aid = match attempt_id {
        Some(id) => id.to_string(),
        None => uuid::Uuid::new_v4().simple().to_string(),
    };
    let path = windows_env::update_directory(&aid)?;
    assert_safe_update_temp(&path)?;
    create_own_temp_folder(&path)?;
    Ok(path)
}

struct ProgressState {
    stage: String,
    done: u64,
    total: u64,
    start: Instant,
}

fn progress_gate() -> &'static Mutex<ProgressState> {
    static PG: OnceLock<Mutex<ProgressState>> = OnceLock::new();
    PG.get_or_init(|| {
        Mutex::new(ProgressState {
            stage: String::new(),
            done: 0,
            total: 0,
            start: Instant::now(),
        })
    })
}

pub fn set_progress_stage(stage: &str) {
    let mut p = progress_gate().lock().unwrap_or_else(|e| e.into_inner());
    p.stage = stage.to_string();
    p.done = 0;
    p.total = 0;
    p.start = Instant::now();
}

fn set_progress_bytes(done: u64, total: u64) {
    let mut p = progress_gate().lock().unwrap_or_else(|e| e.into_inner());
    p.done = done;
    p.total = total;
}

pub fn get_progress() -> Value {
    let p = progress_gate().lock().unwrap_or_else(|e| e.into_inner());
    let secs = p.start.elapsed().as_secs_f64().max(0.001);
    let bps = if p.done > 0 { p.done as f64 / secs } else { 0.0 };
    json!({
        "ok": true,
        "stage": p.stage,
        "done": p.done,
        "total": p.total,
        "bytesPerSecond": bps,
    })
}

pub fn save_url_file(url: &str, path: &Path, report: bool) -> Result<(), String> {
    let (host, port, pq) = validate_github_download_url(url)?;
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let limit: u64 = if fname.eq_ignore_ascii_case(CHECKSUMS_ASSET) {
        64 * 1024
    } else {
        128 * 1024 * 1024
    };
    let temp = PathBuf::from(format!("{}.part", path.to_string_lossy()));

    let res = (|| -> Result<(), String> {
        let wa = wide("OBSReplayKit-Updater");
        let session = WinHttpGuard(unsafe {
            WinHttpOpen(
                PCWSTR(wa.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        });
        if session.0.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let timeout_ms = 180_000;
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        }
        let wh = wide(&host);
        let conn = WinHttpGuard(unsafe { WinHttpConnect(session.0, PCWSTR(wh.as_ptr()), port, 0) });
        if conn.0.is_null() {
            return Err(format!("WinHttpConnect failed for {host}"));
        }
        let wg = wide("GET");
        let wp = wide(&pq);
        let req = WinHttpGuard(unsafe {
            WinHttpOpenRequest(
                conn.0,
                PCWSTR(wg.as_ptr()),
                PCWSTR(wp.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        });
        if req.0.is_null() {
            return Err("WinHttpOpenRequest failed".into());
        }
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP.to_ne_bytes();
        unsafe {
            let _ = WinHttpSetOption(
                Some(req.0 as *const c_void),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy),
            );
        }
        if unsafe { WinHttpSendRequest(req.0, None, None, 0, 0, 0) }.is_err() {
            return Err("WinHttpSendRequest failed".into());
        }
        if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
            return Err("WinHttpReceiveResponse failed".into());
        }

        let mut status = 0u32;
        let mut slen = 4u32;
        unsafe {
            let _ = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut c_void),
                &mut slen,
                std::ptr::null_mut(),
            );
        }
        if !(200..300).contains(&status) {
            return Err(format!("HTTP {status} downloading update file"));
        }

        // confirm final redirected url remained on https
        let mut url_len = 0u32;
        let _ = unsafe { WinHttpQueryOption(req.0, WINHTTP_OPTION_URL, None, &mut url_len) };
        if url_len >= 2 {
            let mut ubuf = vec![0u16; (url_len as usize).div_ceil(2)];
            let mut actual = (ubuf.len() * 2) as u32;
            if unsafe {
                WinHttpQueryOption(
                    req.0,
                    WINHTTP_OPTION_URL,
                    Some(ubuf.as_mut_ptr() as *mut c_void),
                    &mut actual,
                )
            }
            .is_ok()
            {
                let final_url = win32::from_wide_null(&ubuf);
                if !final_url.to_ascii_lowercase().starts_with("https://") {
                    return Err(locales::message("update.updateDownloadRedirectedOutsideHttps", &[]));
                }
            }
        }

        let mut cl_buf = [0u16; 64];
        let mut cl_bytes = (cl_buf.len() * 2) as u32;
        let expected: u64 = if unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH,
                PCWSTR::null(),
                Some(cl_buf.as_mut_ptr() as *mut c_void),
                &mut cl_bytes,
                std::ptr::null_mut(),
            )
        }
        .is_ok()
        {
            win32::from_wide_null(&cl_buf).trim().parse::<u64>().unwrap_or(0)
        } else {
            0
        };
        if expected > limit {
            return Err(locales::message("update.updateDownloadExceedsTheSizeLimit", &[]));
        }
        if report {
            set_progress_bytes(0, expected);
        }

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 81920];
        let mut total = 0u64;
        loop {
            let mut avail = 0u32;
            if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() {
                return Err("WinHttpQueryDataAvailable failed".into());
            }
            if avail == 0 {
                break;
            }
            let want = (avail as usize).min(buf.len()) as u32;
            let mut got = 0u32;
            if unsafe { WinHttpReadData(req.0, buf.as_mut_ptr() as *mut c_void, want, &mut got) }.is_err() {
                return Err("WinHttpReadData failed".into());
            }
            if got == 0 {
                break;
            }
            total += got as u64;
            if total > limit {
                return Err(locales::message("update.updateDownloadExceedsTheSizeLimit", &[]));
            }
            file.write_all(&buf[..got as usize]).map_err(|e| e.to_string())?;
            if report {
                set_progress_bytes(total, expected);
            }
        }
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&temp, path).map_err(|e| e.to_string())
    })();

    let _ = fs::remove_file(&temp);
    res
}

pub fn parse_checksums(text: &str) -> HashMap<String, String> {
    static SUM_RE: OnceLock<Regex> = OnceLock::new();
    let re = SUM_RE.get_or_init(|| Regex::new(r"^([a-fA-F0-9]{64})\s+\*?(.+)$").unwrap());
    let mut map = HashMap::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(caps) = re.captures(line) {
            let hash = caps[1].to_ascii_uppercase();
            let file = caps[2].trim().to_ascii_lowercase();
            map.insert(file, hash);
        }
    }
    map
}

pub fn verify_sha256(file_path: &Path, expected_hash: &str) -> bool {
    windows_env::sha256_file_hex(file_path)
        .map(|actual| actual.eq_ignore_ascii_case(expected_hash))
        .unwrap_or(false)
}

fn get_update_obs_path() -> String {
    for (_, path) in win32::find_obs_processes() {
        if !constants::is_role_host(&path) {
            return path.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn start_update_watchdog(
    installer_pid: u32,
    obs_path: &str,
    target_version: &str,
    release_url: &str,
    attempt_id: &str,
) -> u32 {
    let source = process_host::helper_executable();
    let helper_root = constants::helper_root();
    let watchdog_dir = constants::temp_root().join(format!("watchdog-{}", uuid::Uuid::new_v4().simple()));
    let watchdog_exe = watchdog_dir.join("OBSReplayKit-watchdog.exe");
    let copy_res = (|| -> Result<(), String> {
        create_own_temp_folder(&watchdog_dir)?;
        fs::copy(&source, &watchdog_exe).map_err(|e| e.to_string())?;
        let dll_src = helper_root.join("replaykit_helper.dll");
        if dll_src.is_file() {
            fs::copy(&dll_src, watchdog_dir.join("replaykit_helper.dll")).map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    if let Err(e) = copy_res {
        remove_own_temp_folder(&watchdog_dir);
        write_update_debug(&format!("update watchdog copy failed: {e}"));
        return 0;
    }

    let lpid_s = installer_pid.to_string();
    let pid_file = install_pid_path(Some(attempt_id)).to_string_lossy().into_owned();
    let res_file = install_result_path(Some(attempt_id)).to_string_lossy().into_owned();
    let leg_pid = install_pid_path(None).to_string_lossy().into_owned();
    let leg_res = install_result_path(None).to_string_lossy().into_owned();
    let args = [
        "--update-watchdog",
        "-LauncherPid",
        &lpid_s,
        "-PidFile",
        &pid_file,
        "-Result",
        &res_file,
        "-LegacyPidFile",
        &leg_pid,
        "-LegacyResult",
        &leg_res,
        "-ObsPath",
        obs_path,
        "-TargetVersion",
        target_version,
        "-ReleaseUrl",
        release_url,
    ];
    let cmd_line = format!(
        "{} {}",
        process_args::quote(&watchdog_exe.to_string_lossy()),
        process_args::join(&args)
    );
    let pid = win32::spawn_detached(&cmd_line, Some(&constants::log_dir()));
    if pid > 0 {
        write_update_debug(&format!(
            "update watchdog started (pid={pid}, watching installer {installer_pid})"
        ));
    } else {
        remove_own_temp_folder(&watchdog_dir);
        write_update_debug(
            "update watchdog failed to start; a mid-install abort will not self-recover",
        );
    }
    pid
}

pub fn shell_execute_runas(exe: &Path, args: &str, workdir: &Path, show_cmd: i32) -> Result<u32, String> {
    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params = wide(args);
    let dir = wide(&workdir.to_string_lossy());
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: show_cmd,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut sei).map_err(|e| e.to_string())?;
        let pid = if !sei.hProcess.is_invalid() {
            let p = GetProcessId(sei.hProcess);
            let _ = CloseHandle(sei.hProcess);
            p
        } else {
            0
        };
        Ok(pid)
    }
}

static LAUNCHER_PID: AtomicU32 = AtomicU32::new(0);
static WATCHDOG_PID: AtomicU32 = AtomicU32::new(0);

fn handoff_deadline() -> &'static Mutex<Option<Instant>> {
    static DL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    DL.get_or_init(|| Mutex::new(None))
}

fn start_updater(
    installer_path: &Path,
    temp_dir: &Path,
    target_version: &str,
    release_url: &str,
    attempt_id: &str,
) -> Result<u32, String> {
    let obs_path = get_update_obs_path();
    let wait_pid = std::process::id();
    let mut arg_list: Vec<String> = vec![
        "--update".into(),
        "--start-delay-ms".into(),
        "1200".into(),
        "--attempt-id".into(),
        attempt_id.to_string(),
        "--release-url".into(),
        release_url.to_string(),
    ];
    if !obs_path.trim().is_empty() {
        arg_list.push("--relaunch-obs".into());
        arg_list.push(obs_path.clone());
    }
    if wait_pid > 0 {
        arg_list.push("--wait-pid".into());
        arg_list.push(wait_pid.to_string());
    }
    let refs: Vec<&str> = arg_list.iter().map(String::as_str).collect();
    let joined = process_args::join(&refs);

    let pid = if win32::is_admin() {
        let cmd_line = format!("{} {joined}", process_args::quote(&installer_path.to_string_lossy()));
        write_update_debug(&format!("StartUpdater (admin, detached): {cmd_line}"));
        let p = win32::spawn_detached(&cmd_line, Some(temp_dir));
        if p == 0 {
            return Err(locales::message("update.spawndetachedReturned0ForInstaller", &[]));
        }
        p
    } else {
        write_update_debug(&format!(
            "StartUpdater (non-admin, runas): {}",
            installer_path.display()
        ));
        let p = shell_execute_runas(installer_path, &joined, temp_dir, SW_HIDE.0)?;
        if p == 0 {
            return Err(locales::message("update.theInstallerDidNotStart", &[]));
        }
        p
    };

    let wp = start_update_watchdog(pid, &obs_path, target_version, release_url, attempt_id);
    WATCHDOG_PID.store(wp, Ordering::Relaxed);
    Ok(pid)
}

pub fn download_verified_installer(
    release: &ReleaseInfo,
    temp_dir: &Path,
    incomplete_hint: &str,
) -> Result<PathBuf, String> {
    let res = (|| -> Result<PathBuf, String> {
        if release.checksums_url.trim().is_empty() {
            return Err(locales::message(
                "update.theReleaseIsMissingFile",
                &[("file", CHECKSUMS_ASSET.into())],
            ));
        }
        let installer_path = temp_dir.join(INSTALLER_ASSET);
        let checksums_path = temp_dir.join(CHECKSUMS_ASSET);
        set_progress_stage("download");
        save_url_file(&release.installer_url, &installer_path, true)?;
        save_url_file(&release.checksums_url, &checksums_path, false)?;
        set_progress_stage("verify");

        let checksums_text = fs::read_to_string(&checksums_path).map_err(|e| e.to_string())?;
        let checksums = parse_checksums(&checksums_text);
        let expected_hash = checksums
            .get(&INSTALLER_ASSET.to_ascii_lowercase())
            .ok_or_else(|| {
                locales::message(
                    "update.checksumFileHasNoHashFor",
                    &[
                        ("checksums", CHECKSUMS_ASSET.into()),
                        ("file", INSTALLER_ASSET.into()),
                    ],
                )
            })?;
        if !verify_sha256(&installer_path, expected_hash) {
            return Err(locales::message("update.downloadedInstallerHashDidNotMatch", &[]));
        }
        let bytes = fs::metadata(&installer_path).map(|m| m.len()).unwrap_or(0);
        if bytes < MIN_INSTALLER_BYTES {
            let msg = format!(
                "{}{incomplete_hint}",
                locales::message(
                    "update.theVersionInstallerIsIncompleteSize",
                    &[
                        ("version", release.latest_version.clone()),
                        ("size", (bytes / (1024 * 1024)).to_string()),
                    ],
                )
            );
            return Err(msg);
        }
        Ok(installer_path)
    })();
    if res.is_err() {
        let _ = fs::remove_dir_all(temp_dir);
    }
    res
}

fn installer_running() -> bool {
    let attempt_id = read_install_attempt();
    let mut worker_pid = watchdog::read_pid(&install_pid_path(attempt_id.as_deref()));
    if worker_pid == 0
        && (attempt_id.is_none() || !install_result_path(attempt_id.as_deref()).is_file())
    {
        worker_pid = watchdog::read_pid(&install_pid_path(None));
    }
    let handing_off = if let Some(ref aid) = attempt_id
        && worker_pid == 0
        && !install_result_path(Some(aid)).is_file()
        && let Ok(meta) = fs::metadata(attempt_path())
        && let Ok(mtime) = meta.modified()
    {
        SystemTime::now().duration_since(mtime).unwrap_or_default() < Duration::from_secs(45)
    } else {
        false
    };
    let lpid = LAUNCHER_PID.load(Ordering::Relaxed);
    let wpid = WATCHDOG_PID.load(Ordering::Relaxed);
    let in_handoff_window = handoff_deadline()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|dl| Instant::now() < dl);

    (worker_pid > 0 && watchdog::is_running(worker_pid))
        || (wpid > 0 && watchdog::is_running(wpid))
        || handing_off
        || (lpid > 0
            && (watchdog::is_running(lpid)
                || (!install_result_path(attempt_id.as_deref()).is_file() && in_handoff_window)))
}

pub fn apply_update(automatic: bool) -> Value {
    {
        let mut uc = state().update_check.lock().unwrap_or_else(|e| e.into_inner());
        if uc.update_apply_in_progress || installer_running() {
            return json!({
                "ok": false,
                "message": locales::message("update.anUpdateIsAlreadyBeingApplied", &[]),
            });
        }
        uc.update_apply_in_progress = true;
    }

    let mut release_url = release_page();
    let outcome = (|| -> Result<Value, String> {
        if automatic
            && let Some(suppress) = startup_update_suppressed_because()
        {
            return Ok(json!({ "ok": true, "installing": false, "message": suppress }));
        }
        let installed = normalize_version(&get_installed_version_result()?)?;
        let latest = get_latest_release(false).map_err(|e| e.to_string())?;
        if !latest.html_url.trim().is_empty() {
            release_url = latest.html_url.clone();
        }
        let comparison = compare_version(&installed, &latest.latest_version)?;
        let repair_required = comparison == 0 && needs_repair(&installed);
        if comparison > 0 || (comparison == 0 && !repair_required) {
            return Ok(json!({
                "ok": true,
                "updateAvailable": false,
                "installedVersion": installed,
                "latestVersion": latest.latest_version,
                "releaseUrl": release_url,
                "message": locales::message("update.replaykitIsAlreadyUpToDate", &[]),
            }));
        }
        if latest.checksums_url.trim().is_empty() {
            return Err(locales::message(
                "update.latestReleaseIsMissingFile",
                &[("file", CHECKSUMS_ASSET.into())],
            ));
        }

        let attempt_id = uuid::Uuid::new_v4().simple().to_string();
        let temp_dir = create_update_temp(Some(&attempt_id))?;
        let previous_attempt = read_install_attempt();
        let mut previous_result: Option<String> = None;

        let launch_res = (|| -> Result<u32, String> {
            let hint = format!(" {}", locales::message("update.obsWasLeftRunningTryAgain", &[]));
            let installer_path = download_verified_installer(&latest, &temp_dir, &hint)?;
            previous_result = clear_install_result();
            write_install_attempt(Some(&attempt_id))?;
            set_progress_stage("install");
            let pid = start_updater(
                &installer_path,
                &temp_dir,
                &latest.latest_version,
                &release_url,
                &attempt_id,
            )?;
            LAUNCHER_PID.store(pid, Ordering::Relaxed);
            *handoff_deadline().lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + Duration::from_secs(45));
            Ok(pid)
        })();

        let pid = match launch_res {
            Ok(p) => p,
            Err(e) => {
                restore_install_result(previous_result.as_deref());
                if read_install_attempt().as_deref() == Some(attempt_id.as_str()) {
                    let _ = write_install_attempt(previous_attempt.as_deref());
                }
                let _ = fs::remove_dir_all(&temp_dir);
                return Err(e);
            }
        };

        Ok(json!({
            "ok": true,
            "updateAvailable": comparison < 0,
            "repairRequired": repair_required,
            "installing": true,
            "installedVersion": installed,
            "latestVersion": latest.latest_version,
            "releaseUrl": release_url,
            "processId": pid,
            "attemptId": attempt_id,
            "message": locales::message(
                "update.replaykitVersionIsInstallingObsWill",
                &[("version", latest.latest_version)],
            ),
        }))
    })();

    state().update_check.lock().unwrap_or_else(|e| e.into_inner()).update_apply_in_progress = false;
    match outcome {
        Ok(v) => v,
        Err(msg) => json!({ "ok": false, "message": msg, "releaseUrl": release_url }),
    }
}
