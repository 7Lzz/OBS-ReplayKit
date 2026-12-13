// HTTPS file downloader backed by WinHTTP with host allowlisting, redirect verification, size cap, timeout, and progress reporting
use crate::error::SetupError;
use crate::setup_locale;
use crate::win32;
use replaykit_shared::values::REPLAYKIT_REPO_PAGE;
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_FLAG_NUMBER64,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, PWSTR};

const INTERNET_SCHEME_HTTPS: i32 = 2;

// what every download of the setup names itself as
pub fn user_agent() -> String {
    format!("OBSReplayKit/1.0 (+{REPLAYKIT_REPO_PAGE})")
}

struct HInternet(*mut c_void);
impl Drop for HInternet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

struct ParsedUrl {
    host: String,
    port: u16,
    path_and_query: String,
}

fn validate_and_parse_url(
    url: &str,
    allowed_hosts: Option<&HashSet<String>>,
) -> Result<ParsedUrl, SetupError> {
    let wurl = win32::wide(url);
    let mut host_buf = vec![0u16; 512];
    let mut path_buf = vec![0u16; 4096];
    let mut extra_buf = vec![0u16; 4096];
    let mut user_buf = vec![0u16; 256];
    let mut pass_buf = vec![0u16; 256];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        lpszUserName: PWSTR(user_buf.as_mut_ptr()),
        dwUserNameLength: user_buf.len() as u32,
        lpszPassword: PWSTR(pass_buf.as_mut_ptr()),
        dwPasswordLength: pass_buf.len() as u32,
        ..Default::default()
    };
    let ok = unsafe { WinHttpCrackUrl(&wurl[..wurl.len() - 1], 0, &mut comps) };
    if ok.is_err()
        || comps.nScheme.0 != INTERNET_SCHEME_HTTPS
        || comps.dwUserNameLength > 0
        || comps.dwPasswordLength > 0
        || comps.dwHostNameLength == 0
    {
        return Err(SetupError::plain(setup_locale::message(
            "setup.downloadUrlIsNotTrusted",
            &[],
        )));
    }
    let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
    if let Some(allowed) = allowed_hosts {
        let matched = allowed.iter().any(|h| h.eq_ignore_ascii_case(&host));
        if !matched {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadUrlIsNotTrusted",
                &[],
            )));
        }
    }
    let path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
    let extra = String::from_utf16_lossy(&extra_buf[..comps.dwExtraInfoLength as usize]);
    let mut pq = format!("{path}{extra}");
    if pq.is_empty() {
        pq.push('/');
    }
    Ok(ParsedUrl {
        host,
        port: comps.nPort,
        path_and_query: pq,
    })
}

fn query_status_code(req: *mut c_void) -> Option<u32> {
    let mut code = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let mut idx = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut code as *mut u32 as *mut c_void),
            &mut size,
            &mut idx,
        )
        .ok()?;
    }
    Some(code)
}

fn query_content_length(req: *mut c_void) -> Option<i64> {
    let mut len = 0u64;
    let mut size = std::mem::size_of::<u64>() as u32;
    let mut idx = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER64,
            PCWSTR::null(),
            Some(&mut len as *mut u64 as *mut c_void),
            &mut size,
            &mut idx,
        )
        .ok()?;
    }
    i64::try_from(len).ok()
}

fn query_location_header(req: *mut c_void) -> Option<String> {
    let mut size = 0u32;
    let mut idx = 0u32;
    let _ = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            None,
            &mut size,
            &mut idx,
        )
    };
    if size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    let mut idx2 = 0u32;
    unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size,
            &mut idx2,
        )
        .ok()?;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn resolve_redirect_url(current: &ParsedUrl, location: &str) -> String {
    let loc = location.trim();
    if loc.starts_with("//") {
        format!("https:{loc}")
    } else if loc.starts_with('/') {
        if current.port != 443 && current.port != 0 {
            format!("https://{}:{}{loc}", current.host, current.port)
        } else {
            format!("https://{}{loc}", current.host)
        }
    } else if !loc.contains("://") {
        let base_dir = current
            .path_and_query
            .split('?')
            .next()
            .unwrap_or("/")
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or("");
        if current.port != 443 && current.port != 0 {
            format!("https://{}:{}{base_dir}/{loc}", current.host, current.port)
        } else {
            format!("https://{}{base_dir}/{loc}", current.host)
        }
    } else {
        loc.to_string()
    }
}

