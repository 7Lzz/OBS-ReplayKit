// games domain: what is captured, the game catalog and the game every clip and screenshot is filed under
pub mod capture_timeline;
pub mod catalog_artwork;
pub mod clip_games;
pub mod game_catalog;
pub mod icons;
pub mod launcher_games;
pub mod roblox_experiences;
pub mod routes;
pub mod steam_data;
pub mod steam_games;
pub mod sys;

pub use clip_games::{
    bind_save, copy as copy_capture, forget_capture, is_current, matches_game, native_file, observe, prior_identity, public_summary, read_capture,
    recognition_on, refreshed_retag, saved_disk, stamp, status, valid_game_id, write_capture,
};
pub use roblox_experiences::state as roblox_state;
pub use routes::handle as handle_game_routes;
pub use steam_games::refresh as refresh_steam_games;
