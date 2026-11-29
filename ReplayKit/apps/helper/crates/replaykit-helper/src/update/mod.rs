// update checks, verified installer download, standalone WebView2 update window, watchdog, OBS update badge, cached setup exe and uninstall
pub mod obs_update;
pub mod prompt_window;
pub mod routes;
pub mod setup_exe;
pub mod uninstall;
pub mod updater;
pub mod watchdog;

use serde_json::Value;

pub fn get_installed_version() -> String {
    updater::get_installed_version()
}

pub fn ready_version() -> String {
    updater::ready_version()
}

pub fn obs_ready_version() -> String {
    obs_update::ready_version()
}

pub fn obs_set_enabled(on: bool) {
    obs_update::set_enabled(on);
}

pub fn get_startup_update_status() -> Value {
    updater::get_startup_update_status()
}

pub fn open_update_prompt_window(version: &str) {
    let _ = updater::open_update_prompt_window_json(version);
}

pub fn preview_badge(version: &str) -> Value {
    updater::preview_badge(version)
}

pub fn obs_preview_badge(version: &str) -> Value {
    obs_update::preview_badge(version)
}

pub fn clear_stale_update_folders() {
    updater::clear_stale_update_folders();
}

pub fn start_polling() {
    updater::start_polling();
}

pub fn stop_polling() {
    updater::stop_polling();
}

pub fn obs_update_start() {
    obs_update::start();
}

pub fn setup_exe_check_at_startup() {
    setup_exe::check_at_startup();
}

pub fn run_update_watchdog(args: &[String]) -> i32 {
    watchdog::run(args)
}

pub fn run_update_prompt_window(version: &str, port: u16, bg_color: &str) -> i32 {
    prompt_window::run(version, port, bg_color)
}

pub fn handle_update_routes(r: &mut crate::http::RouteRequest<'_>) -> Option<bool> {
    routes::handle(r)
}
