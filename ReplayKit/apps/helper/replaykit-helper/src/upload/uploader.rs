// Streamable upload orchestration, transcode poll launch/resume, toast display and remote deletion
use crate::config;
use crate::locales;
use crate::log;
use crate::process_args;
use crate::process_host;
use crate::state::{constants, state};
use crate::upload::auth;
use crate::upload::clip_support::{self, SafeClipPath};
use crate::upload::curl;
use crate::upload::sign_in;
use crate::upload::toast;
use crate::upload::upload_state::{
    AsyncJobGuard, UploadStatePatch, is_cancel_requested, new_request_id, set_upload_state,
    try_reserve_job,
};
use crate::upload::upload_worker::{self, UploadOutcome};
use crate::win32;
use chrono::Utc;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

#[derive(Clone, Debug)]
pub struct UploadAuth {
    pub cookies: String,
    pub required: bool,
    pub size_cap: i64,
    pub duration_limited: bool,
    pub retention_days: i32,
}

pub fn capture_auth() -> Result<UploadAuth, String> {
    let required = state().auth.lock().unwrap_or_else(|e| e.into_inner()).signed_in;
    let cookies = if required { auth::capture_cookies() } else { String::new() };
    if required && cookies.trim().is_empty() {
        return Err(locales::message("share.signedInStreamableSessionIsUnavailable", &[]));
    }
    Ok(UploadAuth {
        cookies,
        required,
        size_cap: auth::get_effective_upload_cap(),
        duration_limited: auth::subject_to_streamable_duration_limit(),
        retention_days: constants::get_effective_retention_days(),
    })
}

pub fn check_streamable_duration(path: &Path, limited: Option<bool>) -> Option<Value> {
    let is_limited = limited.unwrap_or_else(auth::subject_to_streamable_duration_limit);
    if !is_limited {
        return None;
    }
    let (dur, _) = clip_support::probe_video_duration(path)?;
    if dur <= constants::STREAMABLE_FREE_MAX_DURATION_SEC as f64 {
        return None;
    }
    let total = dur.round() as i32;
    let mmss = format!("{}:{:02}", total / 60, total % 60);
    Some(json!({
        "ok": false,
        "tooLong": true,
        "durationSec": total,
        "message": locales::message("common.clipIsLengthLongStreamableS", &[("length", mmss)]),
    }))
}

