// three-step Streamable upload worker (shortcode via curl, streamed S3 multipart POST via WinHTTP, transcode via curl)
use crate::locales;
use crate::log;
use crate::state::constants;
use crate::upload::clip_support;
use crate::upload::curl::{self, CurlError};
use crate::upload::upload_state::{UploadStatePatch, set_upload_state};
use crate::upload::uploader;
use serde_json::{Map, Value};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts, WinHttpWriteData,
};
use windows::core::PCWSTR;

#[derive(Clone, Debug)]
pub struct UploadOutcome {
    pub ok: bool,
    pub url: String,
    pub message: String,
}

const TRANSPORT_ARGS: &[&str] = &[
    "--http1.1",
    "--tlsv1.2",
    "--ssl-revoke-best-effort",
    "--connect-timeout",
    "15",
    "--retry",
    "2",
    "--retry-delay",
    "1",
    "--retry-all-errors",
];

#[allow(clippy::too_many_arguments)]
fn write_status(
    request_id: &str,
    progress_base: i32,
    progress_span: i32,
    st: &str,
    phase: &str,
    percent: i32,
    message: &str,
    url: Option<&str>,
) {
    let final_percent = if st == "error" {
        0
    } else if st == "done" {
        100
    } else {
        let mapped = (progress_base as f64 + (progress_span as f64 * percent as f64) / 100.0).round() as i32;
        mapped.clamp(0, 99)
    };
    set_upload_state(UploadStatePatch {
        request_id: Some(request_id),
        state: Some(st),
        phase: Some(phase),
        percent: Some(final_percent),
        message: Some(message),
        url,
        ..Default::default()
    });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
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

enum S3UploadError {
    Cancelled,
    Transient(String),
    Fatal(String),
}

fn parse_https_url(url: &str) -> Result<(String, u16, String), String> {
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(locales::message("share.uploadDestinationMustUseHttps", &[]));
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rfind(':') {
        Some(idx) => {
            let p = authority[idx + 1..]
                .parse::<u16>()
                .map_err(|_| locales::message("share.uploadDestinationMustUseHttps", &[]))?;
            (authority[..idx].to_string(), p)
        }
        None => (authority.to_string(), INTERNET_DEFAULT_HTTPS_PORT),
    };
    if host.is_empty() {
        return Err(locales::message("share.uploadDestinationMustUseHttps", &[]));
    }
    Ok((host, port, path_and_query))
}

fn value_to_field_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_file_to_s3_with_progress(
    url: &str,
    fields: &Map<String, Value>,
    file_path: &Path,
    request_id: &str,
    progress_base: i32,
    progress_span: i32,
    start_percent: i32,
    end_percent: i32,
    cancel: &Arc<AtomicBool>,
) -> Result<(i32, String), S3UploadError> {
    let (host, port, path_and_query) = parse_https_url(url).map_err(S3UploadError::Fatal)?;
    let boundary = format!("----ReplayKit{}", uuid::Uuid::new_v4().simple());
    let file_name = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("clip.mp4")
        .replace(['"', '\r', '\n'], "");
    let mut fs_file = File::open(file_path).map_err(|e| S3UploadError::Fatal(e.to_string()))?;
    let file_len = fs_file
        .metadata()
        .map_err(|e| S3UploadError::Fatal(e.to_string()))?
        .len();

    let mut head = String::new();
    for (k, v) in fields {
        head.push_str("--");
        head.push_str(&boundary);
        head.push_str("\r\nContent-Disposition: form-data; name=\"");
        head.push_str(k);
        head.push_str("\"\r\n\r\n");
        head.push_str(&value_to_field_string(v));
        head.push_str("\r\n");
    }
    head.push_str("--");
    head.push_str(&boundary);
    head.push_str("\r\nContent-Disposition: form-data; name=\"file\"; filename=\"");
    head.push_str(&file_name);
    head.push_str("\"\r\nContent-Type: application/octet-stream\r\n\r\n");

    let head_bytes = head.into_bytes();
    let tail_bytes = format!("\r\n--{boundary}--\r\n").into_bytes();
    let total_len = head_bytes.len() as u64 + file_len + tail_bytes.len() as u64;

    let agent = wide("Mozilla/5.0 (Windows NT 10.0; Win64; x64)");
    let session = WinHttpGuard(unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err(S3UploadError::Transient("WinHttpOpen failed".into()));
    }
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 15_000, 15_000, 120_000, 120_000);
    }

    let whost = wide(&host);
    let conn = WinHttpGuard(unsafe { WinHttpConnect(session.0, PCWSTR(whost.as_ptr()), port, 0) });
    if conn.0.is_null() {
        return Err(S3UploadError::Transient("WinHttpConnect failed".into()));
    }
    let wpost = wide("POST");
    let wpath = wide(&path_and_query);
    let req = WinHttpGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(wpost.as_ptr()),
            PCWSTR(wpath.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if req.0.is_null() {
        return Err(S3UploadError::Transient("WinHttpOpenRequest failed".into()));
    }
    let no_redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
    unsafe {
        let _ = WinHttpSetOption(Some(req.0 as *const c_void), WINHTTP_OPTION_REDIRECT_POLICY, Some(&no_redirect));
    }

    for hdr_str in [
        format!("Content-Type: multipart/form-data; boundary={boundary}\r\n"),
        format!("Content-Length: {total_len}\r\n"),
    ] {
        let wh = wide(&hdr_str);
        unsafe {
            let _ = WinHttpAddRequestHeaders(
                req.0,
                &wh[..wh.len() - 1],
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }
    }

    // WinHTTP requires WINHTTP_IGNORE_REQUEST_TOTAL_LENGTH (0) when total length exceeds u32::MAX; the explicit Content-Length header carries the 64-bit length
    let dw_total = if total_len <= u32::MAX as u64 {
        total_len as u32
    } else {
        0
    };
    if unsafe { WinHttpSendRequest(req.0, None, None, 0, dw_total, 0) }.is_err() {
        if cancel.load(Ordering::Relaxed) {
            return Err(S3UploadError::Cancelled);
        }
        return Err(S3UploadError::Transient("WinHttpSendRequest failed".into()));
    }

    let write_all = |buf: &[u8]| -> Result<(), S3UploadError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err(S3UploadError::Cancelled);
            }
            let chunk = &buf[offset..];
            let mut written = 0u32;
            if unsafe {
                WinHttpWriteData(
                    req.0,
                    Some(chunk.as_ptr() as *const c_void),
                    chunk.len() as u32,
                    &mut written,
                )
            }
            .is_err()
            {
                if cancel.load(Ordering::Relaxed) {
                    return Err(S3UploadError::Cancelled);
                }
                return Err(S3UploadError::Transient("WinHttpWriteData failed".into()));
            }
            if written == 0 {
                return Err(S3UploadError::Transient("WinHttpWriteData wrote 0 bytes".into()));
            }
            offset += written as usize;
        }
        Ok(())
    };

    write_all(&head_bytes)?;

    let mut buf = vec![0u8; 1024 * 1024];
    let mut sent = 0u64;
    let mut last_pct = -1i32;
    let mut last_at = Instant::now() - Duration::from_secs(1);
    while sent < file_len {
        if cancel.load(Ordering::Relaxed) {
            return Err(S3UploadError::Cancelled);
        }
        let want = (file_len - sent).min(buf.len() as u64) as usize;
        let n = fs_file
            .read(&mut buf[..want])
            .map_err(|e| S3UploadError::Transient(e.to_string()))?;
        if n == 0 {
            break;
        }
        write_all(&buf[..n])?;
        sent += n as u64;
        let mapped = if file_len > 0 {
            start_percent + ((end_percent - start_percent) as f64 * (sent as f64 / file_len as f64)) as i32
        } else {
            end_percent
        };
        if mapped > last_pct && last_at.elapsed() >= Duration::from_millis(40) {
            last_pct = mapped;
            last_at = Instant::now();
            write_status(request_id, progress_base, progress_span, "uploading", "uploading", mapped, "", None);
        }
    }
    if sent != file_len {
        return Err(S3UploadError::Transient(format!(
            "source file length changed during upload ({sent}/{file_len} bytes)"
        )));
    }

    write_all(&tail_bytes)?;

    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        if cancel.load(Ordering::Relaxed) {
            return Err(S3UploadError::Cancelled);
        }
        return Err(S3UploadError::Transient("WinHttpReceiveResponse failed".into()));
    }

    let mut status_code = 0u32;
    let mut status_len = 4u32;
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

    let mut resp_body = Vec::new();
    let mut rbuf = [0u8; 8192];
    loop {
        let mut avail = 0u32;
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() || avail == 0 {
            break;
        }
        let want = (avail as usize).min(rbuf.len()) as u32;
        let mut got = 0u32;
        if unsafe { WinHttpReadData(req.0, rbuf.as_mut_ptr() as *mut c_void, want, &mut got) }.is_err()
            || got == 0
        {
            break;
        }
        resp_body.extend_from_slice(&rbuf[..got as usize]);
        if resp_body.len() > 64 * 1024 {
            break;
        }
    }
    Ok((status_code as i32, String::from_utf8_lossy(&resp_body).into_owned()))
}