pub fn save(
    url: &str,
    path: &Path,
    limit: i64,
    timeout: Duration,
    expected_length: i64,
    mut progress: Option<&mut dyn FnMut(i64, i64)>,
    allowed_hosts: Option<&HashSet<String>>,
) -> Result<(), SetupError> {
    if limit <= 0 || expected_length < 0 || expected_length > limit {
        return Err(SetupError::plain(setup_locale::message(
            "setup.downloadExceedsTheSizeLimit",
            &[],
        )));
    }
    let deadline = Instant::now() + timeout;
    let wua = win32::wide(&user_agent());
    let session_raw = unsafe {
        WinHttpOpen(
            PCWSTR(wua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session_raw.is_null() {
        let err = std::io::Error::last_os_error().to_string();
        return Err(setup_locale::error(
            "setup.downloadConnectionFailed",
            &[("error", &err)],
        ));
    }
    let session = HInternet(session_raw);
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
    }

    let mut current_url = url.to_string();
    let mut hops = 0usize;
    let (_conn, req) = loop {
        if Instant::now() >= deadline {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadTimedOut",
                &[],
            )));
        }
        let parsed = validate_and_parse_url(&current_url, allowed_hosts)?;
        let whost = win32::wide(&parsed.host);
        let conn_raw = unsafe { WinHttpConnect(session.0, PCWSTR(whost.as_ptr()), parsed.port, 0) };
        if conn_raw.is_null() {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadRequestFailed",
                &[],
            )));
        }
        let conn = HInternet(conn_raw);
        let wverb = win32::wide("GET");
        let wpath = win32::wide(&parsed.path_and_query);
        let req_raw = unsafe {
            WinHttpOpenRequest(
                conn.0,
                PCWSTR(wverb.as_ptr()),
                PCWSTR(wpath.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if req_raw.is_null() {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadRequestFailed",
                &[],
            )));
        }
        let req = HInternet(req_raw);
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        unsafe {
            let _ = WinHttpSetOption(
                Some(req.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            );
        }
        let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().clamp(1, i32::MAX as u128) as i32;
        unsafe {
            let _ = WinHttpSetTimeouts(req.0, rem_ms, rem_ms, rem_ms, rem_ms);
        }
        unsafe {
            WinHttpSendRequest(req.0, None, None, 0, 0, 0).map_err(|_| {
                SetupError::plain(setup_locale::message("setup.downloadRequestFailed", &[]))
            })?;
            WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|_| {
                SetupError::plain(setup_locale::message("setup.downloadRequestFailed", &[]))
            })?;
        }
        let status = query_status_code(req.0).unwrap_or(0);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            hops += 1;
            if hops > 10 {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.downloadTooManyRedirects",
                    &[],
                )));
            }
            let Some(loc) = query_location_header(req.0) else {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.downloadRequestFailed",
                    &[],
                )));
            };
            current_url = resolve_redirect_url(&parsed, &loc);
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadHttpStatusError",
                &[("status", &status.to_string())],
            )));
        }
        break (conn, req);
    };

    let announced = query_content_length(req.0).unwrap_or(0);
    if announced > limit {
        return Err(SetupError::plain(setup_locale::message(
            "setup.downloadExceedsTheSizeLimit",
            &[],
        )));
    }
    if announced > 0 && expected_length > 0 && announced != expected_length {
        return Err(SetupError::plain(setup_locale::message(
            "setup.downloadSizeDoesNotMatchThe",
            &[],
        )));
    }
    let expected = if expected_length > 0 { expected_length } else { announced };

    let mut created = false;
    let mut complete = false;
    let res: Result<(), SetupError> = (|| {
        let mut destination = File::create_new(path)?;
        created = true;
        let mut buffer = vec![0u8; 81920];
        let mut total: i64 = 0;
        loop {
            if Instant::now() >= deadline {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.downloadTimedOut",
                    &[],
                )));
            }
            let mut avail = 0u32;
            unsafe {
                WinHttpQueryDataAvailable(req.0, &mut avail).map_err(|_| {
                    SetupError::plain(setup_locale::message("setup.downloadRequestFailed", &[]))
                })?;
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buffer.len()) as u32;
            let mut read = 0u32;
            unsafe {
                WinHttpReadData(req.0, buffer.as_mut_ptr() as *mut c_void, to_read, &mut read)
                    .map_err(|_| {
                        SetupError::plain(setup_locale::message("setup.downloadRequestFailed", &[]))
                    })?;
            }
            if read == 0 {
                break;
            }
            total += read as i64;
            if total > limit || (expected > 0 && total > expected) {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.downloadExceedsTheExpectedSize",
                    &[],
                )));
            }
            destination.write_all(&buffer[..read as usize])?;
            if let Some(ref mut cb) = progress {
                cb(total, expected);
            }
        }
        if Instant::now() >= deadline {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadTimedOut",
                &[],
            )));
        }
        if total == 0 || (expected > 0 && total != expected) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.downloadWasIncomplete",
                &[],
            )));
        }
        destination.sync_all()?;
        complete = true;
        Ok(())
    })();
    if created && !complete {
        let _ = fs::remove_file(path);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_https_credentials_and_host_allowlist() {
        let allowed: HashSet<String> = ["github.com", "objects.githubusercontent.com"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let ok = validate_and_parse_url("https://github.com/org/repo/file.zip", Some(&allowed)).unwrap();
        assert_eq!(ok.host, "github.com");
        assert_eq!(ok.path_and_query, "/org/repo/file.zip");
        assert!(validate_and_parse_url("http://github.com/file.zip", Some(&allowed)).is_err());
        assert!(validate_and_parse_url("https://user:pass@github.com/file.zip", Some(&allowed)).is_err());
        assert!(validate_and_parse_url("https://evil.example/file.zip", Some(&allowed)).is_err());
    }

    #[test]
    fn resolves_relative_and_protocol_relative_redirects_for_revalidation() {
        let base = ParsedUrl {
            host: "github.com".into(),
            port: 443,
            path_and_query: "/org/repo/releases/download/v1/a.zip".into(),
        };
        assert_eq!(
            resolve_redirect_url(&base, "//evil.example/payload.exe"),
            "https://evil.example/payload.exe"
        );
        assert_eq!(
            resolve_redirect_url(&base, "/other/path?x=1"),
            "https://github.com/other/path?x=1"
        );
        assert_eq!(
            resolve_redirect_url(&base, "b.zip"),
            "https://github.com/org/repo/releases/download/v1/b.zip"
        );
        assert_eq!(
            resolve_redirect_url(&base, "https://objects.githubusercontent.com/blob"),
            "https://objects.githubusercontent.com/blob"
        );
    }
}
