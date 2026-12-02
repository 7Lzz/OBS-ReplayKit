// discord and share preview domain: share window, projector parking, cover card, cable unmute, go-live watcher, rich presence and http routes
pub mod discord_presence;
pub mod discord_projector;
pub mod discord_routes;
pub mod discord_stream_worker;
pub mod projector_native;
pub mod share_cable_mute;
pub mod share_cover;
pub mod share_window;

use serde_json::Value;

// adapter trait so cross-domain calls work whether parallel modules return Value or Result<Value, String>
trait IntoValueResult {
    fn into_value_result(self) -> Result<Value, String>;
}

impl IntoValueResult for Value {
    fn into_value_result(self) -> Result<Value, String> {
        Ok(self)
    }
}

impl IntoValueResult for Result<Value, String> {
    fn into_value_result(self) -> Result<Value, String> {
        self
    }
}

pub(crate) fn read_settings_compat() -> Result<Value, String> {
    IntoValueResult::into_value_result(crate::settings::read_settings())
}

pub(crate) fn normalize_compat(val: &Value) -> Result<Value, String> {
    IntoValueResult::into_value_result(crate::settings::normalize(val))
}

pub(crate) fn get_share_preview_flags_compat() -> Value {
    IntoValueResult::into_value_result(crate::settings::get_share_preview_flags())
        .unwrap_or_else(|_| serde_json::json!({ "ok": false, "available": false, "enabled": false }))
}

pub fn share_window_hold_for_obs_return(seconds: i32, reason: &str) {
    share_window::hold_for_obs_return(seconds, reason);
}

pub fn share_window_state() -> Value {
    share_window::state()
}

pub fn share_window_send(cmd: &str) -> Value {
    share_window::send(cmd, 500)
}

pub fn share_window_sync_from_settings(norm: &Value) {
    let presence_on = norm
        .get("discordRichPresence")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    discord_presence::set_enabled(presence_on);
    let rec_on = norm
        .get("gameRecognition")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    discord_presence::set_game_recognition(rec_on);

    let enabled = discord_projector::test_discord_screenshare_enabled(norm)
        && norm.get("discord_output_mode").and_then(Value::as_str) == Some("projector")
        && norm.get("discord_projector_enabled").and_then(Value::as_bool) == Some(true);
    if enabled {
        if share_window::known_window_alive() {
            let keep = share_window::keep_seconds(Some(norm));
            let _ = share_window::send(&format!("KEEP {keep}"), 500);
            share_window::apply_theme(norm);
            share_cover::apply(norm, false);
        }
    } else if share_window::any_running() {
        let _ = discord_projector::disable(Some(norm), "");
    }
}

pub fn discord_projector_start_at_startup() {
    discord_projector::start_at_startup();
}

pub fn discord_projector_start_keep_alive() {
    discord_projector::start_keep_alive();
}

pub fn discord_stream_start() {
    discord_stream_worker::start();
}

pub fn discord_stream_state() -> Value {
    discord_stream_worker::state_json()
}

pub fn discord_stream_held() -> bool {
    discord_stream_worker::held()
}

pub fn discord_presence_start() {
    discord_presence::start();
}

pub fn discord_presence_state() -> Value {
    discord_presence::state_json()
}

pub fn discord_presence_set_enabled(on: bool) {
    discord_presence::set_enabled(on);
}

pub fn discord_presence_seen(
    game_id: Option<&str>,
    game_name: Option<&str>,
    art_url: Option<&str>,
    path: &str,
    capturing: bool,
) {
    discord_presence::seen(game_id, game_name, art_url, path, capturing);
}

pub fn discord_projector_repark(settings: Option<&Value>, title_override: &str) -> Value {
    discord_projector::repark(settings, title_override)
}

pub fn discord_projector_inspect(settings: Option<&Value>, title_override: &str) -> Value {
    discord_projector::inspect(settings, title_override)
}

pub fn discord_projector_disable(settings: Option<&Value>, title_override: &str) -> Value {
    discord_projector::disable(settings, title_override)
}

pub fn discord_projector_stop_share_bridge() {
    discord_projector::stop_share_bridge();
}

pub fn discord_projector_clear_cable_mute() -> i32 {
    discord_projector::clear_cable_mute()
}

pub fn share_cover_apply(settings: &Value, force: bool) {
    share_cover::apply(settings, force);
}

pub fn share_cover_status() -> Value {
    share_cover::status()
}

pub fn handle_discord_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    discord_routes::handle(r)
}
