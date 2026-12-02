// post-install sanity check that the replaykit browser html landed
use crate::config;

// canonical files we expect under dock_target. anything else the walker copies is fine; this is just the sanity-check set.
const REQUIRED_FILES: &[&str] = &["controls.html", "controls_app.html", "clips.html"];

// count how many of the canonical dock files landed. logs a warning for any missing one so an install failure shows up in apply output instead of as a confusing "couldnt load that page" inside obs.
pub fn verify_dock_install(mut log: Option<&mut dyn FnMut(&str)>) -> usize {
    let dir = config::dock_target();
    if !dir.is_dir() {
        if let Some(ref mut l) = log {
            l(&format!("warn: {} does not exist after install", dir.display()));
        }
        return 0;
    }

    let mut present = 0usize;
    let mut missing = Vec::new();
    for &name in REQUIRED_FILES {
        if dir.join(name).is_file() {
            present += 1;
        } else {
            missing.push(name);
        }
    }

    if let Some(ref mut l) = log {
        if !missing.is_empty() {
            l(&format!("warn: dock install missing: {}", missing.join(", ")));
        } else {
            l(&format!("-> {} ({present} file(s))", dir.display()));
        }
    }
    present
}
