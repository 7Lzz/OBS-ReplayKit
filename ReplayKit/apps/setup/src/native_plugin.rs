// installs the bundled ReplayKit plugin (window chrome, tray menu, notifications, hotkeys) -- unlike the other obs plugins here, this one is first-party: compiled from source at release time and packed into the setup bundle, nothing to download.
use crate::config;
use crate::installer;
use crate::obs_versions;
use crate::win32;
use replaykit_shared::windows_env;
use std::fs;
use std::path::{Path, PathBuf};

// true when this build carries a plugin to install
pub fn is_bundled() -> bool {
    config::replaykit_plugin_dll_bundled()
        .map(|p| p.is_file())
        .unwrap_or(false)
}

// obs 33 reads plugins\replaykit\replaykit.dll first and marks the bin\64bit copy legacy, while older obs only reads bin\64bit, so the layout follows the line of the installed obs
fn target_path(modern: bool) -> PathBuf {
    let dir = &config::get().replaykit_plugin_dir;
    if modern {
        dir.join("replaykit.dll")
    } else {
        dir.join("bin").join("64bit").join("replaykit.dll")
    }
}

// the installed plugin is byte for byte the bundled one
pub fn is_current(require_plain_file: bool) -> bool {
    let Ok(Some(line)) = obs_versions::current_line() else {
        return false;
    };
    let Ok(bundled) = config::replaykit_plugin_dll_bundled() else {
        return false;
    };
    let target = target_path(line.modern_plugins);
    if !bundled.is_file() || !target.is_file() {
        return false;
    }
    if require_plain_file && win32::is_reparse_point(&target) {
        return false;
    }
    let Ok(h1) = windows_env::sha256_file_hex(&bundled) else {
        return false;
    };
    let Ok(h2) = windows_env::sha256_file_hex(&target) else {
        return false;
    };
    h1.eq_ignore_ascii_case(&h2)
}

// copy the bundled replaykit.dll into obss no-admin plugin search path; assumes obs is already closed (the apply flow closes it first), since the dll would otherwise be locked, same as updating any other loaded plugin.
pub fn install_replaykit_plugin(log: &mut dyn FnMut(&str)) -> bool {
    let Ok(bundled) = config::replaykit_plugin_dll_bundled() else {
        return false;
    };
    if !bundled.is_file() {
        let name = bundled.file_name().and_then(|s| s.to_str()).unwrap_or("replaykit.dll");
        log(&format!("(no {name} bundled, skipping the plugin)"));
        return false;
    }

    let Ok(Some(line)) = obs_versions::current_line() else {
        log("warn: the OBS version could not be read, so where OBS loads the ReplayKit plugin from is unknown");
        return false;
    };
    let modern = line.modern_plugins;
    let target = target_path(modern);
    let already_current = is_current(true);
    if !already_current {
        let copy_res = (|| -> std::io::Result<()> {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            // a virus scanner or the indexer can hold a freshly closed dll for a moment, so the copy is tried again for a while before it counts as failed
            installer::write_with_retry(|| {
                fs::copy(&bundled, &target)?;
                Ok(())
            })
        })();
        if let Err(e) = copy_res {
            log(&format!("warn: could not install the replaykit plugin: {e}"));
            return false;
        }
        if !is_current(false) {
            log("warn: the installed replaykit plugin is not the bundled one after the copy");
            return false;
        }
    }

    remove_legacy_tray_plugins(log);
    // a copy in the other layout is from before obs changed line; obs 33 skips it, but an older obs would load it instead of this one
    neutralize_legacy_dll(&target_path(!modern), log);
    let prefix = if already_current {
        "ReplayKit plugin already current -> "
    } else {
        "installed -> "
    };
    log(&format!("{prefix}{}", target.display()));
    if !already_current {
        log("    OBS will load it on next launch (the ReplayKit window, notifications and tray menu come from it)");
    }
    true
}

// the plugin used to be replaykit-tray.dll, first in its own plugins\replaykit-tray\ folder and later beside the current dll. obs loads whatever it finds, so a leftover copy is loaded next to the new one and every tray item it registers appears twice. renaming rather than only deleting matters because a rename still succeeds on a dll obs currently has loaded, which is what stops it coming back on the next launch even when the delete cannot happen.
pub fn remove_legacy_tray_plugins(log: &mut dyn FnMut(&str)) {
    let cfg = config::get();
    neutralize_legacy_dll(&cfg.replaykit_tray_legacy_dll_in_current_dir, log);
    neutralize_legacy_dll(
        &cfg.replaykit_tray_legacy_plugin_dir
            .join("bin")
            .join("64bit")
            .join("replaykit-tray.dll"),
        log,
    );

    if !cfg.replaykit_tray_legacy_plugin_dir.is_dir() {
        return;
    }
    match fs::remove_dir_all(&cfg.replaykit_tray_legacy_plugin_dir) {
        Ok(()) => {
            log(&format!(
                "removed legacy plugin folder -> {}",
                cfg.replaykit_tray_legacy_plugin_dir.display()
            ));
        }
        Err(e) => {
            log(&format!(
                "warn: legacy plugin folder left in place (its dll is disabled): {e}"
            ));
        }
    }
}

fn neutralize_legacy_dll(path: &Path, log: &mut dyn FnMut(&str)) {
    if !path.is_file() {
        return;
    }
    match fs::remove_file(path) {
        Ok(()) => {
            log(&format!("removed legacy plugin -> {}", path.display()));
            return;
        }
        Err(e) => {
            log(&format!("legacy plugin is locked, disabling instead: {e}"));
        }
    }

    let disabled = PathBuf::from(format!("{}.disabled", path.display()));
    let _ = fs::remove_file(&disabled);
    match fs::rename(path, &disabled) {
        Ok(()) => {
            log(&format!("disabled legacy plugin -> {}", disabled.display()));
        }
        Err(e) => {
            log(&format!(
                "warn: could not disable legacy plugin {}: {e}",
                path.display()
            ));
        }
    }
}
