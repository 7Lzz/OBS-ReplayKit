// turns off the updater of obs itself, so obs only changes version when a replaykit release moves obs-versions.json and its add-ons with it. obs 32 and 33 both read this file at startup (obs-main.cpp: disable_updater beside bin\) and then skip the startup check, grey out help > check for updates and repair, and hide the update settings
use crate::config;
use crate::obs;
use std::fs;
use std::path::PathBuf;

const MARKER_TEXT: &str = "OBS ReplayKit turned off the OBS updater so OBS stays on a version ReplayKit supports. ReplayKit updates OBS itself when it supports a newer one. Uninstalling ReplayKit removes this file.\r\n";

pub fn marker_path() -> PathBuf {
    config::programfiles_obs_dir().join("disable_updater.txt")
}

pub fn lock(mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    let obs_dir = config::programfiles_obs_dir();
    if !obs::core_installed_at(obs_dir) {
        if let Some(ref mut l) = log {
            l(&format!(
                "OBS is not installed at {}; no OBS updater to turn off",
                obs_dir.display()
            ));
        }
        return false;
    }
    let path = marker_path();
    if path.is_file() && fs::read_to_string(&path).ok().as_deref() == Some(MARKER_TEXT) {
        if let Some(ref mut l) = log {
            l(&format!("OBS updater already off: {}", path.display()));
        }
        return true;
    }
    match fs::write(&path, MARKER_TEXT.as_bytes()) {
        Ok(()) => {
            if let Some(ref mut l) = log {
                l(&format!("turned off the OBS updater: {}", path.display()));
            }
            true
        }
        Err(e) => {
            if let Some(ref mut l) = log {
                l(&format!("warn: could not turn off the OBS updater: {e}"));
            }
            false
        }
    }
}
