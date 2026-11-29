// native WinHTTP client using Windows Schannel TLS and system proxy (no bundled OpenSSL/rustls)
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTP_PORT, INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_FLAG_SECURE,
    WINHTTP_DISABLE_REDIRECTS, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_CUSTOM,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpSetOption, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows::core::PCWSTR;

pub struct HttpClientResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpClientResponse {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let (https, rest) = if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        (true, &url[8..])
    } else if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        (false, &url[7..])
    } else {
        return Err(format!("unsupported url scheme: {url}"));
    };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) if rest.as_bytes()[idx] == b'/' => (&rest[..idx], rest[idx..].to_string()),
        Some(idx) => (&rest[..idx], format!("/{}", &rest[idx..])),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rfind(':') {
        Some(idx) => {
            let p = authority[idx + 1..]
                .parse::<u16>()
                .map_err(|_| format!("invalid port in url: {url}"))?;
            (authority[..idx].to_string(), p)
        }
        None => (
            authority.to_string(),
            if https {
                INTERNET_DEFAULT_HTTPS_PORT
            } else {
                INTERNET_DEFAULT_HTTP_PORT
            },
        ),
    };
    if host.is_empty() {
        return Err(format!("missing host in url: {url}"));
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

struct HandleGuard(*mut c_void);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_ms: i32,
) -> Result<HttpClientResponse, String> {
    let mut out = Vec::new();
    let status = request_streaming(method, url, headers, body, timeout_ms, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(HttpClientResponse { status, body: out })
}

pub fn get(url: &str, headers: &[(&str, &str)], timeout_ms: i32) -> Result<HttpClientResponse, String> {
    request("GET", url, headers, None, timeout_ms)
}

pub fn post(
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout_ms: i32,
) -> Result<HttpClientResponse, String> {
    request("POST", url, headers, Some(body), timeout_ms)
}

pub fn download_to_file(
    url: &str,
    dest: &Path,
    headers: &[(&str, &str)],
    timeout_ms: i32,
    max_bytes: u64,
    mut on_progress: impl FnMut(u64),
) -> Result<(u16, u64), String> {
    let mut file = File::create(dest).map_err(|e| e.to_string())?;
    let mut total = 0u64;
    let status = request_streaming("GET", url, headers, None, timeout_ms, |chunk| {
        total += chunk.len() as u64;
        if max_bytes > 0 && total > max_bytes {
            return Err(format!("download exceeded limit of {max_bytes} bytes"));
        }
        file.write_all(chunk).map_err(|e| e.to_string())?;
        on_progress(total);
        Ok(())
    })?;
    file.flush().map_err(|e| e.to_string())?;
    Ok((status, total))
}

pub fn request_streaming(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_ms: i32,
    mut on_chunk: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<u16, String> {
    let head = request_with_head(method, url, headers, body, timeout_ms, true, |_| true, |chunk| on_chunk(chunk).map(|_| true))?;
    Ok(head.status)
}

// what a response said before its body: the status and the headers callers decide on
#[derive(Clone, Debug, Default)]
pub struct ResponseHead {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub retry_after: Option<String>,
    pub ratelimit_reset: Option<String>,
}

fn query_header(req: *mut c_void, name: &str) -> Option<String> {
    let wname = wide(name);
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CUSTOM,
            PCWSTR(wname.as_ptr()),
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
    };
    if ok.is_err() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]))
}

// on_head sees the status and headers and returns false to skip the body; on_chunk returns false to stop reading, so a page is read only as far as it is needed
#[allow(clippy::too_many_arguments)]
pub fn request_with_head(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_ms: i32,
    follow_redirects: bool,
    on_head: impl FnOnce(&ResponseHead) -> bool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<bool, String>,
) -> Result<ResponseHead, String> {
    let parsed = parse_url(url)?;
    let agent = wide("OBS-ReplayKit/1.0");
    let session = HandleGuard(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("WinHttpOpen failed".into());
    }
    let t = timeout_ms.max(1000);
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, t, t, t, t);
    }
    let whost = wide(&parsed.host);
    let conn = HandleGuard(unsafe { WinHttpConnect(session.0, PCWSTR(whost.as_ptr()), parsed.port, 0) });
    if conn.0.is_null() {
        return Err(format!("WinHttpConnect failed for {}", parsed.host));
    }
    let wmethod = wide(method);
    let wpath = wide(&parsed.path_and_query);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { windows::Win32::Networking::WinHttp::WINHTTP_OPEN_REQUEST_FLAGS(0) };
    let req = HandleGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(wmethod.as_ptr()),
            PCWSTR(wpath.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err("WinHttpOpenRequest failed".into());
    }
    for (k, v) in headers {
        let hdr = wide(&format!("{k}: {v}\r\n"));
        unsafe {
            let _ = WinHttpAddRequestHeaders(
                req.0,
                &hdr[..hdr.len() - 1],
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }
    }
    if !follow_redirects {
        let disable: u32 = WINHTTP_DISABLE_REDIRECTS;
        unsafe {
            let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_DISABLE_FEATURE, Some(&disable.to_ne_bytes()));
        }
    }
    let body_bytes = body.unwrap_or(&[]);
    let ok_send = unsafe {
        WinHttpSendRequest(
            req.0,
            None,
            if body_bytes.is_empty() { None } else { Some(body_bytes.as_ptr() as *const c_void) },
            body_bytes.len() as u32,
            body_bytes.len() as u32,
            0,
        )
    };
    if ok_send.is_err() {
        return Err("WinHttpSendRequest failed".into());
    }
    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        return Err("WinHttpReceiveResponse failed".into());
    }
    let mut status_code: u32 = 0;
    let mut status_len: u32 = 4;
    unsafe {
        let _ = WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        );
    }
    let head = ResponseHead {
        status: status_code as u16,
        content_type: query_header(req.0, "Content-Type"),
        content_length: query_header(req.0, "Content-Length").and_then(|v| v.trim().parse().ok()),
        retry_after: query_header(req.0, "Retry-After"),
        ratelimit_reset: query_header(req.0, "x-ratelimit-reset"),
    };
    if !on_head(&head) {
        return Ok(head);
    }
    let mut buf = vec![0u8; 65536];
    loop {
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() {
            return Err("WinHttpQueryDataAvailable failed".into());
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(buf.len()) as u32;
        let mut read: u32 = 0;
        if unsafe { WinHttpReadData(req.0, buf.as_mut_ptr() as *mut c_void, to_read, &mut read) }.is_err() {
            return Err("WinHttpReadData failed".into());
        }
        if read == 0 {
            break;
        }
        if !on_chunk(&buf[..read as usize])? {
            break;
        }
    }
    Ok(head)
}
