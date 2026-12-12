// shared constants and logic compiled into helper, setup, share-window, process-host, and xtask; xtask sync-shared reads values.rs to write the C++ headers and helper-endpoint.js
#![recursion_limit = "512"]
pub mod audio_volume;
pub mod gpu_encoder;
pub mod helper_endpoint;
pub mod language_match;
pub mod message_catalog;
pub mod obs_ini;
pub mod overlay_scene;
pub mod schema_data;
pub mod state_layout;
pub mod theme_engine;
pub mod values;
pub mod win32_common;
pub mod windows_env;
