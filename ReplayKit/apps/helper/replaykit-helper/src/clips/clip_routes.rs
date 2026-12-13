// the routes of the clips, screenshots, gifs and deleted history: listing, files, thumbnails, renames and deletes
use crate::clips::{
    clip_audio_tracks, clip_files, clip_folder_worker, clip_renames, deleted_history, gif_exports,
    library, media, saved_clip_worker, screenshots, util,
};
use crate::config;
use crate::done_popups;
use crate::editor::{job_coordinator, trim};
use crate::games;
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::log;
use crate::notifications;
use crate::obs_request;
use crate::process_args;
use crate::settings::schema;
use crate::shared::windows_env;
use crate::shared_values::{
    OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME, OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME,
    OVERLAY_SCENE_MIC_SOURCE_NAME,
};
use crate::state::{constants, state};
use crate::upload::upload_state;
use crate::win32;
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

fn rename_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

fn is_permanent(r: &RouteRequest<'_>) -> bool {
    r.q_flag("permanent")
}

// dedupe: if explorer already has the folder open, raise it instead of spawning another window; returns true when an existing window was focused
fn open_folder_in_explorer(root: &Path) -> io::Result<bool> {
    let existing = win32::get_explorer_hwnd_for_path(root);
    if existing != 0 {
        return Ok(win32::focus_hwnd(existing));
    }
    let arg = process_args::quote(&root.to_string_lossy());
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()?;
    Ok(false)
}

// shows a file in explorer: a window that already has its folder open is raised, else the folder opens with the file selected; true when an open window was raised
fn reveal_in_explorer(full: &Path) -> io::Result<bool> {
    if let Some(parent) = full.parent()
        && !parent.as_os_str().is_empty()
    {
        let existing = win32::get_explorer_hwnd_for_path(parent);
        if existing != 0 {
            return Ok(win32::focus_hwnd(existing));
        }
    }
    // explorer.exe /select,"<path>" opens the containing folder with the file already highlighted; arguments must be one raw string because explorer parses /select,<rest> as a unit
    let arg = format!("/select,{}", process_args::quote(&full.to_string_lossy()));
    Command::new(windows_env::system_explorer())
        .raw_arg(&arg)
        .spawn()?;
    Ok(false)
}