pub fn start_streamable_upload(
    selected: Option<SafeClipPath>,
    upload_path: Option<&Path>,
    display_name: Option<&str>,
    quiet: bool,
    existing_auth: Option<UploadAuth>,
) -> Result<Value, String> {
    config::load_config();
    let request_id = new_request_id();

    let Some(clip) = selected.or_else(clip_support::find_latest_clip) else {
        let msg = locales::message("share.noMp4MkvMovClipFound", &[]);
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({ "ok": false, "message": msg }));
    };

    let clip_name = display_name
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| clip.name.clone());

    let reservation = match try_reserve_job(&request_id, &clip_name, &clip.full, "upload") {
        Ok(r) => r,
        Err(busy) => return Ok(json!({ "ok": false, "busy": true, "message": busy })),
    };

    let upload_full = upload_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| clip.full.clone());
    if !upload_full.is_file() {
        let msg = locales::message(
            "share.uploadFileNotFoundPath",
            &[("path", upload_full.to_string_lossy().into_owned())],
        );
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&clip_name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({ "ok": false, "message": msg }));
    }

    let auth = match existing_auth {
        Some(a) => a,
        None => capture_auth()?,
    };

    if let Some(too_long) = check_streamable_duration(&upload_full, Some(auth.duration_limited)) {
        let err = too_long.get("message").and_then(Value::as_str).unwrap_or("");
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&clip_name),
            error: Some(err),
            ..Default::default()
        });
        return Ok(too_long);
    }

    let file_len = fs::metadata(&upload_full)
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let Some(file_identity) = clip_support::file_identity(&clip.full) else {
        return Ok(json!({
            "ok": false,
            "message": locales::message("storage.theSelectedClipChangedSelectIt", &[]),
        }));
    };

    if auth.size_cap > 0 && file_len > auth.size_cap {
        let mb = (file_len as f64 / 1024.0 / 1024.0).ceil() as i64;
        let cap = auth.size_cap / 1024 / 1024;
        let msg = locales::message(
            "share.tooBigSizeMbCapMb",
            &[("size", mb.to_string()), ("cap", cap.to_string())],
        );
        set_upload_state(UploadStatePatch {
            request_id: Some(&request_id),
            state: Some("error"),
            active: Some(false),
            clip_name: Some(&clip_name),
            error: Some(&msg),
            ..Default::default()
        });
        return Ok(json!({
            "ok": false,
            "message": msg,
            "tooBig": true,
            "sizeMb": mb,
            "capMb": cap,
        }));
    }

    if reservation.is_cancelled() {
        return Ok(json!({ "ok": false, "cancelled": true, "message": "Cancelled" }));
    }

    set_upload_state(UploadStatePatch {
        request_id: Some(&request_id),
        state: Some("uploading"),
        active: Some(true),
        clip_name: Some(&clip_name),
        started_at: Some(Utc::now().timestamp_millis()),
        url: Some(""),
        error: Some(""),
        phase: Some("preparing"),
        percent: Some(1),
        kind: Some("upload"),
        ..Default::default()
    });

    log::write_area("Start-StreamableUpload spawning in-process upload task", "upload", &request_id);

    let guard = reservation.into_async_guard();
    let req_id_bg = request_id.clone();
    let clip_name_bg = clip_name.clone();
    let root_bg = clip.root.clone();
    std::thread::spawn(move || {
        // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let cancel = guard.cancel_flag();
            let outcome = upload_worker::run(
                &req_id_bg,
                &upload_full,
                &auth.cookies,
                auth.required,
                0,
                100,
                &cancel,
            );
            handle_upload_completion(
                &guard,
                outcome,
                &req_id_bg,
                &clip_name_bg,
                &root_bg,
                &file_identity,
                quiet,
                Some(&auth),
            );
        }));
        if res.is_err() {
            log::write_crash_report("upload_worker", "upload worker panicked", false);
        }
    });

    Ok(json!({
        "ok": true,
        "state": "uploading",
        "clip": clip_name,
        "requestId": request_id,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn handle_upload_completion(
    guard: &AsyncJobGuard,
    outcome: UploadOutcome,
    request_id: &str,
    clip_name: &str,
    library_root: &Path,
    file_identity: &str,
    quiet: bool,
    auth: Option<&UploadAuth>,
) {
    if guard.is_cancelled() || is_cancel_requested(request_id) {
        return;
    }
    if !outcome.ok || outcome.url.is_empty() {
        let msg = if !outcome.message.is_empty() {
            outcome.message
        } else {
            locales::message("clips.uploadFinishedWithoutResult", &[])
        };
        set_upload_state(UploadStatePatch {
            request_id: Some(request_id),
            state: Some("error"),
            active: Some(false),
            error: Some(&msg),
            phase: Some("error"),
            ..Default::default()
        });
        return;
    }

    let result_url = outcome.url;
    let shortcode = try_parse_streamable_shortcode(&result_url);

    let committed = guard.commit(|| {
        clip_support::mark_uploaded(
            library_root,
            clip_name,
            &result_url,
            file_identity,
            shortcode.as_deref(),
            Some(false),
            Some(1),
            Some(0),
            auth.map(|a| a.retention_days),
        );
        set_upload_state(UploadStatePatch {
            request_id: Some(request_id),
            state: Some("done"),
            active: Some(false),
            url: Some(&result_url),
            error: Some(""),
            phase: Some("done"),
            percent: Some(100),
            ..Default::default()
        });
    });

    if committed
        && let Some(ref sc) = shortcode
    {
        let _ = start_transcode_poll(sc, clip_name, quiet, auth.cloned());
    }
}

pub fn resolve_toast_icon_path() -> Option<PathBuf> {
    let from_settings = sign_in::resolve_settings_icon_path();
    if from_settings.is_file() {
        return Some(from_settings);
    }
    [
        constants::obs_icon_path(),
        constants::app_icons_dir().join("replaykit.ico"),
        constants::helper_root().join("obs-replaykit.ico"),
    ]
    .into_iter()
    .find(|cand| cand.is_file())
}

pub fn show_upload_toast(_url: &str, clip_name: &str, copied: bool) {
    let shown_name = if clip_name.is_empty() {
        ""
    } else {
        Path::new(clip_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
    };
    let body = if shown_name.is_empty() {
        if copied {
            locales::message("share.yourClipIsReadyAndThe", &[])
        } else {
            locales::message("share.yourClipIsReady", &[])
        }
    } else if copied {
        locales::message("share.yourNameIsReadyLinkCopied", &[("name", shown_name.to_string())])
    } else {
        locales::message("share.yourNameIsReady", &[("name", shown_name.to_string())])
    };
    let icon = resolve_toast_icon_path();
    let _ = toast::show(&locales::message("share.clipUploaded", &[]), &body, icon.as_deref());
}

fn streamable_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Ahttps://streamable\.com/([A-Za-z0-9_-]{1,64})\z").unwrap())
}

fn shortcode_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A[A-Za-z0-9_-]{1,64}\z").unwrap())
}

pub fn is_valid_shortcode(shortcode: &str) -> bool {
    !shortcode.is_empty() && shortcode_re().is_match(shortcode)
}

pub fn try_parse_streamable_shortcode(url: &str) -> Option<String> {
    streamable_url_re()
        .captures(url)
        .map(|c| c[1].to_string())
}

pub fn streamable_url(shortcode: &str) -> String {
    format!("https://streamable.com/{shortcode}")
}

pub fn start_transcode_poll(
    shortcode: &str,
    clip_name: &str,
    quiet: bool,
    existing_auth: Option<UploadAuth>,
) -> bool {
    let mut cookie_jar = PathBuf::new();
    let mut launched = false;
    let res = (|| -> Result<(), String> {
        let db_path = config::get_db_path();
        let log_path = if state().log_enabled.load(Ordering::Relaxed) {
            constants::log_dir().join("transcode.log").to_string_lossy().into_owned()
        } else {
            String::new()
        };
        let auth = match existing_auth {
            Some(a) => a,
            None => capture_auth()?,
        };
        if auth.required {
            let _ = fs::create_dir_all(constants::scratch_dir());
            cookie_jar = constants::scratch_dir()
                .join(format!("streamable_poll_{}.cookies.txt", uuid::Uuid::new_v4().simple()));
            fs::write(&cookie_jar, auth.cookies.as_bytes()).map_err(|e| e.to_string())?;
        }
        let settings = config::read_settings_raw();
        let copy_link = settings.get("autoCopyLink").and_then(Value::as_bool).unwrap_or(true);
        let notify = settings
            .get("linkNotificationEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let exe = process_host::helper_executable().to_string_lossy().into_owned();
        let db_s = db_path.to_string_lossy().into_owned();
        let jar_s = if cookie_jar.as_os_str().is_empty() {
            String::new()
        } else {
            cookie_jar.to_string_lossy().into_owned()
        };
        let cmd_line = format!(
            "{} --transcode-poll -Shortcode {} -ClipName {} -DbPath {} -Api {} -LogPath {} -CookieJar {} -DeleteCookieJar 1 -Quiet {} -CopyLink {} -Notify {}",
            process_args::quote(&exe),
            process_args::quote(shortcode),
            process_args::quote(clip_name),
            process_args::quote(&db_s),
            process_args::quote(constants::STREAMABLE_API),
            process_args::quote(&log_path),
            process_args::quote(&jar_s),
            if quiet { "1" } else { "0" },
            if copy_link { "1" } else { "0" },
            if notify { "1" } else { "0" },
        );
        if win32::spawn_detached(&cmd_line, Some(&constants::helper_root())) == 0 {
            return Err(locales::message("share.couldNotLaunchTheTranscodeStatus", &[]));
        }
        launched = true;
        Ok(())
    })();

    if !launched && !cookie_jar.as_os_str().is_empty() {
        let _ = fs::remove_file(&cookie_jar);
    }
    if let Err(e) = res {
        log::write_area(&format!("Could not start transcode poll worker: {e}"), "upload", "");
        false
    } else {
        true
    }
}

pub fn resume_transcode_polls_at_startup() {
    let root = config::get_clip_dir();
    let db = match clip_support::read_folder_db(&root) {
        Ok(d) => d,
        Err(e) => {
            log::write_area(&format!("ResumeTranscodePollsAtStartup: read db: {e}"), "upload", "");
            return;
        }
    };
    let mut armed = 0usize;
    for (name, val) in &db {
        if let Some(entry) = val.as_object()
            && resume_transcode_poll(name, entry, true)
        {
            armed += 1;
        }
    }
    if armed > 0 {
        log::write_area(
            &format!("ResumeTranscodePollsAtStartup: re-armed {armed} transcode poll(s)"),
            "upload",
            "",
        );
    }
}

pub fn resume_transcode_poll(name: &str, entry: &Map<String, Value>, recent_only: bool) -> bool {
    let ready = entry.get("ready").and_then(Value::as_bool);
    let status = entry.get("transcode_status").and_then(Value::as_i64).map(|v| v as i32);
    if ready == Some(true) || status.is_some_and(|s| s >= 2) || (ready.is_none() && status.is_none()) {
        return false;
    }
    let uploaded_at = entry.get("uploaded_at").and_then(Value::as_i64).unwrap_or(0);
    let age = Utc::now().timestamp() - uploaded_at;
    if uploaded_at <= 0
        || age >= constants::get_entry_retention_sec(Some(entry))
        || (recent_only && age > 90 * 60)
    {
        return false;
    }
    let Some(url) = entry.get("url").and_then(Value::as_str) else {
        return false;
    };
    let Some(shortcode) = try_parse_streamable_shortcode(url) else {
        return false;
    };
    start_transcode_poll(&shortcode, name, true, None)
}

// deletes a video from Streamable and clears the local link
pub fn delete_streamable_upload(clip: &SafeClipPath, expected_url: &str) -> (u16, Option<String>) {
    let folder = clip.full.parent().unwrap_or(clip.root.as_path());
    let req_id = new_request_id();
    let _reservation = match try_reserve_job(&req_id, &clip.name, &clip.full, "delete-upload") {
        Ok(r) => r,
        Err(busy) => return (409, Some(busy)),
    };
    if !clip.full.is_file() {
        return (404, Some(locales::message("common.clipNotFound", &[])));
    }
    let current_url = clip_support::get_link(&clip.name, folder).unwrap_or_default();
    let Some(shortcode) = try_parse_streamable_shortcode(&current_url) else {
        return (409, Some(locales::message("clips.streamableLinkChanged", &[])));
    };
    if current_url != expected_url {
        return (409, Some(locales::message("clips.streamableLinkChanged", &[])));
    }

    let cookies = {
        let a = state().auth.lock().unwrap_or_else(|e| e.into_inner());
        if !a.signed_in {
            return (403, Some(locales::message("common.signInToStreamable", &[])));
        }
        drop(a);
        auth::capture_cookies()
    };
    if cookies.trim().is_empty() {
        return (
            403,
            Some(locales::message("share.signedInStreamableSessionIsUnavailable", &[])),
        );
    }

    let _ = fs::create_dir_all(constants::scratch_dir());
    let jar = constants::scratch_dir()
        .join(format!("streamable_delete_{}.cookies.txt", uuid::Uuid::new_v4().simple()));
    let jar_s = jar.to_string_lossy().into_owned();
    let mut deleted = false;
    let res = (|| -> (u16, Option<String>) {
        if fs::write(&jar, cookies.as_bytes()).is_err() {
            return (500, Some(locales::message("clips.streamableDeleteFailed", &[])));
        }
        let video_url = format!("{}/api/v1/videos/{shortcode}", constants::STREAMABLE_API);
        let Ok(resp) = curl::run(&[
            "-q",
            "-sS",
            "--max-time",
            "10",
            "--max-filesize",
            "4096",
            "-b",
            &jar_s,
            "-H",
            "Origin: https://streamable.com",
            "-H",
            "Referer: https://streamable.com/",
            "-X",
            "DELETE",
            "-w",
            "\n%{http_code}",
            &video_url,
        ]) else {
            return (502, Some(locales::message("clips.streamableDeleteFailed", &[])));
        };

        let mut status = 0i32;
        if let Some(sep) = resp.stdout.rfind('\n') {
            status = resp.stdout[sep + 1..].trim().parse::<i32>().unwrap_or(0);
            let body = resp.stdout[..sep].trim();
            deleted = resp.exit_code == 0 && (200..300).contains(&status) && body == "true";
        }
        if !deleted && (400..500).contains(&status)
            && let Ok(lookup) = curl::run(&[
                "-q",
                "-sS",
                "--max-time",
                "10",
                "-b",
                &jar_s,
                "-o",
                "NUL",
                "-w",
                "%{http_code}",
                &video_url,
            ]) && lookup.exit_code == 0
                && lookup.stdout.trim() == "404"
            {
                deleted = true;
                log::write("Delete Streamable upload: the video was already gone, removing its link");
            }
        if !deleted {
            return (502, Some(locales::message("clips.streamableDeleteFailed", &[])));
        }
        clip_support::remove_link(&clip.name, Some(&current_url), Some(folder));
        (200, None)
    })();

    let _ = fs::remove_file(&jar);
    res
}