struct TempCleanup {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        for f in &self.files {
            let _ = fs::remove_file(f);
        }
        for d in &self.dirs {
            let _ = fs::remove_dir_all(d);
        }
    }
}

pub fn run(
    request_id: &str,
    clip_path: &Path,
    auth_cookies: &str,
    require_auth: bool,
    progress_base: i32,
    progress_span: i32,
    cancel: &Arc<AtomicBool>,
) -> UploadOutcome {
    let _ = fs::create_dir_all(constants::scratch_dir());
    let temp_prefix = constants::scratch_dir().join(format!("streamable_{request_id}"));
    let jar = PathBuf::from(format!("{}.cookies.txt", temp_prefix.to_string_lossy()));
    let transcode_body_path = PathBuf::from(format!("{}.transcode_body.json", temp_prefix.to_string_lossy()));
    let mut cleanup = TempCleanup {
        files: vec![jar.clone(), transcode_body_path.clone()],
        dirs: Vec::new(),
    };

    write_status(request_id, progress_base, progress_span, "uploading", "preparing", 8, "", None);

    let outcome = (|| -> Result<UploadOutcome, String> {
        if !clip_path.is_file() {
            return Err(locales::message(
                "share.clipNotFoundClippath",
                &[("clipPath", clip_path.to_string_lossy().into_owned())],
            ));
        }

        let mut upload_file = clip_path.to_path_buf();
        if clip_support::mp4_count_audio_tracks(clip_path) > 1 {
            let Some(ffmpeg) = clip_support::find_tool("ffmpeg.exe") else {
                return Err(locales::message("clips.ffmpegNotFoundForUpload", &[]));
            };
            let mix_dir = PathBuf::from(format!("{}.mix", temp_prefix.to_string_lossy()));
            fs::create_dir_all(&mix_dir).map_err(|e| e.to_string())?;
            cleanup.dirs.push(mix_dir.clone());
            let fname = clip_path.file_name().unwrap_or_default();
            let mix_copy = mix_dir.join(fname);
            write_status(request_id, progress_base, progress_span, "uploading", "preparing", 8, "", None);
            let src_s = clip_path.to_string_lossy().into_owned();
            let dst_s = mix_copy.to_string_lossy().into_owned();
            let (code, _) = clip_support::run_native_capture(
                &ffmpeg,
                &[
                    "-y",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-i",
                    &src_s,
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0",
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                    &dst_s,
                ],
                cancel,
                30 * 60 * 1000,
            )?;
            if code != 0 || !mix_copy.is_file() {
                return Err(locales::message(
                    "share.theClipCouldNotBePrepared",
                    &[("code", code.to_string())],
                ));
            }
            upload_file = mix_copy;
        }

        let size = fs::metadata(&upload_file)
            .map_err(|e| e.to_string())?
            .len();
        let display_file = upload_file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("clip.mp4");
        log::write_area(
            &format!("Uploading {display_file} ({:.2} MB)", size as f64 / 1024.0 / 1024.0),
            "upload",
            request_id,
        );
        write_status(request_id, progress_base, progress_span, "uploading", "preparing", 8, "", None);

        let _ = fs::remove_file(&jar);
        let mut signed_in = false;
        if require_auth && auth_cookies.trim().is_empty() {
            return Err(locales::message("share.signedInStreamableSessionIsUnavailable", &[]));
        }
        if !auth_cookies.trim().is_empty() {
            fs::write(&jar, auth_cookies.as_bytes()).map_err(|e| {
                locales::message(
                    "share.couldNotPrepareSignedInStreamable",
                    &[("error", e.to_string())],
                )
            })?;
            signed_in = true;
            log::write_area("Auth: using the upload starting session", "upload", request_id);
        }

        // step 1: shortcode + presigned s3 form
        log::write_area("Step 1: requesting upload shortcode...", "upload", request_id);
        write_status(
            request_id,
            progress_base,
            progress_span,
            "uploading",
            "requesting upload",
            8,
            "",
            None,
        );
        let url1 = format!("{}/api/v1/uploads/shortcode?size={size}&version=unknown", constants::STREAMABLE_API);
        let jar_s = jar.to_string_lossy().into_owned();
        let mut step1_args: Vec<&str> = TRANSPORT_ARGS.to_vec();
        step1_args.extend_from_slice(&[
            "-s",
            "-S",
            "-m",
            "30",
            "-c",
            &jar_s,
            "-H",
            "Origin: https://streamable.com",
            "-H",
            "Referer: https://streamable.com/",
            "-H",
            "Pragma: no-cache",
            "-H",
            "Cache-Control: no-cache",
            "-A",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
        ]);
        if signed_in {
            step1_args.push("-b");
            step1_args.push(&jar_s);
        }
        step1_args.push(&url1);

        let r1 = curl::run_cancellable(&step1_args, cancel).map_err(|e| match e {
            CurlError::Cancelled => "Cancelled".to_string(),
            other => other.to_string(),
        })?;
        if r1.exit_code != 0 || r1.stdout.trim().is_empty() {
            return Err(locales::message(
                "share.step1CurlFailedExitCode",
                &[("code", r1.exit_code.to_string())],
            ));
        }
        let data: Value = serde_json::from_str(&r1.stdout)
            .map_err(|_| locales::message("share.step1ResponseMissingShortcode", &[]))?;
        let shortcode = data.get("shortcode").and_then(Value::as_str).unwrap_or("");
        if !uploader::is_valid_shortcode(shortcode) {
            return Err(locales::message("share.step1ResponseMissingShortcode", &[]));
        }
        log::write_area(&format!("shortcode: {shortcode}"), "upload", request_id);
        if cancel.load(Ordering::Relaxed) {
            return Ok(UploadOutcome {
                ok: false,
                url: String::new(),
                message: "Cancelled".into(),
            });
        }

        // step 2: streamed multipart POST to presigned S3 URL
        log::write_area("Step 2: uploading to S3...", "upload", request_id);
        write_status(request_id, progress_base, progress_span, "uploading", "uploading", 8, "", None);
        let s3_url = data.get("url").and_then(Value::as_str).unwrap_or("");
        if s3_url.trim().is_empty() {
            return Err(locales::message("share.step1ResponseMissingTheS3", &[]));
        }
        let empty_fields = Map::new();
        let s3_fields = data.get("fields").and_then(Value::as_object).unwrap_or(&empty_fields);

        let mut s3_status = 0i32;
        for attempt in 1..=3 {
            if cancel.load(Ordering::Relaxed) {
                return Ok(UploadOutcome {
                    ok: false,
                    url: String::new(),
                    message: "Cancelled".into(),
                });
            }
            match upload_file_to_s3_with_progress(
                s3_url,
                s3_fields,
                &upload_file,
                request_id,
                progress_base,
                progress_span,
                8,
                100,
                cancel,
            ) {
                Ok((code, _)) => {
                    s3_status = code;
                    break;
                }
                Err(S3UploadError::Cancelled) => {
                    return Ok(UploadOutcome {
                        ok: false,
                        url: String::new(),
                        message: "Cancelled".into(),
                    });
                }
                Err(S3UploadError::Transient(msg)) if attempt < 3 => {
                    log::write_area(
                        &format!("Step 2: attempt {attempt} failed ({msg}), retrying in 3s..."),
                        "upload",
                        request_id,
                    );
                    for _ in 0..30 {
                        if cancel.load(Ordering::Relaxed) {
                            return Ok(UploadOutcome {
                                ok: false,
                                url: String::new(),
                                message: "Cancelled".into(),
                            });
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                Err(S3UploadError::Transient(msg)) | Err(S3UploadError::Fatal(msg)) => {
                    return Err(msg);
                }
            }
        }
        if !(200..300).contains(&s3_status) {
            return Err(locales::message(
                "share.s3UploadFailedHttpS3status",
                &[("s3Status", s3_status.to_string())],
            ));
        }
        log::write_area(&format!("S3: HTTP {s3_status}"), "upload", request_id);
        write_status(request_id, progress_base, progress_span, "uploading", "finalizing", 100, "", None);

        if cancel.load(Ordering::Relaxed) {
            return Ok(UploadOutcome {
                ok: false,
                url: String::new(),
                message: "Cancelled".into(),
            });
        }

        // step 3: trigger transcoding
        log::write_area("Step 3: triggering transcode...", "upload", request_id);
        write_status(request_id, progress_base, progress_span, "uploading", "finalizing", 100, "", None);
        let transcoder_opts = data
            .get("transcoder_options")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let opts_json = serde_json::to_string(&transcoder_opts).unwrap_or_else(|_| "{}".into());
        fs::write(&transcode_body_path, opts_json.as_bytes()).map_err(|e| e.to_string())?;

        let data_arg = format!("@{}", transcode_body_path.to_string_lossy());
        let url3 = format!("{}/api/v1/transcode/{shortcode}", constants::STREAMABLE_API);
        let mut step3_args: Vec<&str> = TRANSPORT_ARGS.to_vec();
        step3_args.extend_from_slice(&[
            "-s",
            "-S",
            "-m",
            "30",
            "-b",
            &jar_s,
            "-w",
            "\n%{http_code}",
            "-X",
            "POST",
            "-H",
            "Origin: https://streamable.com",
            "-H",
            "Referer: https://streamable.com/",
            "-H",
            "Content-Type: application/json",
            "-A",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
            "--data",
            &data_arg,
            &url3,
        ]);

        let r3 = curl::run_cancellable(&step3_args, cancel).map_err(|e| match e {
            CurlError::Cancelled => "Cancelled".to_string(),
            other => other.to_string(),
        })?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(UploadOutcome {
                ok: false,
                url: String::new(),
                message: "Cancelled".into(),
            });
        }
        if r3.exit_code != 0 || r3.stdout.trim().is_empty() {
            return Err(locales::message(
                "share.transcodeTriggerCurlFailedExitCode",
                &[("code", r3.exit_code.to_string())],
            ));
        }
        let tc_status = r3
            .stdout
            .rsplit('\n')
            .next()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .ok_or_else(|| locales::message("share.transcodeTriggerReturnedAnUnreadableStatus", &[]))?;
        if !(200..300).contains(&tc_status) {
            return Err(locales::message(
                "share.transcodeTriggerFailedHttpTcstatus",
                &[("tcStatus", tc_status.to_string())],
            ));
        }
        log::write_area(&format!("transcode: HTTP {tc_status}"), "upload", request_id);
        write_status(
            request_id,
            progress_base,
            progress_span,
            "uploading",
            "copying link",
            100,
            "",
            None,
        );

        if cancel.load(Ordering::Relaxed) {
            return Ok(UploadOutcome {
                ok: false,
                url: String::new(),
                message: "Cancelled".into(),
            });
        }

        let final_url = uploader::streamable_url(shortcode);
        log::write_area(&format!("DONE: {final_url}"), "upload", request_id);
        Ok(UploadOutcome {
            ok: true,
            url: final_url,
            message: String::new(),
        })
    })();

    match outcome {
        Ok(res) => res,
        Err(msg) => {
            if cancel.load(Ordering::Relaxed) {
                log::write_area(&format!("upload cancelled during step: {msg}"), "upload", request_id);
                UploadOutcome {
                    ok: false,
                    url: String::new(),
                    message: "Cancelled".into(),
                }
            } else {
                log::write_area(&format!("ERROR: {msg}"), "upload", request_id);
                write_status(request_id, progress_base, progress_span, "error", "error", 0, &msg, None);
                UploadOutcome {
                    ok: false,
                    url: String::new(),
                    message: msg,
                }
            }
        }
    }
}
