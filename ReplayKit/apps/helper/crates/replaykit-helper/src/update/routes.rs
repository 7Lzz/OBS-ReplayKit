// update check, release notes, apply, progress and version HTTP routes
use crate::http::request::RouteRequest;
use crate::http::response;
use crate::locales;
use crate::notifications;
use crate::update::{obs_update, updater};
use serde_json::{Value, json};

pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    let path = r.path().to_string();
    match path.as_str() {
        "/update/check" => {
            if r.method() != "GET" && r.method() != "POST" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            let manual = r.q("manual", "") == "1";
            let status = updater::get_update_status(manual);
            if manual {
                updater::show_badge(&status);
            }
            response::send_json(r.stream, 200, &status);
            Some(false)
        }
        "/update/notes" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            let installed = match updater::normalize_version(&updater::get_installed_version()) {
                Ok(v) => v,
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                    return Some(false);
                }
            };
            match updater::get_release_for_version(&installed) {
                Ok(Some(release)) => {
                    let name = if release.name.is_empty() {
                        format!("ReplayKit {installed}")
                    } else {
                        release.name
                    };
                    let title = locales::message("update.nameInstalled", &[("name", name)]);
                    let key = format!("whats-new:{installed}");
                    let mut snapshot = notifications::add("info", &key, &title, &release.body, &release.html_url, None);
                    let added_id = snapshot
                        .get("items")
                        .and_then(Value::as_array)
                        .and_then(|items| {
                            items.iter().find_map(|i| {
                                if i.get("key").and_then(Value::as_str) == Some(key.as_str()) {
                                    i.get("id").and_then(Value::as_str).map(ToOwned::to_owned)
                                } else {
                                    None
                                }
                            })
                        });
                    if let Some(ref id) = added_id {
                        snapshot = notifications::mark_read(id);
                    }
                    if let Some(obj) = snapshot.as_object_mut() {
                        obj.insert(
                            "id".into(),
                            added_id.map(Value::String).unwrap_or(Value::Null),
                        );
                    }
                    response::send_json(r.stream, 200, &snapshot);
                }
                Ok(None) => {
                    response::send_json(
                        r.stream,
                        404,
                        &json!({
                            "ok": false,
                            "message": locales::message("update.noReleaseNotesFoundForVersion", &[("version", installed)]),
                        }),
                    );
                }
                Err(e) => {
                    response::send_json(r.stream, 500, &json!({ "ok": false, "message": e }));
                }
            }
            Some(false)
        }
        "/update/startup-check" => {
            if r.method() != "GET" && r.method() != "POST" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &updater::get_startup_update_status());
            Some(false)
        }
        "/update/auto-check" => {
            if r.method() != "GET" && r.method() != "POST" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &updater::get_auto_update_status(false));
            Some(false)
        }
        "/update/apply" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let automatic = r.q("automatic", "") == "1";
            response::send_json(r.stream, 200, &updater::apply_update(automatic));
            Some(false)
        }
        "/update/progress" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            response::send_json(r.stream, 200, &updater::get_progress());
            Some(false)
        }
        "/update/install-result" => {
            if r.method() != "GET" && r.method() != "POST" {
                response::send_plain(r.stream, 405, "GET or POST required");
                return Some(false);
            }
            let attempt = r.q("attempt", "");
            let opt = if attempt.is_empty() { None } else { Some(attempt.as_str()) };
            response::send_json(r.stream, 200, &updater::get_install_result(opt));
            Some(false)
        }
        "/update/install-result/ack" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let attempt = r.q("attempt", "");
            let opt = if attempt.is_empty() { None } else { Some(attempt.as_str()) };
            response::send_json(r.stream, 200, &updater::mark_install_result_seen(opt));
            Some(false)
        }
        "/update/open-prompt" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let version = r.q("version", "");
            response::send_json(r.stream, 200, &updater::open_update_prompt_window_json(&version));
            Some(false)
        }
        "/update/later" => {
            if r.method() != "POST" {
                response::send_plain(r.stream, 405, "POST required");
                return Some(false);
            }
            let mut version = r.q("version", "");
            if version.trim().is_empty() && !r.body().trim().is_empty() {
                match serde_json::from_str::<Value>(r.body()) {
                    Ok(body) => {
                        if let Some(v) = body.get("version").and_then(Value::as_str) {
                            version = v.to_string();
                        }
                    }
                    Err(e) => {
                        response::send_json(r.stream, 400, &json!({ "ok": false, "message": e.to_string() }));
                        return Some(false);
                    }
                }
            }
            match updater::set_update_prompt_dismissed(&version) {
                Ok(v) => response::send_json(r.stream, 200, &v),
                Err(e) => response::send_json(r.stream, 400, &json!({ "ok": false, "message": e })),
            }
            Some(false)
        }
        "/version" => {
            response::send_json(
                r.stream,
                200,
                &json!({
                    "ok": true,
                    "version": updater::get_installed_version(),
                    "obsVersion": obs_update::installed_version_string(),
                }),
            );
            Some(false)
        }
        _ => None,
    }
}
