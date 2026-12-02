// minimal winhttp client for build-time downloads (obs zips, qt6 sdk, input-overlay tarball) and the ffmpeg version check

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_INTERNET_SCHEME, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, PWSTR};

use crate::layout::to_wide_null;

struct HInternet(*mut core::ffi::c_void);
impl Drop for HInternet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn send_get(
    url: &str,
    timeout_ms: i32,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<u32, String> {
    let wide_url = to_wide_null(url);
    let mut host_buf = vec![0u16; 512];
    let mut path_buf = vec![0u16; 2048];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        ..Default::default()
    };
    unsafe {
        WinHttpCrackUrl(&wide_url[..wide_url.len() - 1], 0, &mut comps)
            .map_err(|e| format!("Invalid URL '{url}': {e}"))?;
    }
    let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
    let path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
    let secure = comps.nScheme == WINHTTP_INTERNET_SCHEME(2); // INTERNET_SCHEME_HTTPS
    let port = comps.nPort;

    let agent = to_wide_null("OBSReplayKit-xtask/1.0");
    let session = HInternet(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("WinHttpOpen failed".to_string());
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
    }

    let host_w = to_wide_null(&host);
    let connect = HInternet(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0) });
    if connect.0.is_null() {
        return Err(format!("WinHttpConnect failed for {host}"));
    }

    let verb_w = to_wide_null("GET");
    let path_w = to_wide_null(if path.is_empty() { "/" } else { &path });
    let flags = if secure {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let request = HInternet(unsafe {
        WinHttpOpenRequest(
            connect.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    });
    if request.0.is_null() {
        return Err(format!("WinHttpOpenRequest failed for {url}"));
    }

    let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
    unsafe {
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)
            .map_err(|e| format!("HTTP request to {url} failed: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| format!("HTTP response from {url} failed: {e}"))?;
    }

    let mut status: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("Could not read HTTP status from {url}: {e}"))?;
    }
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} from {url}"));
    }

    let mut buf = vec![0u8; 65536];
    loop {
        let mut avail: u32 = 0;
        unsafe {
            WinHttpQueryDataAvailable(request.0, &mut avail)
                .map_err(|e| format!("WinHttpQueryDataAvailable failed for {url}: {e}"))?;
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(buf.len()) as u32;
        let mut read_len: u32 = 0;
        unsafe {
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr().cast(),
                to_read,
                &mut read_len,
            )
            .map_err(|e| format!("WinHttpReadData failed for {url}: {e}"))?;
        }
        if read_len == 0 {
            break;
        }
        on_chunk(&buf[..read_len as usize])?;
    }
    Ok(status)
}

pub fn download_to_file(url: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("download.tmp");
    let result = (|| -> Result<(), String> {
        let mut file = File::create(&tmp)
            .map_err(|e| format!("Could not create {}: {e}", tmp.display()))?;
        send_get(url, 60_000, |chunk| {
            file.write_all(chunk)
                .map_err(|e| format!("Could not write {}: {e}", tmp.display()))
        })?;
        file.flush()
            .map_err(|e| format!("Could not flush {}: {e}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&tmp, dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Could not move download into {}: {e}", dest.display())
    })
}

pub fn get_text(url: &str, timeout_ms: i32) -> Result<String, String> {
    let mut bytes = Vec::new();
    send_get(url, timeout_ms, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