// answers the request when its path is one of these routes; None when it is not
pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();

    // the plugin tells of a clip or recording obs has finished writing
    if path == "/clips/saved" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let Ok(saved) = serde_json::from_str::<Value>(r.body()) else {
            response::send_json(r.stream, 400, &json!({ "ok": false }));
            return Some(false);
        };
        let file = saved.get("path").and_then(Value::as_str).unwrap_or("");
        let queued_full = if !file.trim().is_empty() && Path::new(file).is_absolute() {
            saved_clip_worker::enqueue(file)
        } else {
            None
        };
        let queued = queued_full.is_some();
        let mut res = json!({ "ok": queued });
        if let Some(full) = queued_full
            && saved.get("readDuration").and_then(Value::as_bool) == Some(true)
            && let Some(obj) = res.as_object_mut()
        {
            obj.insert(
                "duration".into(),
                match saved_clip_worker::probe_duration(&full) {
                    Some(d) => json!(d),
                    None => Value::Null,
                },
            );
        }
        if queued {
            crate::http::events::emit("clips");
            crate::http::events::emit("storage");
        }
        response::send_json(r.stream, if queued { 200 } else { 400 }, &res);
        return Some(false);
    }

    if path == "/clips/state" {
        match r.method() {
            "GET" => {
                response::send_json(r.stream, 200, &library::get_clip_ui_state_payload());
            }
            "POST" => match library::save_clip_ui_state_from_json(r.body()) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(msg) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg })),
            },
            _ => response::send_plain(r.stream, 405, "GET or POST required"),
        }
        return Some(false);
    }

    if path == "/clips/by-name" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let sort = r.q("sort", "newest");
        let mut names = Vec::new();
        if !r.body().trim().is_empty() {
            match serde_json::from_str::<Value>(r.body()) {
                Ok(v) => {
                    if let Some(arr) = v.get("names").and_then(Value::as_array) {
                        for n in arr {
                            if let Some(s) = n.as_str() {
                                names.push(s.to_string());
                            }
                        }
                    }
                }
                Err(e) => {
                    response::send_json(r.stream, 400, &json!({ "error": e.to_string() }));
                    return Some(false);
                }
            }
        }
        let json_str = library::get_clips_by_name_json(&names, &sort);
        response::send_text(r.stream, 200, "OK", &json_str, "application/json; charset=utf-8");
        return Some(false);
    }

    if path == "/clips" {
        if r.q_flag("refresh") {
            library::invalidate_cache();
        }
        if r.q_opt("offset").is_some() || r.q_opt("limit").is_some() {
            let offset = r.q("offset", "0").parse::<i32>().unwrap_or(0);
            let limit = r
                .q("limit", &constants::CLIPS_PAGE_LIMIT_MAX.to_string())
                .parse::<i32>()
                .unwrap_or(constants::CLIPS_PAGE_LIMIT_MAX as i32);
            let sort = r.q("sort", "newest");
            let game = r.q("game", "all");
            if game != "all"
                && game != "desktop"
                && game != "mixed"
                && game != "unknown"
                && !games::valid_game_id(&game)
            {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "error": locales::message("clips.invalidGameFilter", &[]) }),
                );
                return Some(false);
            }
            let body = library::get_clips_page_json(offset, limit, &sort, &game, r.q_flag("linked"));
            return Some(response::send_text_ka(
                r.stream,
                r.req,
                200,
                "OK",
                &body,
                "application/json; charset=utf-8",
            ));
        } else {
            let body = library::get_clips_list_json();
            return Some(response::send_text_ka(
                r.stream,
                r.req,
                200,
                "OK",
                &body,
                "application/json; charset=utf-8",
            ));
        }
    }

    if path == "/capabilities" {
        let caps = util::tool_paths_json();
        let has_ffmpeg = caps
            .get("ffmpeg")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_ffprobe = caps
            .get("ffprobe")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        response::send_json(
            r.stream,
            200,
            &json!({
                "ok": true,
                "ffmpeg": has_ffmpeg,
                "ffprobe": has_ffprobe,
                // the switch can change while the capabilities are kept, so it is read as it is now
                "logging": state().log_enabled.load(Ordering::Relaxed),
            }),
        );
        return Some(false);
    }

    // one poll for the merged controls dock: share-preview state (from the settings file, no monitor probe) plus the live replay-buffer / recording output state
    if path == "/controls-state" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let s = schema::read_settings();
        let sp_avail = schema::test_discord_screenshare_enabled(&s);
        let sp_mode = s
            .get("discord_output_mode")
            .and_then(Value::as_str)
            .unwrap_or("projector");
        let sp_proj = s
            .get("discord_projector_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sp_enabled = sp_avail && sp_mode == "projector" && sp_proj;

        let rb_res = obs_request::invoke("GetReplayBufferStatus", None, 3000);
        let rec_res = obs_request::invoke("GetRecordStatus", None, 3000);
        // mute state of the three inputs the Settings > Audio switches drive; null when an input is missing from the scene
        let mic_arg = json!({ "inputName": OVERLAY_SCENE_MIC_SOURCE_NAME });
        let desk_arg = json!({ "inputName": OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME });
        let disc_arg = json!({ "inputName": OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME });
        let mic_mute = obs_request::invoke("GetInputMute", Some(&mic_arg), 1500);
        let desk_mute = obs_request::invoke("GetInputMute", Some(&desk_arg), 1500);
        let disc_mute = obs_request::invoke("GetInputMute", Some(&disc_arg), 1500);

        let opt_bool = |res: &obs_request::ObsResult, field: &str| -> Value {
            if res.ok {
                res.data
                    .as_ref()
                    .and_then(|d| d.get(field))
                    .and_then(Value::as_bool)
                    .map(Value::Bool)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        };
        let record_ms = if rec_res.ok {
            rec_res
                .data
                .as_ref()
                .and_then(|d| d.get("outputDuration"))
                .and_then(Value::as_i64)
                .map(|v| json!(v))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };

        response::send_json(
            r.stream,
            200,
            &json!({
                "micMuted": opt_bool(&mic_mute, "inputMuted"),
                "desktopMuted": opt_bool(&desk_mute, "inputMuted"),
                "discordMuted": opt_bool(&disc_mute, "inputMuted"),
                "ok": true,
                "sharePreviewAvailable": sp_avail,
                "sharePreviewEnabled": sp_enabled,
                "replayBufferActive": opt_bool(&rb_res, "outputActive"),
                "recordActive": opt_bool(&rec_res, "outputActive"),
                "recordMs": record_ms,
                // the disk buffer answers the replay buffer status from the plugin without asking obs, so only the requests obs itself answers say whether it can be reached
                "obsConnected": rec_res.ok || mic_mute.ok || desk_mute.ok || disc_mute.ok,
            }),
        );
        return Some(false);
    }

    // what the home page shows besides live state: clip count and size, this week's per-day counts, and the room left on the clips drive
    if path == "/home/summary" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        response::send_json(r.stream, 200, &library::get_home_summary_payload());
        return Some(false);
    }

    if path == "/duplicate-clip" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let raw = r.q("file", "");
        let Some(selected) = library::resolve_safe_clip_path(&raw) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("common.badFilename", &[]) }),
            );
            return Some(false);
        };
        let res = library::duplicate_clip(&selected);
        let ok = res.get("ok").and_then(Value::as_bool) == Some(true);
        response::send_json(r.stream, if ok { 200 } else { 400 }, &res);
        return Some(false);
    }

    if let Some(raw_enc) = path.strip_prefix("/file/") {
        let decoded = urlencoding::decode(raw_enc)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw_enc.to_string());
        let selected = library::get_editor_source(&decoded).map(|s| (s.name, s.full));
        return Some(response::serve_preview_path(r.stream, r.req, selected));
    }

    if path == "/clip-audio" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let name = r.q("name", "");
        response::send_json(r.stream, 200, &clip_audio_tracks::describe(&name, false));
        return Some(false);
    }

    if let Some(raw_enc) = path.strip_prefix("/thumb/") {
        let decoded = urlencoding::decode(raw_enc)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| raw_enc.to_string());
        let Some(selected) = library::get_editor_source(&decoded) else {
            let h = response::no_store_headers(&[("Content-Type", "image/svg+xml")]);
            response::send_bytes(r.stream, 200, "OK", &h, &media::get_placeholder_thumbnail());
            return Some(false);
        };
        let Ok(meta) = fs::metadata(&selected.full) else {
            let h = response::no_store_headers(&[("Content-Type", "image/svg+xml")]);
            response::send_bytes(r.stream, 200, "OK", &h, &media::get_placeholder_thumbnail());
            return Some(false);
        };
        if let Some(thumb) = media::get_cached_thumbnail(&selected.name, &selected.full) {
            let ka = response::wants_keep_alive(r.req);
            let mut h = vec![
                ("Cache-Control".into(), "public, max-age=31536000, immutable".into()),
                ("Content-Type".into(), "image/jpeg".into()),
                (
                    "Connection".into(),
                    if ka { "keep-alive" } else { "close" }.into(),
                ),
            ];
            if ka {
                h.push(("Keep-Alive".into(), "timeout=2, max=32".into()));
            }
            match response::send_file(r.stream, 200, "OK", &h, &thumb) {
                response::SendFileResult::Sent => return Some(ka),
                response::SendFileResult::AbortedAfterHeaders => return Some(false),
                response::SendFileResult::NotSent(_) => {}
            }
        }
        if let Ok(mtime) = meta.modified()
            && std::time::SystemTime::now()
                .duration_since(mtime)
                .unwrap_or_default()
                < std::time::Duration::from_secs(180)
        {
            response::send_plain(r.stream, 404, "Thumbnail not ready");
            return Some(false);
        }
        let h = response::no_store_headers(&[("Content-Type", "image/svg+xml")]);
        response::send_bytes(r.stream, 200, "OK", &h, &media::get_placeholder_thumbnail());
        return Some(false);
    }

    if path == "/screenshots/folder" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        match screenshots::folder(None, false) {
            Ok(dir) => response::send_json(
                r.stream,
                200,
                &json!({ "folder": dir.to_string_lossy().to_string() }),
            ),
            Err(_) => response::send_json(r.stream, 404, &json!({ "ok": false })),
        }
        return Some(false);
    }

    if path == "/screenshots" || path == "/screenshots/file" || path == "/screenshots/thumb" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        if path == "/screenshots" {
            match screenshots::list() {
                Ok(list) => response::send_json(r.stream, 200, &json!({ "screenshots": list })),
                Err(_) => response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": locales::message("clips.theScreenshotsCouldNotBeRead", &[]) }),
                ),
            }
        } else {
            let ver = r.q("v", "");
            let fname = r.q("file", "");
            let Some(file) = screenshots::resolve(&fname, &ver) else {
                response::send_plain(r.stream, 404, "Screenshot not found");
                return Some(false);
            };
            let is_thumb = path == "/screenshots/thumb";
            let target = if is_thumb {
                match screenshots::thumb(&file, "shots", "screenshot", Some(&ver)) {
                    Ok(t) => t,
                    Err(_) => {
                        response::send_json(
                            r.stream,
                            500,
                            &json!({ "ok": false, "message": locales::message("clips.theScreenshotsCouldNotBeRead", &[]) }),
                        );
                        return Some(false);
                    }
                }
            } else {
                file
            };
            // the address includes the file version, so each picture can be cached across grid updates
            let h = vec![
                ("Content-Type".into(), if is_thumb { "image/jpeg" } else { "image/png" }.into()),
                ("Cache-Control".into(), "private, max-age=31536000, immutable".into()),
                ("X-Content-Type-Options".into(), "nosniff".into()),
                ("Connection".into(), "close".into()),
            ];
            let _ = response::send_file(r.stream, 200, "OK", &h, &target);
        }
        return Some(false);
    }

    if path == "/open-clip-folder" || path == "/open-screenshot-folder" || path == "/open-gif-folder"
    {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let dir_res = if path == "/open-screenshot-folder" {
            screenshots::folder(None, true)
        } else if path == "/open-gif-folder" {
            gif_exports::folder(true)
        } else {
            Ok(util::full_path(&config::get_clip_dir()))
        };
        match dir_res {
            Ok(root) if root.is_dir() => match open_folder_in_explorer(&root) {
                Ok(focused) => {
                    response::send_json(r.stream, 200, &json!({ "ok": true, "focused": focused }));
                }
                Err(e) => response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": e.to_string() }),
                ),
            },
            Ok(_) => response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.clipFolderNotFound", &[]) }),
            ),
            Err(e) => response::send_json(
                r.stream,
                500,
                &json!({ "ok": false, "message": e.to_string() }),
            ),
        }
        return Some(false);
    }

    if path == "/open-folder" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let raw = r.q("file", "");
        let Some(selected) = library::resolve_safe_clip_path(&raw) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }),
            );
            return Some(false);
        };
        if !selected.full.is_file() {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }),
            );
            return Some(false);
        }
        match reveal_in_explorer(&selected.full) {
            Ok(focused) => {
                response::send_json(r.stream, 200, &json!({ "ok": true, "focused": focused }));
            }
            Err(e) => response::send_json(
                r.stream,
                500,
                &json!({ "ok": false, "message": e.to_string() }),
            ),
        }
        return Some(false);
    }

    // what the menu of a screenshot card does: delete it, rename it, put it on the clipboard and show it in its folder
    if path == "/screenshots/delete"
        || path == "/screenshots/rename"
        || path == "/screenshots/copy"
        || path == "/screenshots/reveal"
    {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let Some(shot) = screenshots::resolve(&r.q("file", ""), &r.q("v", "")) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("clips.screenshotNotFound", &[]) }),
            );
            return Some(false);
        };
        let res = match path.as_str() {
            "/screenshots/delete" => {
                screenshots::delete(&shot, !is_permanent(r)).map(|kept| json!({ "ok": true, "kept": kept }))
            }
            "/screenshots/rename" => {
                screenshots::rename(&shot, &r.q("to", "")).map(|name| json!({ "ok": true, "name": name }))
            }
            "/screenshots/copy" => screenshots::copy(&shot).map(|()| json!({ "ok": true })),
            _ => reveal_in_explorer(&shot).map(|focused| json!({ "ok": true, "focused": focused })),
        };
        match res {
            Ok(v) => response::send_json(r.stream, 200, &v),
            Err(e) => {
                let msg = if util::is_in_use_io_error(&e) {
                    clip_files::in_use_message()
                } else {
                    e.to_string()
                };
                response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg }));
            }
        }
        return Some(false);
    }

    if path == "/deleted/media" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let Some(selected) = deleted_history::preview_file(&r.q("id", "")) else {
            response::send_plain(r.stream, 404, "Deleted item not found");
            return Some(false);
        };
        let is_gif = Path::new(&selected.name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        if !is_gif {
            return Some(response::serve_preview_path(
                r.stream,
                r.req,
                Some((selected.name, selected.full)),
            ));
        }
        let h = response::no_store_headers(&[("Content-Type", "image/gif")]);
        let _ = response::send_file(r.stream, 200, "OK", &h, &selected.full);
        return Some(false);
    }

    // what the deleted view of the clips page lists and does: restore an item, delete one for good, or empty the whole history
    if path == "/deleted"
        || path == "/deleted/thumb"
        || path == "/deleted/restore"
        || path == "/deleted/remove"
        || path == "/deleted/empty"
    {
        let read = path == "/deleted" || path == "/deleted/thumb";
        let expected_method = if read { "GET" } else { "POST" };
        if r.method() != expected_method {
            response::send_plain(
                r.stream,
                405,
                if read { "GET required" } else { "POST required" },
            );
            return Some(false);
        }
        if path == "/deleted" {
            match deleted_history::list() {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(e) => response::send_json(r.stream, 500, &json!({ "ok": false, "message": e.to_string() })),
            }
        } else if path == "/deleted/thumb" {
            let thumb_res: io::Result<Option<std::path::PathBuf>> =
                match deleted_history::stored_file(&r.q("id", "")) {
                    None => Ok(None),
                    Some((stored, "screenshot")) => {
                        screenshots::thumb(&stored, "shots", "screenshot", None).map(Some)
                    }
                    Some((stored, "gif")) => gif_exports::thumb(&stored).map(Some),
                    Some((stored, _)) => {
                        let fname = stored.file_name().and_then(|s| s.to_str()).unwrap_or("");
                        Ok(media::get_cached_thumbnail(fname, &stored))
                    }
                };
            match thumb_res {
                Ok(Some(t)) => {
                    let h = vec![
                        ("Content-Type".into(), "image/jpeg".into()),
                        ("Cache-Control".into(), "private, max-age=31536000, immutable".into()),
                        ("X-Content-Type-Options".into(), "nosniff".into()),
                        ("Connection".into(), "close".into()),
                    ];
                    let _ = response::send_file(r.stream, 200, "OK", &h, &t);
                }
                Ok(None) => {
                    let h = response::no_store_headers(&[("Content-Type", "image/svg+xml")]);
                    response::send_bytes(r.stream, 200, "OK", &h, &media::get_placeholder_thumbnail());
                }
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e.to_string() }));
                }
            }
        } else {
            let id = r.q("id", "");
            let res = match path.as_str() {
                "/deleted/restore" => deleted_history::restore(&id),
                "/deleted/remove" => deleted_history::remove(&id),
                _ => deleted_history::empty(),
            };
            match res {
                Ok(done) => {
                    let ok = done.get("ok").and_then(Value::as_bool) == Some(true);
                    response::send_json(r.stream, if ok { 200 } else { 409 }, &done);
                }
                Err(e) => response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": e.to_string() }),
                ),
            }
        }
        return Some(false);
    }

    if path == "/delete" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let deleted = library::delete_clip(&r.q("file", ""), !is_permanent(r));
        if deleted.status == 200 {
            response::send_json(
                r.stream,
                200,
                &json!({
                    "ok": true,
                    "name": deleted.name,
                    "kept": deleted.kept,
                    "warning": deleted.warning,
                }),
            );
        } else {
            response::send_json(
                r.stream,
                deleted.status,
                &json!({ "ok": false, "message": deleted.message }),
            );
        }
        return Some(false);
    }

    // the gifs of the clips page: the list, the file and the first-frame thumb of each card, an export from the clip menu, and what the menu of a gif card does
    if path == "/gifs" || path == "/gifs/file" || path == "/gifs/thumb" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        if path == "/gifs" {
            match gif_exports::list() {
                Ok(list) => response::send_json(r.stream, 200, &json!({ "gifs": list })),
                Err(_) => response::send_json(
                    r.stream,
                    500,
                    &json!({ "ok": false, "message": locales::message("clips.theGifsCouldNotBeRead", &[]) }),
                ),
            }
        } else {
            let Some(file) = gif_exports::resolve(&r.q("file", "")) else {
                response::send_plain(r.stream, 404, "GIF not found");
                return Some(false);
            };
            let is_thumb = path == "/gifs/thumb";
            let target = if is_thumb {
                match gif_exports::thumb(&file) {
                    Ok(t) => t,
                    Err(_) => {
                        response::send_json(
                            r.stream,
                            500,
                            &json!({ "ok": false, "message": locales::message("clips.theGifsCouldNotBeRead", &[]) }),
                        );
                        return Some(false);
                    }
                }
            } else {
                file
            };
            // the address carries the size and time of the file, as for screenshots, so the browser keeps each picture instead of reading it again on every paint of the grid
            let h = vec![
                ("Content-Type".into(), if is_thumb { "image/jpeg" } else { "image/gif" }.into()),
                ("Cache-Control".into(), "private, max-age=31536000, immutable".into()),
                ("X-Content-Type-Options".into(), "nosniff".into()),
                ("Connection".into(), "close".into()),
            ];
            let _ = response::send_file(r.stream, 200, "OK", &h, &target);
        }
        return Some(false);
    }

    if path == "/gifs/export"
        || path == "/gifs/delete"
        || path == "/gifs/rename"
        || path == "/gifs/copy"
        || path == "/gifs/reveal"
    {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        if path == "/gifs/export" {
            let Ok(start) = r.q("start", "").parse::<f64>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("clips.invalidGifRange", &[]) }),
                );
                return Some(false);
            };
            let Ok(end) = r.q("end", "").parse::<f64>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("clips.invalidGifRange", &[]) }),
                );
                return Some(false);
            };
            match gif_exports::export(&r.q("file", ""), start, end) {
                Ok(made) => {
                    let size = gif_exports::folder(false)
                        .ok()
                        .and_then(|d| fs::metadata(d.join(&made)).ok())
                        .map(|m| m.len() as i64)
                        .unwrap_or(0);
                    let title = locales::message("clips.gifExported", &[]);
                    let detail = locales::message(
                        "clips.sizeSavedToTheGifsSection",
                        &[("size", util::format_bytes(size))],
                    );
                    let stem = Path::new(&made)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&made);
                    let media_url = format!(
                        "/gifs/file?file={}&v={size}",
                        urlencoding::encode(&made)
                    );
                    let popup = json!({
                        "icon": "gif",
                        "media": media_url,
                        "text": stem,
                        "detail": detail,
                        "action": {
                            "label": locales::message("clips.goToGif", &[]),
                            "kind": "reveal-gif",
                            "file": made,
                        }
                    });
                    // the popup over the obs window, so it is seen from any view; the clips page shows its own toast only when that popup could not be shown
                    let shown = done_popups::show("done", &title, Some(popup));
                    if !shown {
                        let _ = notifications::add(
                            "info",
                            "",
                            &title,
                            &format!("{made}\n{detail}"),
                            "",
                            None,
                        );
                    }
                    response::send_json(
                        r.stream,
                        200,
                        &json!({ "ok": true, "file": made, "size": size, "popup": shown }),
                    );
                }
                Err(msg) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg })),
            }
            return Some(false);
        }

        let Some(gif) = gif_exports::resolve(&r.q("file", "")) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("clips.gifNotFound", &[]) }),
            );
            return Some(false);
        };
        let res = match path.as_str() {
            "/gifs/delete" => {
                gif_exports::delete(&gif, !is_permanent(r)).map(|kept| json!({ "ok": true, "kept": kept }))
            }
            "/gifs/rename" => {
                gif_exports::rename(&gif, &r.q("to", "")).map(|name| json!({ "ok": true, "name": name }))
            }
            "/gifs/copy" => gif_exports::copy(&gif).map(|()| json!({ "ok": true })),
            _ => reveal_in_explorer(&gif).map(|focused| json!({ "ok": true, "focused": focused })),
        };
        match res {
            Ok(v) => response::send_json(r.stream, 200, &v),
            Err(e) => {
                let msg = if util::is_in_use_io_error(&e) {
                    clip_files::in_use_message()
                } else {
                    e.to_string()
                };
                response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg }));
            }
        }
        return Some(false);
    }

    if path == "/clipboard" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let file = r.q("file", "");
        let res = trim::set_file_clipboard(&file);
        response::send_json(
            r.stream,
            if res.ok { 200 } else { 400 },
            &trim::trim_result_to_json(&res),
        );
        return Some(false);
    }

    if path == "/rename" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let _rg = rename_gate().lock().unwrap_or_else(|e| e.into_inner());
        let Some(selected) = library::resolve_safe_clip_path(&r.q("file", "")) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.sourceClipNotFound", &[]) }),
            );
            return Some(false);
        };
        if !selected.full.is_file() {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.sourceClipNotFound", &[]) }),
            );
            return Some(false);
        }
        let Some(req_new_name) = library::get_safe_filename(&r.q("to", "")) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("clips.badNewFilename", &[]) }),
            );
            return Some(false);
        };
        if req_new_name == selected.name {
            response::send_json(r.stream, 200, &json!({ "ok": true, "name": req_new_name }));
            return Some(false);
        }
        // the name is all a rename changes; the pages keep the extension, and a clip under another one would be read as another kind of file
        let ext_old = Path::new(&selected.name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let ext_new = Path::new(&req_new_name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if !ext_old.eq_ignore_ascii_case(ext_new) {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("clips.aRenameKeepsTheFileType", &[]) }),
            );
            return Some(false);
        }
        // a renamed clip stays in its own folder, and the name stays unique across the clip folder and its game folders
        let dir = selected.full.parent().unwrap_or_else(|| Path::new("."));
        let new_name = match clip_files::available_name(&req_new_name, |cand| {
            !(cand.eq_ignore_ascii_case(&selected.name)
                && cand.eq_ignore_ascii_case(&req_new_name))
                && (library::name_taken(cand, None) || dir.join(cand).exists())
        }) {
            Ok(n) => n,
            Err(msg) => {
                response::send_json(r.stream, 400, &json!({ "ok": false, "message": msg }));
                return Some(false);
            }
        };
        if new_name == selected.name {
            response::send_json(r.stream, 200, &json!({ "ok": true, "name": new_name }));
            return Some(false);
        }
        let new_path = dir.join(&new_name);
        if new_path.to_string_lossy().len() >= 260 {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("clips.thatNameIsTooLong2", &[]) }),
            );
            return Some(false);
        }
        // a change of capitals only is the same file to windows, so it is not a name another clip already has
        let case_only = new_name.eq_ignore_ascii_case(&selected.name);
        let view_q = r.q("view", "");
        let editor_view = if view_q == "clips" || view_q == "home" {
            Some(view_q.as_str())
        } else {
            None
        };
        let req_id = upload_state::new_request_id();
        let _reservation = match job_coordinator::try_reserve(
            &req_id,
            &selected.name,
            &selected.full,
            "rename",
            Some(&new_path),
            editor_view,
        ) {
            Ok(res) => res,
            Err(busy) => {
                response::send_json(r.stream, 409, &json!({ "ok": false, "message": busy }));
                return Some(false);
            }
        };
        let mut file_id: Option<String> = None;
        let mut io_err: Option<io::Error> = None;
        let commit_res = job_coordinator::commit(&req_id, || {
            let mv = clip_files::change_source(&selected.full, || {
                // a restore from deleted history or a save can take the name between the check above and here
                if !case_only && (new_path.exists() || library::name_taken(&new_name, None)) {
                    return Err(io::Error::other(locales::message(
                        "clips.aFileWithThatNameAlready",
                        &[],
                    )));
                }
                file_id = clip_renames::identity(&selected.full);
                clip_files::move_when_free(&selected.full, &new_path)?;
                Ok(())
            });
            if let Err(e) = mv {
                let msg = e.to_string();
                io_err = Some(e);
                return Err(msg);
            }
            // called immediately after change_source drops its coordinator lock so updating editor tracking cannot deadlock
            job_coordinator::rename_editor_source(&selected.full, &new_path, editor_view);
            Ok(())
        });
        match commit_res {
            Ok(()) => {
                let root = library::library_root(dir);
                if !clip_renames::move_metadata(&root, &selected.full, &new_path, file_id.as_deref())
                {
                    clip_folder_worker::poke();
                }
                library::invalidate_cache();
                response::send_json(r.stream, 200, &json!({ "ok": true, "name": new_name }));
            }
            Err(_) if io_err.as_ref().is_some_and(util::is_in_use_io_error) => {
                response::send_json(
                    r.stream,
                    409,
                    &json!({ "ok": false, "message": clip_files::in_use_message() }),
                );
            }
            Err(msg) => {
                log::write(&format!("/rename failed: {msg}"));
                response::send_json(r.stream, 500, &json!({ "ok": false, "message": msg }));
            }
        }
        return Some(false);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpRequest, RouteRequest};
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn clips_route_returns_400_on_invalid_game_filter() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (mut server_stream, _) = listener.accept().unwrap();

        let mut query = HashMap::new();
        query.insert("offset".into(), "0".into());
        query.insert("limit".into(), "10".into());
        query.insert("game".into(), "bad!game".into());
        let mut req = HttpRequest {
            method: "GET".into(),
            path: "/clips".into(),
            query,
            headers: HashMap::new(),
            body: String::new(),
            upload_length: 0,
            upload_reader: None,
        };
        let mut rr = RouteRequest {
            stream: &mut server_stream,
            req: &mut req,
        };
        let handled = handle(&mut rr);
        assert_eq!(handled, Some(false));
        drop(server_stream);

        let mut reader = BufReader::new(&mut client);
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        assert!(status.starts_with("HTTP/1.1 400"), "expected 400, got {status}");
        let mut rest = String::new();
        let _ = reader.read_to_string(&mut rest);
        assert!(rest.contains(&locales::message("clips.invalidGameFilter", &[])));
    }
}
