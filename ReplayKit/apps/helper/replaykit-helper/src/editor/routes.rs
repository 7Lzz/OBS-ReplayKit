// the routes of the clip editor: presets, drafts, its session, imported media, trims, renders and subtitles
use crate::clips::{clip_audio_tracks, clip_filmstrip};
use crate::editor::{
    audio_imports, drafts, file_pickers, job_coordinator, media_imports, presets, speech,
    trim::{self, RenderOptions},
    video_imports, voiceover,
};
use crate::http::{RouteRequest, response};
use crate::locales;
use crate::log;
use crate::storage::{compress_overwrite, compression, file_util};
use serde_json::{Value, json};
use std::fs;
use uuid::Uuid;

fn try_read_flag(value: &str) -> Option<bool> {
    let trimmed = value.trim();
    match trimmed {
        "0" => Some(false),
        "1" => Some(true),
        _ => {
            if trimmed.eq_ignore_ascii_case("true") {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") {
                Some(false)
            } else {
                None
            }
        }
    }
}

fn is_guid_d(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && Uuid::parse_str(s).is_ok()
}

fn parse_non_neg_i32(raw: &str) -> Option<i32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i32>().ok()
}

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();

    // auto subtitles: one-time download of speech engine and model plus word-timing jobs
    if matches!(
        path.as_str(),
        "/speech/status" | "/speech/install" | "/speech/transcribe" | "/speech/job" | "/speech/cancel"
    ) {
        let post = path != "/speech/status" && path != "/speech/job";
        let expected = if post { "POST" } else { "GET" };
        if r.method() != expected {
            response::send_plain(r.stream, 405, &format!("{expected} required"));
            return Some(false);
        }
        match path.as_str() {
            "/speech/status" => {
                let v = speech::status(&r.q("model", ""));
                response::send_json(r.stream, 200, &v);
            }
            "/speech/install" => {
                let v = speech::start_install(&r.q("model", ""));
                response::send_json(r.stream, 200, &v);
            }
            "/speech/job" => {
                let v = speech::job_status(&r.q("id", ""));
                response::send_json(r.stream, 200, &v);
            }
            "/speech/cancel" => {
                let v = speech::cancel(&r.q("id", ""));
                response::send_json(r.stream, 200, &v);
            }
            _ => {
                // tracks is a comma list of the audio streams to listen to together
                let tracks_raw = r.q("tracks", "");
                let from_res = r.q("start", "").trim().parse::<f64>();
                let to_res = r.q("end", "").trim().parse::<f64>();
                let mut tracks = Vec::new();
                let mut parsed = from_res.is_ok() && to_res.is_ok();
                for part in tracks_raw.split(',') {
                    if let Ok(one) = part.trim().parse::<i32>() {
                        tracks.push(one);
                    } else {
                        parsed = false;
                    }
                }
                let (Ok(start), Ok(end)) = (from_res, to_res) else {
                    response::send_json(
                        r.stream,
                        400,
                        &json!({ "ok": false, "message": locales::message("editor.badRequest", &[]) }),
                    );
                    return Some(false);
                };
                if !parsed {
                    response::send_json(
                        r.stream,
                        400,
                        &json!({ "ok": false, "message": locales::message("editor.badRequest", &[]) }),
                    );
                    return Some(false);
                }
                let started = speech::start_transcribe(
                    &r.q("file", ""),
                    start,
                    end,
                    tracks,
                    &r.q("language", ""),
                    &r.q("model", ""),
                );
                let code = if started.get("ok").and_then(Value::as_bool) == Some(true) {
                    200
                } else {
                    400
                };
                response::send_json(r.stream, code, &started);
            }
        }
        return Some(false);
    }

    // record tab voiceover recording from settings mic or picked device
    if matches!(path.as_str(), "/voiceover/start" | "/voiceover/level" | "/voiceover/stop") {
        let post = path != "/voiceover/level";
        let expected = if post { "POST" } else { "GET" };
        if r.method() != expected {
            response::send_plain(r.stream, 405, &format!("{expected} required"));
            return Some(false);
        }
        let answer = match path.as_str() {
            "/voiceover/start" => voiceover::start(&r.q("device", "")),
            "/voiceover/level" => voiceover::level(),
            _ => voiceover::stop(r.q("keep", "") == "1"),
        };
        let code = if answer.get("ok").and_then(Value::as_bool) == Some(true) {
            200
        } else {
            400
        };
        response::send_json(r.stream, code, &answer);
        return Some(false);
    }

    // editor presets: subtitle styles and video looks
    if path == "/editor-presets" || path == "/editor-presets/save" {
        if path == "/editor-presets" && r.method() == "GET" {
            let listed = presets::list();
            let code = if listed.get("ok").and_then(Value::as_bool) == Some(true) {
                200
            } else {
                500
            };
            response::send_json(r.stream, code, &listed);
            return Some(false);
        }
        if path == "/editor-presets/save" && r.method() == "POST" {
            let saved = presets::save(&r.q("kind", ""), r.body());
            let code = if saved.get("ok").and_then(Value::as_bool) == Some(true) {
                200
            } else {
                400
            };
            response::send_json(r.stream, code, &saved);
            return Some(false);
        }
        response::send_plain(r.stream, 405, "GET or POST required");
        return Some(false);
    }

    // unsaved editor drafts, one per clip
    if path == "/drafts" || path.starts_with("/drafts/") {
        if path == "/drafts" && r.method() == "GET" {
            response::send_json(r.stream, 200, &drafts::list());
            return Some(false);
        }
        if path == "/drafts/get" && r.method() == "GET" {
            let (status, got) = drafts::get(&r.q("file", ""));
            response::send_json(r.stream, status, &got);
            return Some(false);
        }
        if path == "/drafts/save" && r.method() == "POST" {
            let Ok(edit) = serde_json::from_str::<Value>(r.body()) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("editor.badEdit", &[]) }),
                );
                return Some(false);
            };
            if !edit.is_object() {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("editor.badEdit", &[]) }),
                );
                return Some(false);
            }
            let saved = drafts::save(&r.q("file", ""), &edit);
            let code = if saved.get("ok").and_then(Value::as_bool) == Some(true) {
                200
            } else {
                400
            };
            response::send_json(r.stream, code, &saved);
            return Some(false);
        }
        if path == "/drafts/delete" && r.method() == "POST" {
            let removed = drafts::delete(&r.q("file", ""));
            let code = if removed.get("ok").and_then(Value::as_bool) == Some(true) {
                200
            } else {
                400
            };
            response::send_json(r.stream, code, &removed);
            return Some(false);
        }
        response::send_plain(r.stream, 405, "GET or POST required");
        return Some(false);
    }

    if path == "/editor/session" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let Ok(body) = serde_json::from_str::<Value>(r.body()) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badEditorSession", &[]) }),
            );
            return Some(false);
        };
        let view = body.get("view").and_then(Value::as_str).unwrap_or("");
        let id = body.get("id").and_then(Value::as_str).unwrap_or("");
        let action = body.get("action").and_then(Value::as_str).unwrap_or("");
        if (view != "clips" && view != "home") || !is_guid_d(id) {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badEditorSession", &[]) }),
            );
            return Some(false);
        }
        if action == "register" {
            job_coordinator::register_editor(view, id);
            response::send_json(r.stream, 200, &json!({ "ok": true }));
            return Some(false);
        }
        let rev = body.get("revision").and_then(Value::as_i64).unwrap_or(0);
        if rev <= 0 || (action != "add" && action != "clear") {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badEditorSession", &[]) }),
            );
            return Some(false);
        }
        let mut paths = Vec::new();
        if action == "add" {
            let Some(names) = body.get("names").and_then(Value::as_array) else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("editor.badEditorSources", &[]) }),
                );
                return Some(false);
            };
            if names.is_empty() || names.len() > 128 {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("editor.badEditorSources", &[]) }),
                );
                return Some(false);
            }
            for name in names {
                let selected = name
                    .as_str()
                    .and_then(video_imports::resolve_editor_source)
                    .filter(|c| c.full.is_file());
                let Some(sel) = selected else {
                    response::send_json(
                        r.stream,
                        400,
                        &json!({ "ok": false, "message": locales::message("editor.anEditorSourceIsUnavailable", &[]) }),
                    );
                    return Some(false);
                };
                paths.push(sel.full);
            }
        }
        let res = job_coordinator::update_editor(
            view,
            id,
            rev,
            if action == "clear" { None } else { Some(&paths) },
        );
        match res {
            Ok(()) => response::send_json(r.stream, 200, &json!({ "ok": true, "message": "" })),
            Err(err) => response::send_json(r.stream, 409, &json!({ "ok": false, "message": err })),
        }
        return Some(false);
    }

    if path == "/audio-track" {
        let key = r.q("key", "");
        let idx = r.q("i", "");
        return Some(response::serve_audio_track(r.stream, r.req, &key, &idx));
    }

    if path == "/audio-peaks" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let Some(peaks) = clip_audio_tracks::peaks_path_for(&r.q("key", ""), &r.q("i", "")) else {
            response::send_plain(r.stream, 404, "Peaks not found");
            return Some(false);
        };
        match fs::read(&peaks) {
            Ok(bytes) => {
                let h = response::no_store_headers(&[("Content-Type", "application/json; charset=utf-8")]);
                response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            }
            Err(_) => response::send_plain(r.stream, 404, "Peaks not found"),
        }
        return Some(false);
    }

    // external audio imports: picker, upload, status, audio stream, peaks, clip audio
    if path == "/import-audio/pick" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let mut room = parse_non_neg_i32(&r.q("max", "")).unwrap_or(0) as usize;
        if !(1..=crate::editor::limits::AUDIO_ROWS_MAX).contains(&room) {
            room = crate::editor::limits::AUDIO_ROWS_MAX;
        }
        let picked = file_pickers::pick_audio_files();
        if picked.is_empty() {
            response::send_json(r.stream, 200, &json!({ "ok": false, "cancelled": true }));
            return Some(false);
        }
        let started: Vec<Value> = picked
            .iter()
            .take(room)
            .map(|f| audio_imports::begin_from_path(f))
            .collect();
        let skipped = picked.len() - started.len();
        response::send_json(
            r.stream,
            200,
            &json!({ "ok": true, "files": started, "skipped": skipped }),
        );
        return Some(false);
    }

    if path == audio_imports::UPLOAD_PATH {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let name = r.q("name", "");
        let (status, imported) = audio_imports::begin_from_upload(r.req, &name);
        response::send_json(r.stream, status, &imported);
        return Some(false);
    }

    if path == "/import-audio/status" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        response::send_json(r.stream, 200, &audio_imports::describe(&r.q("id", "")));
        return Some(false);
    }

    if path == "/import-audio/file" {
        let p = audio_imports::path_for(&r.q("id", ""));
        return Some(response::serve_audio_file(r.stream, r.req, p.as_deref()));
    }

    if path == "/import-audio/peaks" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let Some(peaks) = audio_imports::peaks_path_for(&r.q("id", "")) else {
            response::send_plain(r.stream, 404, "Peaks not found");
            return Some(false);
        };
        match fs::read(&peaks) {
            Ok(bytes) => {
                let h = response::no_store_headers(&[("Content-Type", "application/json; charset=utf-8")]);
                response::send_bytes(r.stream, 200, "OK", &h, &bytes);
            }
            Err(_) => response::send_plain(r.stream, 404, "Peaks not found"),
        }
        return Some(false);
    }

    if path == "/import-audio/clip" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let Some(clip) = video_imports::resolve_editor_source(&r.q("name", "")).filter(|c| c.full.is_file()) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("editor.thatClipWasNotFound", &[]) }),
            );
            return Some(false);
        };
        let path_str = clip.full.to_string_lossy().to_string();
        response::send_json(r.stream, 200, &audio_imports::begin_from_path(&path_str));
        return Some(false);
    }

    // external video import from disk
    if path == "/import-video/pick" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let picked = file_pickers::pick_files(
            &file_pickers::video_picker_title(),
            &file_pickers::video_filter(),
            false,
        );
        if picked.is_empty() {
            response::send_json(r.stream, 200, &json!({ "ok": false, "cancelled": true }));
            return Some(false);
        }
        response::send_json(r.stream, 200, &video_imports::from_path(&picked[0]));
        return Some(false);
    }

    // overlay pictures and gifs
    if path == media_imports::UPLOAD_PATH {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let name = r.q("name", "");
        let (status, made) = media_imports::from_upload(r.req, &name);
        response::send_json(r.stream, status, &made);
        return Some(false);
    }

    if path == "/import-media/pick" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let picked = file_pickers::pick_files(
            &file_pickers::media_picker_title(),
            &file_pickers::media_filter(),
            true,
        );
        if picked.is_empty() {
            response::send_json(r.stream, 200, &json!({ "ok": false, "cancelled": true }));
            return Some(false);
        }
        let added: Vec<Value> = picked
            .iter()
            .take(8)
            .map(|f| media_imports::from_path(f))
            .collect();
        let skipped = picked.len() - added.len();
        response::send_json(
            r.stream,
            200,
            &json!({ "ok": true, "files": added, "skipped": skipped }),
        );
        return Some(false);
    }

    if path == "/import-media/file" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let Some(media) = media_imports::path_for(&r.q("id", "")) else {
            response::send_plain(r.stream, 404, "Media not found");
            return Some(false);
        };
        let headers = response::no_store_headers(&[
            ("Content-Type", media_imports::content_type(&media)),
            ("Cache-Control", "private, max-age=31536000, immutable"),
        ]);
        if response::send_file(r.stream, 200, "OK", &headers, &media).is_not_sent() {
            response::send_plain(r.stream, 404, "Media not found");
        }
        return Some(false);
    }

    // editor timeline filmstrip
    if path == "/clip-filmstrip" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        response::send_json(r.stream, 200, &clip_filmstrip::describe(&r.q("name", ""), false));
        return Some(false);
    }

    if path == "/film-strip" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let Some(strip) = clip_filmstrip::path_for(&r.q("key", "")) else {
            response::send_plain(r.stream, 404, "Film strip not found");
            return Some(false);
        };
        let headers = vec![
            (
                "Cache-Control".into(),
                "public, max-age=31536000, immutable".into(),
            ),
            ("Content-Type".into(), "image/jpeg".into()),
            ("Connection".into(), "close".into()),
        ];
        if response::send_file(r.stream, 200, "OK", &headers, &strip).is_not_sent() {
            response::send_plain(r.stream, 404, "Film strip not found");
        }
        return Some(false);
    }

    if path == "/trim" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let file = r.q("file", "");
        let mode = r.q("mode", "copy");
        // precise=1 -> re-encode for frame-accurate cuts. precise=0 (default) -> stream-copy, keyframe-snapped (fast lossless).
        let (Some(precise), Some(remove_audio)) = (
            try_read_flag(&r.q("precise", "0")),
            try_read_flag(&r.q("removeAudio", "0")),
        ) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badRequest", &[]) }),
            );
            return Some(false);
        };
        let (Ok(start_sec), Ok(end_sec)) = (
            r.q("start", "").trim().parse::<f64>(),
            r.q("end", "").trim().parse::<f64>(),
        ) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badStartEnd", &[]) }),
            );
            return Some(false);
        };

        // the audio edits of the editor come as json in the body; no body means the audio is left as it is
        let mut edit_body: Option<Value> = None;
        if !r.body().trim().is_empty() {
            match serde_json::from_str::<Value>(r.body()) {
                Ok(v) if v.is_object() => edit_body = Some(v),
                _ => {
                    response::send_json(
                        r.stream,
                        400,
                        &json!({ "ok": false, "message": locales::message("editor.badAudioEdit", &[]) }),
                    );
                    return Some(false);
                }
            }
        }
        // a member that is null is the same as one that is not there
        let field = |key: &str| -> Option<&Value> {
            edit_body
                .as_ref()
                .and_then(|o| o.get(key))
                .filter(|v| !v.is_null())
        };
        let audio_edit = field("audio");
        let video_edit = field("video");
        let subtitle_edit = field("subtitles");
        let look_edit = field("look");
        let layer_edit = field("layers");

        let Ok(video_speed) = r.q("speed", "1").trim().parse::<f64>() else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badSpeed", &[]) }),
            );
            return Some(false);
        };
        let mut frame_time = -1.0;
        if mode.eq_ignore_ascii_case("screenshot") {
            let Ok(ft) = r.q("time", "").trim().parse::<f64>() else {
                response::send_json(
                    r.stream,
                    400,
                    &json!({ "ok": false, "message": locales::message("editor.badScreenshotTime", &[]) }),
                );
                return Some(false);
            };
            frame_time = ft;
        }
        // the render settings of the editor, each left out to keep what the video has
        let (Some(render_height), Some(render_fps), Some(render_kbps)) = (
            parse_non_neg_i32(&r.q("height", "0")),
            parse_non_neg_i32(&r.q("fps", "0")),
            parse_non_neg_i32(&r.q("bitrate", "0")),
        ) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.badRequest", &[]) }),
            );
            return Some(false);
        };
        let render = RenderOptions {
            height: render_height,
            fps: render_fps,
            bitrate_kbps: render_kbps,
        };
        let (Ok(picture_scale), Ok(picture_rotation)) = (
            r.q("pictureScale", "1").trim().parse::<f64>(),
            r.q("pictureRotation", "0").trim().parse::<f64>(),
        ) else {
            response::send_json(
                r.stream,
                400,
                &json!({ "ok": false, "message": locales::message("editor.invalidVideoTransform", &[]) }),
            );
            return Some(false);
        };
        let aspect = r.q("aspect", "original");
        let result = trim::invoke_clip_trim(
            &file,
            start_sec,
            end_sec,
            &mode,
            precise,
            remove_audio,
            audio_edit,
            video_speed,
            video_edit,
            subtitle_edit,
            look_edit,
            layer_edit,
            &aspect,
            frame_time,
            render,
            picture_scale,
            picture_rotation,
        );
        let code = if result.ok { 200 } else { 400 };
        response::send_json(r.stream, code, &trim::trim_result_to_json(&result));
        return Some(false);
    }

    if path == "/trim/keyframes" {
        if r.method() != "GET" {
            response::send_plain(r.stream, 405, "GET required");
            return Some(false);
        }
        let result = trim::get_clip_keyframe_times(&r.q("file", ""));
        let code = if result.ok {
            200
        } else if result.pending {
            202
        } else {
            400
        };
        response::send_json(r.stream, code, &trim::keyframe_result_to_json(&result));
        return Some(false);
    }

    if path == "/compress-overwrite" {
        if r.method() != "POST" {
            response::send_plain(r.stream, 405, "POST required");
            return Some(false);
        }
        let file = r.q("file", "");
        let mode = r.q("mode", "smaller");
        let scale_height = r.q("scaleHeight", "0").parse::<i32>().unwrap_or(0);
        let Some(selected) = file_util::resolve_safe_clip_path(&file, None).filter(|c| c.full.is_file()) else {
            response::send_json(
                r.stream,
                404,
                &json!({ "ok": false, "message": locales::message("common.clipNotFound", &[]) }),
            );
            return Some(false);
        };
        let existing_mode = compression::get_compress_marker(&selected.full).mode;
        if existing_mode == "slow" {
            response::send_json(
                r.stream,
                409,
                &json!({
                    "ok": false,
                    "message": locales::message("editor.alreadyAtMaximumCompressionSlowMode", &[]),
                    "alreadyCompressed": true,
                    "existingMode": "slow",
                }),
            );
            return Some(false);
        }
        if existing_mode == "fast" && mode == "fast" {
            response::send_json(
                r.stream,
                409,
                &json!({
                    "ok": false,
                    "message": locales::message("editor.alreadyFastCompressedChooseSmallerFor", &[]),
                    "alreadyCompressed": true,
                    "existingMode": "fast",
                }),
            );
            return Some(false);
        }
        let result = compress_overwrite::start_compress_overwrite_file(
            &selected,
            &mode,
            scale_height,
            None,
            None,
            None,
        );
        log::write(&format!(
            "/compress-overwrite({}, mode={mode}, scaleHeight={scale_height}) -> {result}",
            selected.name
        ));
        let code = if result.get("ok").and_then(Value::as_bool) == Some(true) {
            200
        } else if result.get("busy").and_then(Value::as_bool) == Some(true) {
            409
        } else {
            400
        };
        response::send_json(r.stream, code, &result);
        return Some(false);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpRequest;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn speech_transcribe_malformed_query_returns_400_without_panic() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        for (start, end, tracks) in [
            ("notanumber", "5.0", "0"),
            ("0.0", "", "0"),
            ("0.0", "5.0", "0,bad"),
        ] {
            let mut client = TcpStream::connect(addr).unwrap();
            let (mut server_stream, _) = listener.accept().unwrap();

            let mut query = HashMap::new();
            query.insert("start".into(), start.into());
            query.insert("end".into(), end.into());
            query.insert("tracks".into(), tracks.into());
            query.insert("file".into(), "demo.mp4".into());
            let mut req = HttpRequest {
                method: "POST".into(),
                path: "/speech/transcribe".into(),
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
            assert!(
                status.starts_with("HTTP/1.1 400"),
                "expected 400 for ({start},{end},{tracks}), got {status}"
            );
            let mut rest = String::new();
            let _ = reader.read_to_string(&mut rest);
        }
    }
}
