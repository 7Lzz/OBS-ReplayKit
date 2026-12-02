// install the bundled obs shaderfilter plugin used by replaykit motion blur
use crate::bundled_files;
use crate::config;
use crate::obs;
use replaykit_shared::windows_env;
use std::fs;
use std::path::{Path, PathBuf};

const PLUGIN_DLL_REL: &str = "obs-plugins/64bit/obs-shaderfilter.dll";
const PLUGIN_PDB_REL: &str = "obs-plugins/64bit/obs-shaderfilter.pdb";
const PLUGIN_DATA_REL: &str = "data/obs-plugins/obs-shaderfilter";

fn in_obs(relative: &str) -> PathBuf {
    let mut p = config::programfiles_obs_dir().to_path_buf();
    for seg in relative.split('/') {
        p.push(seg);
    }
    p
}

fn plugin_dll() -> PathBuf {
    in_obs(PLUGIN_DLL_REL)
}

fn plugin_data() -> PathBuf {
    in_obs(PLUGIN_DATA_REL)
}

// the shader the motion blur filter of the scene points at
pub fn motion_blur_shader() -> PathBuf {
    plugin_data().join("examples").join("motion_blur.shader")
}

fn composite_blur_targets() -> Vec<PathBuf> {
    let obs_dir = config::programfiles_obs_dir();
    vec![
        obs_dir.join("obs-plugins").join("64bit").join("obs-composite-blur.dll"),
        obs_dir.join("obs-plugins").join("64bit").join("obs-composite-blur.pdb"),
        obs_dir.join("data").join("obs-plugins").join("obs-composite-blur"),
        config::programdata()
            .join("obs-studio")
            .join("plugins")
            .join("obs-composite-blur"),
    ]
}

// what this plugin and the composite blur it replaced put into obs, which an uninstall takes away
pub fn installed_paths() -> Vec<PathBuf> {
    let mut out = vec![plugin_dll(), in_obs(PLUGIN_PDB_REL), plugin_data()];
    out.extend(composite_blur_targets());
    out
}

fn allowed_archive_member(rel_text: &str) -> bool {
    rel_text == PLUGIN_DLL_REL
        || rel_text == PLUGIN_PDB_REL
        || rel_text.starts_with("data/obs-plugins/obs-shaderfilter/")
}

pub fn is_shaderfilter_installed() -> bool {
    let Ok(zip_path) = config::shaderfilter_zip() else {
        return false;
    };
    zip_path.is_file()
        && verify_archive(&zip_path, None)
        && bundled_files::is_current(
            &zip_path,
            config::programfiles_obs_dir(),
            "",
            Some(&allowed_archive_member),
            None,
        )
}

fn verify_archive(path: &Path, mut log: Option<&mut dyn FnMut(&str)>) -> bool {
    let actual = match windows_env::sha256_file_hex(path) {
        Ok(h) => h,
        Err(e) => {
            if let Some(ref mut l) = log {
                l(&format!("OBS Shaderfilter archive could not be read: {e}"));
            }
            return false;
        }
    };
    if !actual.eq_ignore_ascii_case(config::SHADERFILTER_ZIP_SHA256) {
        if let Some(ref mut l) = log {
            l(&format!("OBS Shaderfilter archive hash mismatch: {actual}"));
        }
        return false;
    }
    true
}

// extract obs shaderfilter from the bundled archive into the obs install root.
pub fn install_shaderfilter_plugin(log: &mut dyn FnMut(&str)) -> bool {
    let dll = plugin_dll();
    if is_shaderfilter_installed() {
        log(&format!("OBS Shaderfilter already installed at {}", dll.display()));
        return true;
    }
    let obs_dir = config::programfiles_obs_dir();
    if !obs::core_installed_at(obs_dir) {
        log(&format!(
            "OBS is not installed at {} (no bin\\64bit\\obs64.exe); skipping OBS Shaderfilter",
            obs_dir.display()
        ));
        return false;
    }
    let Ok(zip_path) = config::shaderfilter_zip() else {
        return false;
    };
    if !zip_path.is_file() {
        log(&format!(
            "{} is not bundled in assets; skipping OBS Shaderfilter",
            zip_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return false;
    }
    if !verify_archive(&zip_path, Some(log)) {
        return false;
    }

    log(&format!(
        "extracting {} -> {}",
        zip_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        obs_dir.display()
    ));

    match bundled_files::install(
        &zip_path,
        obs_dir,
        Some(log),
        "",
        Some(&allowed_archive_member),
        None,
    ) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            log(&format!("OBS Shaderfilter extraction failed: {e}"));
            return false;
        }
    }

    if !dll.is_file() {
        log(&format!(
            "OBS Shaderfilter extraction finished but {} is missing",
            dll.display()
        ));
        return false;
    }
    let shader = motion_blur_shader();
    if !shader.is_file() {
        log(&format!(
            "OBS Shaderfilter extraction finished but {} is missing",
            shader.display()
        ));
        return false;
    }

    log(&format!("installed OBS Shaderfilter -> {}", dll.display()));
    log(&format!("                        + {}", shader.display()));
    true
}

// remove the retired composite blur plugin previously used by replaykit.
pub fn remove_composite_blur_plugin(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    for target in composite_blur_targets() {
        let is_dir = target.is_dir();
        let is_file = target.is_file();
        if !is_dir && !is_file {
            continue;
        }
        let res = if is_dir {
            fs::remove_dir_all(&target)
        } else {
            fs::remove_file(&target)
        };
        match res {
            Ok(()) => log(&format!("removed retired Composite Blur path: {}", target.display())),
            Err(e) => {
                ok = false;
                log(&format!(
                    "warn: could not remove retired Composite Blur path {}: {e}",
                    target.display()
                ));
            }
        }
    }
    ok
}

// install the current motion blur plugin and remove the retired one.
pub fn install_replaykit_motion_blur_plugin(log: &mut dyn FnMut(&str)) -> bool {
    let removed = remove_composite_blur_plugin(log);
    let installed = install_shaderfilter_plugin(log);
    removed && installed
}
