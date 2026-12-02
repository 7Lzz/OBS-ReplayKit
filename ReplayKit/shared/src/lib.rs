// shared constants and logic compiled into both the helper and the setup installer; scripts/sync_shared.ps1 also reads values.rs to write the C++ headers and helper-endpoint.js
pub mod audio_volume;
pub mod gpu_encoder;
pub mod language_match;
pub mod message_catalog;
pub mod obs_ini;
pub mod overlay_scene;
pub mod state_layout;
pub mod values;
pub mod windows_env;
