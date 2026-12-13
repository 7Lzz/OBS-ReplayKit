// install bundled obs config into %appdata%/obs-studio/. walks assets/obs-studio/ as a 1:1 mirror, pipes text files thru path_rewrite::rewrite_user_paths + transform::apply_preferences before writing
use crate::bongo_cat;
use crate::cleanup;
use crate::config;
use crate::defaults_migration;
use crate::dock;
use crate::error::SetupError;
use crate::ffmpeg_install;
use crate::helper_port;
use crate::input_overlay;
use crate::native_plugin;
use crate::obs;
use crate::obs_downloader;
use crate::obs_update_lock;
use crate::obs_versions;
use crate::path_rewrite;
use crate::prefs::{self, Preferences};
use crate::process_host;
use crate::runtime_transaction::RuntimeTransaction;
use crate::scheduled_task;
use crate::setup_cache;
use crate::setup_locale;
use crate::shader_filter;
use crate::share_window_install;
use crate::shortcuts;
use crate::sleep_override;
use crate::transform;
use crate::tray_pin;
use crate::version_info;
use crate::win32;
use crate::win_capture;
use replaykit_shared::audio_volume;
use replaykit_shared::language_match;
use replaykit_shared::obs_ini;
use replaykit_shared::state_layout;
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

// scene path inside %appdata%\obs-studio\ transformed on fresh installs and patched on runtime updates -- when it already exists, the full installer uses that live file as the transform input so user-added filters and source state survive reinstall/repair installs.
const USER_SCENE_REL: &str = r"basic\scenes\Untitled.json";
const RUNTIME_VERSION_FILE: &str = "version.json";
const FILE_FLAG_WRITE_THROUGH: u32 = 0x80000000;

fn read_text_file(path: &Path) -> io::Result<String> {
    config::read_text_file_flexible(path)
}

fn is_empty_default_scene(data: &Map<String, Value>) -> bool {
    let Some(sources) = data.get("sources").and_then(Value::as_array) else {
        return false;
    };
    if sources.len() != 1 {
        return false;
    }
    let Some(scene) = sources[0].as_object() else {
        return false;
    };
    if scene.get("id").and_then(Value::as_str) != Some("scene")
        || scene.get("name").and_then(Value::as_str) != Some("Scene")
    {
        return false;
    }
    let Some(settings) = scene.get("settings").and_then(Value::as_object) else {
        return false;
    };
    let items_empty = match settings.get("items") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    let filters_empty = match scene.get("filters") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    let groups_empty = match data.get("groups") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    let transitions_empty = match data.get("transitions") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    let scripts_empty = match data.get("modules").and_then(Value::as_object) {
        None => true,
        Some(m) => match m.get("scripts-tool") {
            None | Some(Value::Null) => true,
            Some(Value::Array(a)) => a.is_empty(),
            _ => false,
        },
    };
    items_empty && filters_empty && groups_empty && transitions_empty && scripts_empty
}

fn install_text_source(src: &Path, rel: &str, dst: &Path) -> Result<(String, bool), SetupError> {
    if rel.eq_ignore_ascii_case(USER_SCENE_REL) && !is_missing_or_empty(dst) {
        let content = read_text_file(dst)?;
        let parsed: Value = serde_json::from_str(content.trim_start_matches('\u{feff}'))?;
        let user_scene = parsed
            .as_object()
            .is_some_and(|obj| !is_empty_default_scene(obj));
        if user_scene {
            return Ok((content, true));
        }
    }
    Ok((read_text_file(src)?, false))
}

// retry a write on a file another process still holds for a moment; obs and its helpers have exited before any caller writes, so what holds it is short lived, such as a scanner reading a file that was just written
pub fn write_with_retry<F>(mut write_fn: F) -> io::Result<()>
where
    F: FnMut() -> io::Result<()>,
{
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match write_fn() {
            Ok(()) => return Ok(()),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(e);
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

// copy src to dst; text files get rewrite_user_paths + apply_preferences first.
fn install_file(src: &Path, rel: &str, dst: &Path, prefs: &Preferences) -> Result<(), SetupError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if config::is_text_ext(src) {
        let (content, user_scene) = install_text_source(src, rel, dst)?;
        let rewritten = path_rewrite::rewrite_user_paths(&content, &config::get().username);
        let transformed = transform::apply_preferences(rel, &rewritten, prefs, user_scene)?;
        write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(dst, transformed.as_bytes()))?;
    } else {
        write_with_retry(|| {
            fs::copy(src, dst)?;
            Ok(())
        })?;
    }
    Ok(())
}

// write the installed ReplayKit runtime version used by the updater.
pub fn write_replaykit_version(log: &mut dyn FnMut(&str)) -> Result<PathBuf, SetupError> {
    let path = config::replaykit_config().join(RUNTIME_VERSION_FILE);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        path.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = (|| -> io::Result<()> {
        write_version(&temporary)?;
        win32::move_file_replace(&temporary, &path)
    })();
    if temporary.is_file() {
        let _ = fs::remove_file(&temporary);
    }
    res?;
    log(&format!("ReplayKit version -> {}", version_info::version()));
    Ok(path)
}

fn version_payload_bytes() -> Vec<u8> {
    let payload = json!({ "version": version_info::version() });
    format!("{}\n", serde_json::to_string_pretty(&payload).unwrap_or_default()).into_bytes()
}

fn write_version(path: &Path) -> io::Result<()> {
    fs::write(path, version_payload_bytes())
}

// arm the in-obs first-run wizard by flipping setupWizardPending in the runtime settings file. the installer calls this only on a genuine first install; an update or a re-run leaves whatever the user already has, so a completed wizard never comes back.
pub fn mark_setup_wizard_pending(log: &mut dyn FnMut(&str)) {
    let path = prefs::runtime_settings_file();
    let res: Result<(), String> = (|| {
        let mut obj = if path.is_file() {
            let raw = fs::read_to_string(&path).map_err(|e| e.to_string())?;
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| e.to_string())?
                .as_object()
                .cloned()
                .unwrap_or_default()
        } else {
            Map::new()
        };
        obj.insert("setupWizardPending".into(), Value::Bool(true));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(obj)).map_err(|e| e.to_string())?
        );
        replaykit_shared::win32_common::write_file_atomic(&path, text.as_bytes())
            .map_err(|e| e.to_string())?;
        log("first-run setup wizard armed");
        Ok(())
    })();
    if let Err(e) = res {
        log(&format!("warn: could not arm the first-run setup wizard: {e}"));
    }
}

// the verified copy of this exe the in-app uninstall and the discord screenshare buttons run; a failure is a warning line the setup window lists as needing attention
pub fn cache_setup_executable(log: &mut dyn FnMut(&str)) -> bool {
    setup_cache::provision(Some(log))
}

// prepares the selected OBS theme (.ovt, user.ini, rk-theme.css) directly in-process via replaykit_shared::theme_engine so elevated setup never spawns the helper executable
pub fn prepare_obs_theme(log: &mut dyn FnMut(&str)) -> Result<(), SetupError> {
    let settings_path = prefs::runtime_settings_file();
    let settings = if settings_path.is_file() && !win32::is_reparse_point(&settings_path) {
        fs::read_to_string(&settings_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    let obs_dir = config::obs_config();
    let dock_dir = config::replaykit_config().join(REPLAYKIT_FOLDER_DOCK_FOLDER);
    let user_themes_dir = config::replaykit_config().join("themes-user");
    let light_label = setup_locale::message("settings.themeLight", &[]);
    replaykit_shared::theme_engine::prepare_for_launch_in(
        &settings,
        obs_dir,
        &dock_dir,
        &user_themes_dir,
        &light_label,
    )
    .map_err(|e| {
        log(&format!("warn: prepare_obs_theme failed: {e}"));
        SetupError::plain(setup_locale::message(
            "settings.theSelectedObsThemeCouldNot",
            &[],
        ))
    })?;
    log("OBS theme prepared before launch");
    Ok(())
}

fn collect_files_recursive(root: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out)?;
        } else if path.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

// mirror assets/obs-studio/ into %appdata%/obs-studio/. returns the file count.
pub fn install_obs_config(prefs: &Preferences, log: &mut dyn FnMut(&str)) -> Result<i32, SetupError> {
    let obs_assets_dir = config::obs_assets_dir()?;
    if !obs_assets_dir.is_dir() {
        log(&format!(
            "warn: {} not found - nothing to install",
            obs_assets_dir.display()
        ));
        return Ok(0);
    }

    migrate_legacy_streamable_state(log)?;
    // before anything is written: the settings of the setup are merged into the existing settings file, which has to be the one in the new place by then
    migrate_state_layout(log);

    let mut all_files = Vec::new();
    collect_files_recursive(&obs_assets_dir, &mut all_files)?;

    let mut count = 0i32;
    for src in all_files {
        let rel = win32::relative_path(&obs_assets_dir, &src)
            .to_string_lossy()
            .into_owned();
        if share_window_install::is_share_window_file(&rel) {
            continue;
        }
        let dst = install_target(&rel);
        install_file(&src, &rel, &dst, prefs)?;
        log(&format!("-> {}", rel.replace('\\', "/")));
        count += 1;
    }
    if share_window_install::install(log) {
        count += 1;
    }
    write_replaykit_version(log)?;
    cache_setup_executable(log);
    cleanup_replaykit_legacy_files(log);
    restore_replaykit_user_state(log);
    Ok(count)
}

fn is_runtime_preserve_rel(rel: &str) -> bool {
    let norm = rel.replace('/', "\\");
    let candidates = [
        format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_SETTINGS_FILE}"),
        format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_CLIPS_DB_FILE}"),
        format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_CLIPS_INDEX_FILE}"),
        format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_COMPRESSION_HISTORY_FILE}"),
    ];
    candidates.iter().any(|c| norm.eq_ignore_ascii_case(c))
}

fn runtime_delete_rels() -> Vec<String> {
    [
        r"scripts\replay_buffer\replay_buffer_saved.mp3",
        r"scripts\replay_buffer\obs-replaykit.ico",
        r"scripts\audio\auto_pick_monitor_device.lua",
        r"scripts\helper\replaykit_update_bootstrap.ps1",
        r"scripts\helper\helper_endpoint.lua",
        // the script jobs that moved into the helper, the plugin and lua itself
        r"scripts\helper\restart_obs.ps1",
        r"scripts\hevc_compat\fix_hevc_tag.ps1",
        r"scripts\hevc_compat\auto_fix_hevc_tag.lua",
        r"scripts\replay_buffer\clip_saved_notification.ps1",
        r"scripts\replay_buffer\clip_saved_notification.lua",
        r"scripts\obs_elevation\hidden_relauncher.vbs",
        r"icons\nav\tab-general.svg",
        // shipped as opus now, and the helper keeps its own wav of it in user-data
        r"sounds\share-card-default.wav",
        // copies of preset files the overlay preview reads from input-overlay-presets
        r"obs-custom-dock\overlay-preview\wasd\wasd.png",
        r"obs-custom-dock\overlay-preview\wasd\wasd-minimal.json",
        r"obs-custom-dock\overlay-preview\mouse\mouse.png",
        r"obs-custom-dock\overlay-preview\mouse\mouse-no-movement.json",
        // the lua scripts, which the plugin took over, and the sounds that sat beside one of them
        r"scripts\replaykit.lua",
        r"scripts\shared_values.lua",
        r"scripts\capture\auto_capture_switch.lua",
        r"scripts\helper\helper_bootstrap.lua",
        r"scripts\helper\helper_config.json",
        r"scripts\obs_elevation\auto_elevate_obs.lua",
        r"scripts\popup_shield\popup_capture_shield.lua",
        r"scripts\recording\recording_hotkey.lua",
        r"scripts\replay_buffer\auto_start_replay_buffer.lua",
        r"scripts\replay_buffer\replay_buffer_save_beep.lua",
        r"scripts\replay_buffer\clipping_saved.mp3",
        r"scripts\replay_buffer\recording_ended_saved.mp3",
        r"scripts\replay_buffer\recording_start_saved.mp3",
        r"scripts\virtual_camera\auto_start_virtual_camera.lua",
        // WebView2LoaderStatic.lib is statically linked into replaykit_helper.dll now
        r"scripts\helper\WebView2Loader.dll",
        // update-art now ships as lossless webp and the helper shares icons\replaykit.ico
        r"obs-custom-dock\update-art.png",
        r"scripts\helper\obs-replaykit.ico",
    ]
    .iter()
    .map(|sub| format!("{REPLAYKIT_FOLDER_NAME}\\{sub}"))
    .collect()
}

// installs made before the streamable/ -> helper/ rename: source name (in the old directory) -> new relative path.
fn legacy_streamable_dir_rel() -> String {
    format!("{REPLAYKIT_FOLDER_NAME}\\scripts\\streamable")
}

fn legacy_streamable_state_rels() -> [(&'static str, String); 3] {
    [
        (
            STATE_LAYOUT_CLIPS_DB_FILE,
            format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_CLIPS_DB_FILE}"),
        ),
        (
            STATE_LAYOUT_CLIPS_INDEX_FILE,
            format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_CLIPS_INDEX_FILE}"),
        ),
        (
            STATE_LAYOUT_HELPER_CONFIG_FILE,
            format!("{REPLAYKIT_FOLDER_NAME}\\{STATE_LAYOUT_HELPER_CONFIG_FILE}"),
        ),
    ]
}

pub fn legacy_streamable_state_path(root: &Path, file: &str) -> Option<PathBuf> {
    if legacy_streamable_state_rels().iter().any(|(k, _)| *k == file) {
        Some(root.join(legacy_streamable_dir_rel()).join(file))
    } else {
        None
    }
}

// the starter settings ship at their old place inside the bundle, the path the transform of the settings is keyed on; on the disk they belong in the user-data folder with the rest of the state
fn install_target(rel: &str) -> PathBuf {
    if is_runtime_preserve_rel(rel) {
        let fname = Path::new(rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(rel);
        return state_layout::path_for(config::replaykit_config(), fname);
    }
    config::obs_config().join(rel)
}

// the settings and the saved state moved out of scripts\ and scripts\helper\, then out of the replaykit folder root, into its user-data folder; this moves what an older install still has in the old places, and a file that cannot be moved yet stays where it is and keeps being used
fn migrate_state_layout(log: &mut dyn FnMut(&str)) {
    let result = state_layout::run(config::replaykit_config(), |msg| log(msg));
    if result.moved > 0 {
        log(&format!(
            "state files moved into {STATE_LAYOUT_FOLDER}: {}",
            result.moved
        ));
    }
}

// keep older state until each destination contains a verified copy.
fn migrate_legacy_streamable_state(log: &mut dyn FnMut(&str)) -> Result<(), SetupError> {
    let dir_rel = legacy_streamable_dir_rel();
    let old_dir = config::obs_config().join(&dir_rel);
    if !old_dir.is_dir() {
        return Ok(());
    }

    let mut can_remove = true;
    for (key, new_rel) in legacy_streamable_state_rels() {
        let old_file = old_dir.join(key);
        let new_file = config::obs_config().join(&new_rel);
        if !old_file.is_file() {
            continue;
        }
        let step_res: Result<(), SetupError> = (|| {
            let existing = state_layout::resolve(config::replaykit_config(), key);
            if existing.is_file() {
                let old_len = fs::metadata(&old_file)?.len();
                let old_hash = file_sha256(&old_file)?;
                if !file_matches(&existing, old_len, &old_hash) {
                    log(&format!("retained distinct legacy state: {}", old_file.display()));
                    can_remove = false;
                }
                return Ok(());
            }
            replace_file(&old_file, &new_file, &uuid::Uuid::new_v4().simple().to_string())?;
            log(&format!(
                "migrated legacy state: {key} -> {}",
                new_rel.replace('\\', "/")
            ));
            Ok(())
        })();
        if step_res.is_err() {
            return Err(setup_locale::error(
                "setup.olderStateCouldNotBeMoved",
                &[("file", key)],
            ));
        }
    }
    if !can_remove {
        return Ok(());
    }
    if win32::is_reparse_point(&old_dir) {
        log(&format!(
            "warn: skipped removing legacy directory link: {}",
            dir_rel.replace('\\', "/")
        ));
        return Ok(());
    }
    match fs::remove_dir_all(&old_dir) {
        Ok(()) => log(&format!(
            "removed legacy directory: {}",
            dir_rel.replace('\\', "/")
        )),
        Err(e) => log(&format!(
            "warn: could not remove legacy directory {}: {e}",
            dir_rel.replace('\\', "/")
        )),
    }
    Ok(())
}

// remove ReplayKit-managed files that were renamed or retired.
pub fn cleanup_replaykit_legacy_files(log: &mut dyn FnMut(&str)) -> i32 {
    let mut removed = 0i32;
    for rel in runtime_delete_rels() {
        let target = config::obs_config().join(&rel);
        if target.is_file() && !win32::is_reparse_point(&target) {
            match fs::remove_file(&target) {
                Ok(()) => {
                    removed += 1;
                    log(&format!("removed legacy: {}", rel.replace('\\', "/")));
                }
                Err(e) => log(&format!(
                    "warn: could not remove legacy {}: {e}",
                    rel.replace('\\', "/")
                )),
            }
        }
    }
    let locale_dir = config::replaykit_config().join("locale");
    if locale_dir.is_dir() && !win32::is_reparse_point(&locale_dir) {
        // the english-keyed tables of earlier releases sat here, one per language; the messages that replaced them live in the messages folder below, which this leaves alone
        match fs::read_dir(&locale_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let file = entry.path();
                    if !file.is_file() {
                        continue;
                    }
                    let is_json = file
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
                    if !is_json {
                        continue;
                    }
                    let code = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    if !language_match::is_code(code) {
                        continue;
                    }
                    match fs::remove_file(&file) {
                        Ok(()) => {
                            removed += 1;
                            log(&format!("removed legacy locale: {code}"));
                        }
                        Err(e) => log(&format!("warn: could not remove legacy locale files: {e}")),
                    }
                }
            }
            Err(e) => log(&format!("warn: could not remove legacy locale files: {e}")),
        }
    }
    removed
}

// recursively restores files from a preserved backup subtree without clobbering existing live files or traversing reparse points
fn restore_tree_missing(src: &Path, dst: &Path, restored: &mut i32, log: &mut dyn FnMut(&str)) {
    if !src.is_dir() || win32::is_reparse_point(src) || win32::is_reparse_point(dst) {
        return;
    }
    let Ok(entries) = fs::read_dir(src) else {
        return;
    };
    for entry in entries.flatten() {
        let from = entry.path();
        if win32::is_reparse_point(&from) {
            continue;
        }
        let Some(name) = from.file_name() else { continue };
        let to = dst.join(name);
        if from.is_dir() {
            restore_tree_missing(&from, &to, restored, log);
        } else if from.is_file() && !to.exists() {
            let res = (|| -> io::Result<()> {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&from, &to)?;
                Ok(())
            })();
            match res {
                Ok(()) => *restored += 1,
                Err(e) => log(&format!(
                    "warn: could not restore {}: {e}",
                    name.to_string_lossy()
                )),
            }
        }
    }
}

// restore user-owned state (user-data/, icons/user/, themes-user/, and legacy flat clip state) after an uninstall/reinstall that kept settings.
pub fn restore_replaykit_user_state(log: &mut dyn FnMut(&str)) -> i32 {
    let mut restored = 0i32;
    let cache_dir = &config::get().replaykit_user_state_cache;
    if !cache_dir.is_dir() || win32::is_reparse_point(cache_dir) {
        return 0;
    }
    let rk_root = config::replaykit_config();

    // restore preserved user-data/ files (skipping regenerated runtime caches and files already present)
    let cached_user_data = cache_dir.join(STATE_LAYOUT_FOLDER);
    if cached_user_data.is_dir() && !win32::is_reparse_point(&cached_user_data)
        && let Ok(entries) = fs::read_dir(&cached_user_data)
    {
        for entry in entries.flatten() {
            let source = entry.path();
            if !source.is_file() || win32::is_reparse_point(&source) {
                continue;
            }
            let Some(file) = source.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if state_layout::is_regenerated(file)
                || state_layout::resolve(rk_root, file).is_file()
            {
                continue;
            }
            let target = state_layout::path_for(rk_root, file);
            let res = (|| -> io::Result<()> {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&source, &target)?;
                Ok(())
            })();
            match res {
                Ok(()) => {
                    restored += 1;
                    log(&format!("restored state: {file}"));
                }
                Err(e) => log(&format!("warn: could not restore state {file}: {e}")),
            }
        }
    }

    // restore preserved user icons and custom themes
    restore_tree_missing(
        &cache_dir.join("icons").join("user"),
        &rk_root.join("icons").join("user"),
        &mut restored,
        log,
    );
    restore_tree_missing(
        &cache_dir.join("themes-user"),
        &rk_root.join("themes-user"),
        &mut restored,
        log,
    );

    // backward compatibility for older uninstallers that saved only flat clip state files at cache root
    for &file in cleanup::REPLAYKIT_RUNTIME_STATE_FILES {
        let source = cache_dir.join(file);
        if !source.is_file()
            || win32::is_reparse_point(&source)
            || state_layout::resolve(rk_root, file).is_file()
        {
            continue;
        }
        let target = state_layout::path_for(rk_root, file);
        let res = (|| -> io::Result<()> {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source, &target)?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                restored += 1;
                log(&format!("restored state: {file}"));
            }
            Err(e) => log(&format!("warn: could not restore state {file}: {e}")),
        }
    }
    restored
}

// write value into target at a dotted path, creating intermediate objects as needed.
fn set_nested(target: &mut Map<String, Value>, dotted: &str, value: Value) {
    let parts: Vec<&str> = dotted.split('.').collect();
    if parts.is_empty() {
        return;
    }
    let mut cursor = target;
    for &part in &parts[..parts.len() - 1] {
        let entry = cursor
            .entry(part.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        cursor = entry.as_object_mut().unwrap();
    }
    cursor.insert(parts[parts.len() - 1].to_string(), value);
}

// scene-source patches applied during auto-update so property fixes (eg. flipping capture_audio on Game Capture) land on existing users without a fresh setup run -- each key is a source name in Untitled.json, each value a flat dotted-path -> value map, and only the listed fields are touched, everything else on that source is left alone. add entries here when a release needs to change a source property on existing installs.
fn scene_source_patch(name: &str) -> Option<Vec<(&'static str, Value)>> {
    if name == OVERLAY_SCENE_GAME_CAPTURE_SOURCE_NAME {
        Some(vec![
            ("settings.capture_audio", json!(false)),
            ("settings.hook_rate", json!(2)),
            ("settings.limit_framerate", json!(true)),
        ])
    } else if name == OVERLAY_SCENE_MIC_SOURCE_NAME {
        Some(vec![
            ("monitoring_type", json!(0)),
            ("monitoring_enabled", json!(false)),
        ])
    } else if name == OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME {
        // listed for the volume repair only, with no fields: it is monitored while Share Preview is on, and the virtual camera script sets its monitoring for the saved Share Preview state each time obs starts, so turning it off here only made that script switch it back on after every update, which also cleared a mute
        Some(vec![])
    } else if name == OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME {
        Some(vec![
            ("monitoring_type", json!(0)),
            ("monitoring_enabled", json!(false)),
        ])
    } else {
        None
    }
}

// patch known ReplayKit-managed sources in the users scene file in place, walking SceneSourcePatches and overwriting only the listed fields; safe when the file is missing or has no matches (returns 0), and skips writing if nothing changed so the mtime doesnt bump for no reason. a save that fails throws, so the update lists the scene settings as not repaired instead of reporting them done.
pub fn apply_scene_patches(log: &mut dyn FnMut(&str)) -> Result<i32, SetupError> {
    let scene_path = config::obs_config().join(USER_SCENE_REL);
    if !scene_path.is_file() {
        return Ok(0);
    }

    let raw = match fs::read_to_string(&scene_path) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("warn: cannot parse scene file for patches: {e}"));
            return Ok(0);
        }
    };
    let mut data: Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(v) => v,
        Err(e) => {
            log(&format!("warn: cannot parse scene file for patches: {e}"));
            return Ok(0);
        }
    };
    let Some(sources) = data.get_mut("sources").and_then(Value::as_array_mut) else {
        return Ok(0);
    };

    let mut patched = 0i32;
    for source_token in sources.iter_mut() {
        let Some(source) = source_token.as_object_mut() else {
            continue;
        };
        let name = source.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let Some(spec) = scene_source_patch(&name) else {
            continue;
        };

        let before = serde_json::to_string(&Value::Object(source.clone())).unwrap_or_default();
        audio_volume::repair_source(source);
        let keys: Vec<&str> = spec.iter().map(|(k, _)| *k).collect();
        for (k, v) in spec {
            set_nested(source, k, v);
        }
        let after = serde_json::to_string(&Value::Object(source.clone())).unwrap_or_default();
        if after != before {
            patched += 1;
            let detail = if !keys.is_empty() {
                keys.join(", ")
            } else {
                "volume".to_string()
            };
            log(&format!("scene patch -> {name}: {detail}"));
        }
    }

    if patched > 0 {
        let text = format!("{}\n", serde_json::to_string_pretty(&data)?);
        write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(&scene_path, text.as_bytes()))?;
    }
    Ok(patched)
}

// an update leaves user.ini as obs saved it apart from what ApplyUserIni owns there: the controls dock row, which moved from a file:// url to the helper, and the exit confirmation the settings pick; every other dock and window key stays. obs is closed while this runs
fn update_controls_dock_url(log: &mut dyn FnMut(&str)) -> bool {
    let path = config::obs_config().join("user.ini");
    if !path.is_file() {
        return true;
    }
    let res: Result<(), SetupError> = (|| {
        let current = config::read_text_file_flexible(&path)?;
        let updated = transform::apply_user_ini(&current, &prefs::load_prefs(false))?;
        if current == updated {
            return Ok(());
        }
        write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(&path, updated.as_bytes()))?;
        log("updated Controls dock URL");
        Ok(())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!("warn: Controls dock URL update skipped: {e}"));
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod test_metrics {
    use std::cell::Cell;

    thread_local! {
        static HASH_PASSES: Cell<usize> = const { Cell::new(0) };
        static SYNC_ALL_CALLS: Cell<usize> = const { Cell::new(0) };
    }

    pub fn reset() {
        HASH_PASSES.with(|c| c.set(0));
        SYNC_ALL_CALLS.with(|c| c.set(0));
    }

    pub fn record_hash() {
        HASH_PASSES.with(|c| c.set(c.get() + 1));
    }

    pub fn record_sync() {
        SYNC_ALL_CALLS.with(|c| c.set(c.get() + 1));
    }

    pub fn counts() -> (usize, usize) {
        (
            HASH_PASSES.with(|c| c.get()),
            SYNC_ALL_CALLS.with(|c| c.get()),
        )
    }
}

fn sha256_bytes_upper(data: &[u8]) -> String {
    #[cfg(test)]
    test_metrics::record_hash();
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02X}")).collect()
}

fn file_sha256(path: &Path) -> io::Result<String> {
    #[cfg(test)]
    test_metrics::record_hash();
    Ok(windows_env::sha256_file_hex(path)?.to_ascii_uppercase())
}

const COPY_BUF_BYTES: usize = 64 * 1024;

// streams src to dst through a 64 KiB buffer while computing SHA-256 in a single pass
pub(crate) fn copy_and_hash_buffered(src: &Path, dst: &Path) -> io::Result<(u64, String)> {
    #[cfg(test)]
    test_metrics::record_hash();
    let mut reader = fs::File::open(src)?;
    let out = fs::File::create(dst)?;
    let mut writer = BufWriter::with_capacity(COPY_BUF_BYTES, out);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    writer.flush()?;
    let hash = hasher.finalize().iter().map(|b| format!("{b:02X}")).collect();
    Ok((total, hash))
}

// streams src to dst through a 64 KiB buffer without re-hashing when the source hash is already known
pub(crate) fn copy_buffered(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut reader = fs::File::open(src)?;
    let out = fs::File::create(dst)?;
    let mut writer = BufWriter::with_capacity(COPY_BUF_BYTES, out);
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;
    Ok(total)
}

fn file_matches(path: &Path, length: u64, hash: &str) -> bool {
    path.is_file()
        && fs::metadata(path).map(|m| m.len()).ok() == Some(length)
        && file_sha256(path)
            .map(|h| h.eq_ignore_ascii_case(hash))
            .unwrap_or(false)
}

fn can_skip_runtime_file(target: &Path, length: u64, hash: &str) -> bool {
    if !target.is_file() || win32::is_reparse_point(target) {
        return false;
    }
    file_matches(target, length, hash)
}

pub fn files_match(expected: &Path, actual: &Path) -> bool {
    let Ok(meta) = fs::metadata(expected) else {
        return false;
    };
    let Ok(hash) = file_sha256(expected) else {
        return false;
    };
    file_matches(actual, meta.len(), &hash)
}

#[cfg(test)]
pub fn verify_file(expected: &Path, actual: &Path) -> Result<(), SetupError> {
    if !files_match(expected, actual) {
        let pstr = actual.display().to_string();
        return Err(setup_locale::error(
            "setup.aCopiedFileDoesNotMatchItsSource",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(())
}

pub fn flush_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_metrics::record_sync();
    let file = OpenOptions::new()
        .write(true)
        .share_mode(1) // FILE_SHARE_READ
        .custom_flags(FILE_FLAG_WRITE_THROUGH)
        .open(path)?;
    file.sync_all()
}

fn stage_runtime_file(
    src: &Path,
    staged: &Path,
    target: &Path,
) -> Result<Option<(u64, String)>, SetupError> {
    if config::is_text_ext(src) {
        let content = read_text_file(src)?;
        let rewritten = path_rewrite::rewrite_user_paths(&content, &config::get().username);
        let bytes = rewritten.into_bytes();
        let length = bytes.len() as u64;
        let hash = sha256_bytes_upper(&bytes);
        if can_skip_runtime_file(target, length, &hash) {
            return Ok(None);
        }
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(staged, &bytes)?;
        return Ok(Some((length, hash)));
    }

    let length = fs::metadata(src)?.len();
    let target_same_len = target.is_file()
        && !win32::is_reparse_point(target)
        && fs::metadata(target).map(|m| m.len()).ok() == Some(length);
    if target_same_len {
        let hash = file_sha256(src)?;
        if file_sha256(target)
            .map(|h| h.eq_ignore_ascii_case(&hash))
            .unwrap_or(false)
        {
            return Ok(None);
        }
        if let Some(parent) = staged.parent() {
            fs::create_dir_all(parent)?;
        }
        let copied = copy_buffered(src, staged)?;
        if copied != length {
            let pstr = staged.display().to_string();
            return Err(setup_locale::error(
                "setup.aStagedFileDoesNotMatchTheBundle",
                &[("path", pstr.as_str())],
            ));
        }
        return Ok(Some((length, hash)));
    }

    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent)?;
    }
    let (copied, hash) = copy_and_hash_buffered(src, staged)?;
    if copied != length {
        let pstr = staged.display().to_string();
        return Err(setup_locale::error(
            "setup.aStagedFileDoesNotMatchTheBundle",
            &[("path", pstr.as_str())],
        ));
    }
    Ok(Some((length, hash)))
}

// a copy in an old location still counts as present, so the bundle never seeds a second state file
fn preserves_runtime_file_in(runtime_root: &Path, relative: &str) -> bool {
    if !is_runtime_preserve_rel(relative) {
        return false;
    }
    let fname = Path::new(relative)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(relative);
    state_layout::resolve(runtime_root, fname).is_file()
}

pub fn replace_file(source: &Path, target: &Path, transaction_id: &str) -> Result<(), SetupError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let incoming = PathBuf::from(format!("{}.replaykit-{transaction_id}.tmp", target.display()));
    let res: Result<(), SetupError> = (|| {
        let source_len = fs::metadata(source)?.len();
        let mut copied_hash = String::new();
        write_with_retry(|| {
            if incoming.is_file() {
                fs::remove_file(&incoming)?;
            }
            let (len, hash) = copy_and_hash_buffered(source, &incoming)?;
            if len != source_len {
                return Err(io::Error::other("copied file length mismatch"));
            }
            copied_hash = hash;
            Ok(())
        })?;
        flush_file(&incoming)?;
        write_with_retry(|| win32::move_file_replace(&incoming, target))?;
        if !file_matches(target, source_len, &copied_hash) {
            let pstr = target.display().to_string();
            return Err(setup_locale::error(
                "setup.aCopiedFileDoesNotMatchItsSource",
                &[("path", pstr.as_str())],
            ));
        }
        Ok(())
    })();
    if incoming.is_file() {
        let _ = fs::remove_file(&incoming);
    }
    res
}

pub fn replace_file_with_hash(
    source: &Path,
    target: &Path,
    transaction_id: &str,
    expected_length: u64,
    expected_hash: &str,
) -> Result<(), SetupError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let incoming = PathBuf::from(format!("{}.replaykit-{transaction_id}.tmp", target.display()));
    let res: Result<(), SetupError> = (|| {
        let mut mismatch = false;
        write_with_retry(|| {
            if incoming.is_file() {
                fs::remove_file(&incoming)?;
            }
            let (len, hash) = copy_and_hash_buffered(source, &incoming)?;
            mismatch = len != expected_length || !hash.eq_ignore_ascii_case(expected_hash);
            Ok(())
        })?;
        if mismatch {
            let pstr = incoming.display().to_string();
            return Err(setup_locale::error(
                "setup.aCopiedFileDoesNotMatchItsSource",
                &[("path", pstr.as_str())],
            ));
        }
        flush_file(&incoming)?;
        write_with_retry(|| win32::move_file_replace(&incoming, target))?;
        if fs::metadata(target).map(|m| m.len()).ok() != Some(expected_length) {
            let pstr = target.display().to_string();
            return Err(setup_locale::error(
                "setup.aCopiedFileDoesNotMatchItsSource",
                &[("path", pstr.as_str())],
            ));
        }
        Ok(())
    })();
    if incoming.is_file() {
        let _ = fs::remove_file(&incoming);
    }
    res
}

// the runtime tree an update installs from. exposed so the updater can preflight it before it closes obs, against the same path InstallReplaykitRuntimeUpdate walks.
pub fn get_runtime_assets_dir() -> io::Result<PathBuf> {
    Ok(config::obs_assets_dir()?.join(REPLAYKIT_FOLDER_NAME))
}

pub fn validate_runtime_assets() -> Result<PathBuf, SetupError> {
    let runtime_src = get_runtime_assets_dir()?;
    if !runtime_src.is_dir() {
        return Err(SetupError::plain(setup_locale::message(
            "setup.thisSetupHasNoReplaykitFiles",
            &[],
        )));
    }
    let helper_source = runtime_src.join(REPLAYKIT_FOLDER_HELPER_EXE);
    let helper_dll = helper_source
        .parent()
        .map(|p| p.join("replaykit_helper.dll"))
        .unwrap_or_default();
    let exe_ok = helper_source.is_file()
        && fs::metadata(&helper_source).map(|m| m.len()).unwrap_or(0) >= 16 * 1024;
    let dll_ok = helper_dll.is_file()
        && fs::metadata(&helper_dll).map(|m| m.len()).unwrap_or(0) >= 256 * 1024;
    if !exe_ok || !dll_ok {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theBundledReplaykitHelperIsMissing",
            &[],
        )));
    }
    Ok(runtime_src)
}

// stage and apply the runtime and config that can be restored together
pub fn install_replaykit_runtime_update(
    transaction: &RuntimeTransaction,
    log: &mut dyn FnMut(&str),
    mut problems: Option<&mut Vec<String>>,
) -> Result<i32, SetupError> {
    validate_runtime_assets()?;
    // obs is brought to the one supported version before any file is copied: the plugins and the process host of this release are made for it, so an obs that cannot get there leaves the old replaykit as it was
    obs_downloader::ensure_obs_version_log(log)?;
    if !obs_versions::is_installed_supported()? {
        let tested = obs_versions::install_line()
            .map(|l| l.tested.to_string())
            .unwrap_or_default();
        let reason = setup_locale::pair(
            "setup.updateNeedsObsVersion",
            &[("version", version_info::version()), ("obs", &tested)],
        );
        return Err(SetupError::from_text(reason));
    }

    let count = copy_runtime_files(transaction, log)?;
    repair_after_runtime_copy(log, problems.as_deref_mut());

    // the defaults this build ships, once per install -- see defaults_migration
    if !defaults_migration::run(log)
        && let Some(ref mut p) = problems
    {
        p.push(setup_locale::message("setup.defaultSettingsPart", &[]));
    }

    Ok(count)
}

// the Update button of the setup window: the same file refresh the in-app updater does, plus the parts only the setup window sets. the obs config stays as obs saved it (profile, hotkeys, scenes, plugin and websocket config), since rebuilding it from the bundle lost whatever the rebuild did not carry back; a file of it that is gone is written from the bundle the way a first install writes it. the setup flow runs the obs version, plugin, tool and default steps around this itself
pub fn update_installed_config(
    transaction: &RuntimeTransaction,
    prefs: &Preferences,
    write_share_choice: bool,
    log: &mut dyn FnMut(&str),
) -> Result<bool, SetupError> {
    migrate_legacy_streamable_state(log)?;
    copy_runtime_files(transaction, log)?;
    seed_missing_obs_config(prefs, log)?;
    let mut problems = Vec::new();
    repair_after_runtime_copy(log, Some(&mut problems));
    let mut ok = problems.is_empty();
    if write_share_choice && !write_share_choice_fn(prefs, log) {
        ok = false;
    }
    if prefs.discord_screenshare_enabled && !point_monitoring_at_share_cable(log) {
        ok = false;
    }
    for problem in problems {
        log(&format!("warn: not repaired: {problem}"));
    }
    Ok(ok)
}

// the runtime files of the bundle, staged and verified first and then swapped in as one transaction, so a failure puts the old files back; returns how many changed
fn copy_runtime_files(
    transaction: &RuntimeTransaction,
    log: &mut dyn FnMut(&str),
) -> Result<i32, SetupError> {
    let runtime_src = validate_runtime_assets()?;
    copy_runtime_files_from(&runtime_src, config::replaykit_config(), transaction, log)
}

fn copy_runtime_files_from(
    runtime_src: &Path,
    runtime_root: &Path,
    transaction: &RuntimeTransaction,
    log: &mut dyn FnMut(&str),
) -> Result<i32, SetupError> {
    let transaction_id = uuid::Uuid::new_v4().simple().to_string();
    let mut files = Vec::new();
    collect_files_recursive(runtime_src, &mut files)?;
    files.sort_by(|a, b| {
        a.to_string_lossy()
            .to_ascii_lowercase()
            .cmp(&b.to_string_lossy().to_ascii_lowercase())
    });
    if files.is_empty() {
        return Err(SetupError::plain(setup_locale::message(
            "setup.theBundledReplaykitRuntimeIsEmpty",
            &[],
        )));
    }

    let mut unchanged = 0i32;
    let mut staged_files: Vec<(String, u64, String)> = Vec::new();
    let mut staged_state: Vec<(String, u64, String)> = Vec::new();
    for src in files {
        let file_rel = win32::relative_path(runtime_src, &src)
            .to_string_lossy()
            .into_owned();
        let rel = format!("{REPLAYKIT_FOLDER_NAME}\\{file_rel}");
        // the share window has its own update path because it can outlive obs
        if share_window_install::is_share_window_file(&rel)
            || file_rel.eq_ignore_ascii_case(RUNTIME_VERSION_FILE)
        {
            continue;
        }
        if preserves_runtime_file_in(runtime_root, &rel) {
            log(&format!("preserve: {}", rel.replace('\\', "/")));
            continue;
        }
        let target_abs = install_target_in(runtime_root, &rel);
        let target_rel = win32::relative_path(runtime_root, &target_abs)
            .to_string_lossy()
            .into_owned();
        let staged = transaction.stage(&target_rel)?;
        let target = transaction.target(&target_rel)?;
        let Some((len, hash)) = stage_runtime_file(&src, &staged, &target)? else {
            unchanged += 1;
            continue;
        };
        // setup can edit seeded state before commit, so the config snapshot owns its rollback
        if is_runtime_preserve_rel(&rel) {
            staged_state.push((target_rel, len, hash));
        } else {
            staged_files.push((target_rel, len, hash));
        }
    }
    log(&format!(
        "staged and verified {} runtime file(s)",
        staged_files.len()
    ));

    let staged_version = transaction.stage(RUNTIME_VERSION_FILE)?;
    if let Some(parent) = staged_version.parent() {
        fs::create_dir_all(parent)?;
    }
    let version_bytes = version_payload_bytes();
    fs::write(&staged_version, &version_bytes)?;
    let version_len = version_bytes.len() as u64;
    let version_hash = sha256_bytes_upper(&version_bytes);
    staged_files.push((RUNTIME_VERSION_FILE.to_string(), version_len, version_hash));

    let prepare_paths: Vec<String> = staged_files.iter().map(|(p, _, _)| p.clone()).collect();
    transaction.prepare(&prepare_paths)?;
    for (relative, len, hash) in staged_files.iter().chain(staged_state.iter()) {
        let src = transaction.stage(relative)?;
        let dst = transaction.target(relative)?;
        replace_file_with_hash(&src, &dst, &transaction_id, *len, hash)?;
        log(&format!(
            "-> {REPLAYKIT_FOLDER_NAME}/{}",
            relative.replace('\\', "/")
        ));
    }

    log(&format!("{unchanged} runtime file(s) were already current"));
    Ok((staged_files.len() as i32 - 1) + staged_state.len() as i32)
}

fn install_target_in(runtime_root: &Path, rel: &str) -> PathBuf {
    if is_runtime_preserve_rel(rel) {
        let fname = Path::new(rel)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(rel);
        return state_layout::path_for(runtime_root, fname);
    }
    // runtime_root is <obs_config>\obs-replayKit; non-preserved files live under runtime_root
    let suffix = rel
        .strip_prefix(REPLAYKIT_FOLDER_NAME)
        .and_then(|s| s.strip_prefix('\\').or_else(|| s.strip_prefix('/')))
        .unwrap_or(rel);
    runtime_root.join(suffix)
}

// repair the config while the runtime journal is still available
fn repair_after_runtime_copy(log: &mut dyn FnMut(&str), mut problems: Option<&mut Vec<String>>) {
    migrate_state_layout(log);
    cache_setup_executable(log);
    restore_replaykit_user_state(log);
    if !update_controls_dock_url(log)
        && let Some(ref mut p) = problems
    {
        p.push(setup_locale::message("setup.updateReplaykitFiles", &[]));
    }

    let scene_res: Result<(), SetupError> = (|| {
        let patched = apply_scene_patches(log)?;
        if patched > 0 {
            log(&format!("scene patches applied: {patched}"));
        }
        let retired = retire_replaykit_script(log)?;
        if retired > 0 {
            log(&format!(
                "replaykit.lua script entry removed from {retired} scene collection(s)"
            ));
        }
        Ok(())
    })();
    if let Err(e) = scene_res {
        log(&format!("warn: scene patch pass failed: {e}"));
        if let Some(ref mut p) = problems {
            p.push(setup_locale::message("setup.sceneSourceSettings", &[]));
        }
    }
}

// the plugin does everything replaykit.lua did, so every scene collection loses the entry obs would load it through, which would otherwise name a file that is gone; a collection that cannot be read now is left for the next update
fn retire_replaykit_script(log: &mut dyn FnMut(&str)) -> Result<i32, SetupError> {
    let scenes = config::obs_config().join("basic").join("scenes");
    if !scenes.is_dir() {
        return Ok(0);
    }
    let mut retired = 0i32;
    for entry in fs::read_dir(&scenes)? {
        let entry = entry?;
        let scene_path = entry.path();
        if !scene_path.is_file() {
            continue;
        }
        let is_json = scene_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }
        let mut data: Value = match fs::read_to_string(&scene_path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                    .map_err(|e| e.to_string())
            }) {
            Ok(v) => v,
            Err(e) => {
                log(&format!(
                    "warn: cannot read {} for the script entry: {e}",
                    scene_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
                ));
                continue;
            }
        };
        let Some(obj) = data.as_object_mut() else {
            continue;
        };
        if !transform::retire_replaykit_script_entry(obj) {
            continue;
        }
        let text = format!("{}\n", serde_json::to_string_pretty(&data)?);
        write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(&scene_path, text.as_bytes()))?;
        retired += 1;
    }
    Ok(retired)
}

// an empty file counts as gone: obs leaves one behind when a write is cut off, and it cannot read it either. a file that cannot be read right now is never counted, so it is never written over
fn is_missing_or_empty(path: &Path) -> bool {
    if !path.is_file() {
        return true;
    }
    match fs::read_to_string(path) {
        Ok(s) => s.trim().is_empty(),
        Err(_) => false,
    }
}

// the obs config files of the bundle that are gone from the live config, written the way a first install writes them. the files of a profile or scene collection obs does not open are left out, so an update never adds an Untitled profile or collection nobody uses; with no user.ini at all obs has no config to keep and everything that is gone is written
fn seed_missing_obs_config(prefs: &Preferences, log: &mut dyn FnMut(&str)) -> Result<i32, SetupError> {
    let obs_assets_dir = config::obs_assets_dir()?;
    let user_ini = config::obs_config().join("user.ini");
    let user_text = if is_missing_or_empty(&user_ini) {
        None
    } else {
        read_text_file(&user_ini).ok()
    };
    let active_profile = user_text
        .as_deref()
        .and_then(|t| obs_ini::get(t, "Basic", "ProfileDir"));
    let active_collection = user_text
        .as_deref()
        .and_then(|t| obs_ini::get(t, "Basic", "SceneCollectionFile"));

    let mut all_files = Vec::new();
    collect_files_recursive(&obs_assets_dir, &mut all_files)?;

    let mut seeded = 0i32;
    for src in all_files {
        let rel = win32::relative_path(&obs_assets_dir, &src)
            .to_string_lossy()
            .into_owned();
        let parts: Vec<&str> = rel.split(['\\', '/']).collect();
        // the runtime copy owns the replaykit folder
        if parts.len() > 1 && parts[0].eq_ignore_ascii_case(REPLAYKIT_FOLDER_NAME) {
            continue;
        }
        let profile_file = parts.len() >= 4
            && parts[0].eq_ignore_ascii_case("basic")
            && parts[1].eq_ignore_ascii_case("profiles");
        let scene_file = parts.len() == 3
            && parts[0].eq_ignore_ascii_case("basic")
            && parts[1].eq_ignore_ascii_case("scenes");
        if user_text.is_some()
            && profile_file
            && !active_profile
                .as_deref()
                .is_some_and(|ap| parts[2].eq_ignore_ascii_case(ap))
        {
            continue;
        }
        if user_text.is_some() && scene_file {
            let p_stem = Path::new(parts[2]).file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let ac_stem = Path::new(active_collection.as_deref().unwrap_or(""))
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if !p_stem.eq_ignore_ascii_case(ac_stem) {
                continue;
            }
        }
        let dst = install_target(&rel);
        if !is_missing_or_empty(&dst) {
            continue;
        }
        // an empty one is moved out of the way first: the scene transform reads a live scene file it finds, and the backup step has kept a copy
        if dst.is_file() {
            write_with_retry(|| fs::remove_file(&dst))?;
        }
        install_file(&src, &rel, &dst, prefs)?;
        log(&format!(
            "-> {} (it was gone, written from the bundle)",
            rel.replace('\\', "/")
        ));
        seeded += 1;
    }
    Ok(seeded)
}

// the discord screenshare box is the one setting the setup window changes on an update; it goes into the settings file as a merge of its two keys, and every other setting stays as it is. a settings file that cannot be read is never written over
fn write_share_choice_fn(prefs: &Preferences, log: &mut dyn FnMut(&str)) -> bool {
    let path = prefs::runtime_settings_file();
    let res: Result<(), SetupError> = (|| {
        let raw = read_text_file(&path)?;
        let mut val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))?;
        let Some(settings) = val.as_object_mut() else {
            return Err(SetupError::plain("settings file is not a JSON object"));
        };
        let mut changed = false;
        if settings.get("discord_screenshare_enabled").and_then(Value::as_bool)
            != Some(prefs.discord_screenshare_enabled)
        {
            settings.insert(
                "discord_screenshare_enabled".into(),
                Value::Bool(prefs.discord_screenshare_enabled),
            );
            changed = true;
        }
        if settings.get("discord_projector_enabled").and_then(Value::as_bool)
            != Some(prefs.discord_projector_enabled)
        {
            settings.insert(
                "discord_projector_enabled".into(),
                Value::Bool(prefs.discord_projector_enabled),
            );
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        let temporary = PathBuf::from(format!(
            "{}.{}.tmp",
            path.display(),
            uuid::Uuid::new_v4().simple()
        ));
        let save_res: Result<(), SetupError> = (|| {
            let text = serde_json::to_string_pretty(&val)?;
            fs::write(&temporary, text.as_bytes())?;
            flush_file(&temporary)?;
            write_with_retry(|| win32::move_file_replace(&temporary, &path))?;
            Ok(())
        })();
        if temporary.is_file() {
            let _ = fs::remove_file(&temporary);
        }
        save_res?;
        log(&format!(
            "discord screenshare {}, share preview {}",
            if prefs.discord_screenshare_enabled { "on" } else { "off" },
            if prefs.discord_projector_enabled { "on" } else { "off" }
        ));
        Ok(())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!("warn: the discord screenshare choice was not saved: {e}"));
            false
        }
    }
}

// with screenshare on, obs monitors to the share cable the cable step just set up, the one edit an update makes to the profile obs opens
fn point_monitoring_at_share_cable(log: &mut dyn FnMut(&str)) -> bool {
    let res: Result<(), SetupError> = (|| {
        let user_ini = config::obs_config().join("user.ini");
        if is_missing_or_empty(&user_ini) {
            return Ok(());
        }
        let profile = obs_ini::get(&read_text_file(&user_ini)?, "Basic", "ProfileDir")
            .unwrap_or_default();
        if profile.trim().is_empty() || !win32::is_valid_filename_segment(&profile) {
            return Ok(());
        }
        let basic_ini = config::obs_config()
            .join("basic")
            .join("profiles")
            .join(&profile)
            .join("basic.ini");
        if is_missing_or_empty(&basic_ini) {
            return Ok(());
        }
        let current = read_text_file(&basic_ini)?;
        let updated = transform::apply_share_cable_monitoring(&current);
        if current == updated {
            return Ok(());
        }
        write_with_retry(|| replaykit_shared::win32_common::write_file_atomic(&basic_ini, updated.as_bytes()))?;
        log("OBS monitoring device set to OBS Stream Audio");
        Ok(())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!(
                "warn: the OBS monitoring device was not set to the share cable: {e}"
            ));
            false
        }
    }
}

// verify the video tools and refresh managed plugins on update; report any repairs that did not finish.
pub fn run_update_driver_refresh(log: &mut dyn FnMut(&str)) -> Result<Vec<String>, SetupError> {
    let mut problems = Vec::new();
    if !obs_update_lock::lock(Some(log)) {
        problems.push(setup_locale::message("setup.theObsUpdateLock", &[]));
    }
    // an install that only ever updated never got the process host, and one whose obs was just updated needs the one built for the new version; obs and the helper are closed here
    if let Err(e) = process_host::install(Some(log), None) {
        log(&format!("warn: OBS process roles not installed: {e}"));
        problems.push(setup_locale::message("setup.theObsProcessRoles", &[]));
    }
    if !install_obs_ffmpeg(log) {
        problems.push(setup_locale::message("setup.ffmpegAndFfprobe", &[]));
    }
    if !shader_filter::install_replaykit_motion_blur_plugin(log) {
        problems.push(setup_locale::message("setup.theMotionBlurPlugin", &[]));
    }
    if !input_overlay::install_input_overlay_plugin(log)
        || !input_overlay::install_input_overlay_presets(log)
    {
        problems.push(setup_locale::message("setup.theWasdMouseOverlay", &[]));
    }

    // the native plugin was missing from this refresh entirely, so an updating install kept whatever replaykit.dll it already had and never picked up plugin-side changes -- and never dropped the pre-unification replaykit-tray.dll, which obs then loaded alongside the new one and injected every tray menu item twice. safe to copy here because the update flow has already closed obs.
    native_plugin::install_replaykit_plugin(log);
    if native_plugin::is_bundled() && !native_plugin::is_current(false) {
        problems.push(setup_locale::message("setup.theReplaykitPluginPart", &[]));
    }

    if !bongo_cat::install_bongo_cat(log) {
        problems.push(setup_locale::message("setup.bongoCatFilesAndSavedSources", &[]));
    }

    // the desktop audio plugin was only ever put in by a full setup, so an updating install kept the 2022 build with its known crash and never got a fix to the build replaykit ships. it compares the installed dll with the bundled one and does nothing when they match; obs is closed here
    win_capture::install_win_capture_audio(log);
    if win_capture::is_expected() && !win_capture::is_current() {
        problems.push(setup_locale::message("setup.theDesktopAudioPlugin", &[]));
    }

    let _ = remove_obs_elevation_task(log);

    // not a problem of the update when it fails: the helper falls back to another port and the next update tries again
    let _ = helper_port::reserve(log);

    let prefs = prefs::load_prefs(false);
    let _ = install_obs_sleep_override(prefs.allow_sleep_while_active, log);
    if prefs.pin_obs_tray_icon {
        let _ = tray_pin::pin_obs_tray_icon(log);
    } else {
        let _ = tray_pin::unpin_obs_tray_icon(log);
    }
    Ok(problems)
}

// make sure the recording output folder exists. the videos known folder is also created as the simple-output fallback obs reverts to if a profile is reset.
pub fn ensure_recording_dirs(prefs: &Preferences, log: &mut dyn FnMut(&str)) {
    let default_dir = windows_env::default_clip_dir().to_string_lossy().into_owned();
    let mut seen = HashSet::new();
    for target in [prefs.recording_path.clone(), default_dir] {
        let key = target.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        match fs::create_dir_all(&target) {
            Ok(()) => log(&format!("ok: {target}")),
            Err(e) => log(&format!("warn: could not create {target}: {e}")),
        }
    }
}

// sanity-check the dock html survived the main walker. the walker already mirror-copies it; this just flags missing files loudly.
pub fn install_obs_custom_dock(log: &mut dyn FnMut(&str)) -> i32 {
    dock::verify_dock_install(Some(log)) as i32
}

// the hidden, highest-privilege OBSReplayKit-Elevate task used to get installed on every apply regardless of whether run-as-admin was even turned on -- exactly the shape av heuristics read as a persistence mechanism, and it was flagging on every build. run-as-admin now always goes thru the normal UAC prompt instead, so this just cleans up the task on installs that already have one from an older release.
pub fn remove_obs_elevation_task(log: &mut dyn FnMut(&str)) -> bool {
    scheduled_task::delete_elevation_task(log)
}

// download + drop ffmpeg.exe and ffprobe.exe next to the helper. obs ships only obs-ffmpeg-mux.exe; compress/trim need the full pair. idempotent.
pub fn install_obs_ffmpeg(log: &mut dyn FnMut(&str)) -> bool {
    ffmpeg_install::install_ffmpeg(log)
}

// clip-ready toasts (from the helper) need some Start Menu shortcut carrying the apps AppUserModelID -- the windows rule for an unpackaged app. instead of a separate "OBS ReplayKit" entry, stamp that id onto OBS Studios own shortcut (this runs elevated so the all-users .lnk is writable); fall back to a same-named user-scope copy only if OBSs is missing. also removes the old distinct "OBS ReplayKit.lnk" from earlier versions.
pub fn register_clip_notification_shortcut(log: &mut dyn FnMut(&str)) -> bool {
    let aumid = shortcuts::CLIP_NOTIFY_AUMID;
    for root in [shortcuts::user_programs(), shortcuts::all_users_programs()] {
        let legacy = root.join("OBS ReplayKit.lnk");
        if legacy.is_file() && fs::remove_file(&legacy).is_ok() {
            log("removed the old \"OBS ReplayKit\" Start Menu shortcut");
        }
    }

    let all_users = shortcuts::all_users_programs().join("OBS Studio.lnk");
    let user = shortcuts::user_programs().join("OBS Studio.lnk");

    if all_users.is_file() && shortcuts::stamp_aumid(&all_users, aumid, log) {
        log("clip notifications registered on OBS Studio's Start Menu shortcut");
        if user.is_file() && shortcuts::has_aumid(&user, aumid) {
            let _ = fs::remove_file(&user);
        }
        return true;
    }

    if let Some(obs_exe) = obs::find_obs_exe()
        && shortcuts::write(&user, &obs_exe, aumid, log)
    {
        log("clip notifications registered (user-scope \"OBS Studio\" Start Menu shortcut)");
        return true;
    }

    log("note: could not register the clip-notification shortcut now; the helper retries it on first launch");
    false
}

// let windows monitor/system sleep timers run while obs is active, or restore obs defaults.
pub fn install_obs_sleep_override(allow_sleep: bool, log: &mut dyn FnMut(&str)) -> bool {
    if allow_sleep {
        sleep_override::install_sleep_override(log)
    } else {
        sleep_override::remove_sleep_override(log)
    }
}

// the bundled helper was there when the bundle was unpacked (validate_runtime_assets checked it), so one that is gone a few steps later was most likely quarantined by antivirus as a fresh unsigned exe; the launcher of the plugin has nothing to fall back on without it
pub fn ensure_launcher_built(log: &mut dyn FnMut(&str)) -> bool {
    let Ok(runtime_dir) = get_runtime_assets_dir() else {
        return false;
    };
    let launcher_path = runtime_dir.join(REPLAYKIT_FOLDER_HELPER_EXE);
    if launcher_path.is_file() {
        return true;
    }
    log(&format!(
        "warn: helper launcher missing at {} -- your antivirus likely quarantined it right after install. check its quarantine or history (Windows Security > Protection History for Defender), restore or exclude the ReplayKit temp folder, then reinstall.",
        launcher_path.display()
    ));
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_stage_prepare_replace_baseline(
        runtime_src: &Path,
        runtime_root: &Path,
        tx_dir: &Path,
    ) -> i32 {
        let tx = RuntimeTransaction::new(runtime_root.to_path_buf(), tx_dir.to_path_buf()).unwrap();
        let mut files = Vec::new();
        collect_files_recursive(runtime_src, &mut files).unwrap();
        let tx_id = uuid::Uuid::new_v4().simple().to_string();
        let mut staged_files = Vec::new();
        for src in &files {
            let file_rel = win32::relative_path(runtime_src, src)
                .to_string_lossy()
                .into_owned();
            let staged = tx.stage(&file_rel).unwrap();
            let target = tx.target(&file_rel).unwrap();
            let len = fs::metadata(src).unwrap().len();
            let hash = file_sha256(src).unwrap();
            if can_skip_runtime_file(&target, len, &hash) {
                continue;
            }
            if let Some(p) = staged.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::copy(src, &staged).unwrap();
            assert!(file_matches(&staged, len, &hash));
            staged_files.push(file_rel);
        }
        // legacy prepare: flush staged + copy + verify target/backup + flush backup
        for rel in &staged_files {
            let staged = tx.stage(rel).unwrap();
            flush_file(&staged).unwrap();
            let target = tx.target(rel).unwrap();
            if target.is_file() {
                let backup = tx_dir.join("legacy_backup").join(rel);
                if let Some(p) = backup.parent() {
                    fs::create_dir_all(p).unwrap();
                }
                fs::copy(&target, &backup).unwrap();
                verify_file(&target, &backup).unwrap();
                flush_file(&backup).unwrap();
            }
        }
        // legacy replace_file: copy + verify(src, incoming) + flush(incoming) + move + verify(src, target)
        for rel in &staged_files {
            let src = tx.stage(rel).unwrap();
            let dst = tx.target(rel).unwrap();
            let incoming = PathBuf::from(format!("{}.legacy-{tx_id}.tmp", dst.display()));
            fs::copy(&src, &incoming).unwrap();
            verify_file(&src, &incoming).unwrap();
            flush_file(&incoming).unwrap();
            win32::move_file_replace(&incoming, &dst).unwrap();
            verify_file(&src, &dst).unwrap();
        }
        tx.complete(None).unwrap();
        staged_files.len() as i32
    }

    #[test]
    fn copy_runtime_files_and_transaction_recover_restores_exact_bytes() {
        let root = win32::create_temp_subdirectory("OBSReplayKit-rt-recover-").unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        let tx_dir = root.join("tx");
        fs::create_dir_all(src.join("scripts")).unwrap();
        fs::create_dir_all(dst.join("scripts")).unwrap();

        let old_bin = vec![0xAAu8; 64 * 1024 + 17];
        let new_bin = vec![0xBBu8; 64 * 1024 + 99];
        fs::write(dst.join("scripts/app.dll"), &old_bin).unwrap();
        fs::write(dst.join("scripts/keep.txt"), b"old text").unwrap();
        fs::write(src.join("scripts/app.dll"), &new_bin).unwrap();
        fs::write(src.join("scripts/keep.txt"), b"new text").unwrap();
        fs::write(src.join("scripts/added.txt"), b"added file").unwrap();

        let tx = RuntimeTransaction::new(dst.clone(), tx_dir.clone()).unwrap();
        test_metrics::reset();
        let mut logs = Vec::new();
        let changed = copy_runtime_files_from(&src, &dst, &tx, &mut |m| logs.push(m.to_string())).unwrap();
        assert_eq!(changed, 3);
        let (hashes, syncs) = test_metrics::counts();
        // 3 changed files + version.json (4 total staged): <= 3 hashes and <= 2 syncs per changed file (+1 for preparing.json)
        assert!(hashes <= 4 * 3, "expected <= 12 hashes, got {hashes}");
        // 2 existing changed files * 1 backup sync + 4 incoming syncs + 1 preparing.json = 7 (vs legacy 4*3 - 2 = 10+)
        assert_eq!(syncs, 2 + 4 + 1, "unexpected sync_all count: {syncs}");

        assert_eq!(fs::read(dst.join("scripts/app.dll")).unwrap(), new_bin);
        assert_eq!(fs::read(dst.join("scripts/keep.txt")).unwrap(), b"new text");
        assert_eq!(fs::read(dst.join("scripts/added.txt")).unwrap(), b"added file");
        assert!(dst.join(RUNTIME_VERSION_FILE).is_file());

        // simulate interrupted update before tx.complete(): recover must restore old bytes and remove added files
        tx.recover(None).unwrap();
        assert_eq!(fs::read(dst.join("scripts/app.dll")).unwrap(), old_bin);
        assert_eq!(fs::read(dst.join("scripts/keep.txt")).unwrap(), b"old text");
        assert!(!dst.join("scripts/added.txt").exists());
        assert!(!tx.pending());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_runtime_files_benchmark_50_files_single_pass_vs_legacy() {
        let root = win32::create_temp_subdirectory("OBSReplayKit-rt-bench-").unwrap();
        let src_a = root.join("src_a");
        let dst_a = root.join("dst_a");
        let tx_a = root.join("tx_a");
        let src_b = root.join("src_b");
        let dst_b = root.join("dst_b");
        let tx_b = root.join("tx_b");
        for d in [&src_a, &dst_a, &src_b, &dst_b] {
            fs::create_dir_all(d.join("assets")).unwrap();
        }

        // 49 small text/asset files + 1 x 5 MB binary file
        for i in 0..49 {
            let old = format!("old-content-{i:02}-{}", "x".repeat(512));
            let new = format!("new-content-{i:02}-{}", "y".repeat(600));
            let name = format!("assets/file_{i:02}.js");
            fs::write(dst_a.join(&name), &old).unwrap();
            fs::write(dst_b.join(&name), &old).unwrap();
            fs::write(src_a.join(&name), &new).unwrap();
            fs::write(src_b.join(&name), &new).unwrap();
        }
        let old_big = vec![0x11u8; 5 * 1024 * 1024];
        let new_big = vec![0x22u8; 5 * 1024 * 1024 + 4096];
        fs::write(dst_a.join("assets/payload.bin"), &old_big).unwrap();
        fs::write(dst_b.join("assets/payload.bin"), &old_big).unwrap();
        fs::write(src_a.join("assets/payload.bin"), &new_big).unwrap();
        fs::write(src_b.join("assets/payload.bin"), &new_big).unwrap();

        test_metrics::reset();
        let t_before = Instant::now();
        let legacy_count = legacy_stage_prepare_replace_baseline(&src_a, &dst_a, &tx_a);
        let before_ms = t_before.elapsed().as_secs_f64() * 1000.0;
        let (before_hashes, before_syncs) = test_metrics::counts();
        assert_eq!(legacy_count, 50);

        let tx = RuntimeTransaction::new(dst_b.clone(), tx_b.clone()).unwrap();
        test_metrics::reset();
        let t_after = Instant::now();
        let after_count = copy_runtime_files_from(&src_b, &dst_b, &tx, &mut |_| {}).unwrap();
        tx.complete(None).unwrap();
        let after_ms = t_after.elapsed().as_secs_f64() * 1000.0;
        let (after_hashes, after_syncs) = test_metrics::counts();
        assert_eq!(after_count, 50);

        println!(
            "[M3 bench copy_runtime_files 50 files (49 text + 5MB bin)] before: {before_ms:.2} ms ({before_hashes} hashes, {before_syncs} syncs) -> after: {after_ms:.2} ms ({after_hashes} hashes, {after_syncs} syncs)"
        );
        assert!(after_hashes <= 51 * 3);
        assert!(after_hashes < before_hashes);
        assert!(after_syncs < before_syncs);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_runtime_files_and_recover_handle_zero_byte_multi_mb_and_partial_replace() {
        let root = win32::create_temp_subdirectory("OBSReplayKit-rt-edge-").unwrap();
        let src = root.join("src");
        let dst = root.join("dst");
        let tx_dir = root.join("tx");
        fs::create_dir_all(src.join("scripts")).unwrap();
        fs::create_dir_all(dst.join("scripts")).unwrap();

        let big_old = vec![0x3Cu8; 3 * 1024 * 1024 + 13];
        let big_new = vec![0x4Du8; 3 * 1024 * 1024 + 29];

        // 1. unchanged 0-byte file
        fs::write(dst.join("scripts/same_empty.bin"), b"").unwrap();
        fs::write(src.join("scripts/same_empty.bin"), b"").unwrap();
        // 2. 0-byte -> multi-MB
        fs::write(dst.join("scripts/grow.bin"), b"").unwrap();
        fs::write(src.join("scripts/grow.bin"), &big_new).unwrap();
        // 3. multi-MB -> 0-byte
        fs::write(dst.join("scripts/shrink.bin"), &big_old).unwrap();
        fs::write(src.join("scripts/shrink.bin"), b"").unwrap();
        // 4. newly added 0-byte text file
        fs::write(src.join("scripts/new_empty.txt"), b"").unwrap();

        let tx = RuntimeTransaction::new(dst.clone(), tx_dir.clone()).unwrap();
        let changed = copy_runtime_files_from(&src, &dst, &tx, &mut |_| {}).unwrap();
        assert_eq!(changed, 3);
        assert_eq!(fs::read(dst.join("scripts/grow.bin")).unwrap(), big_new);
        assert_eq!(fs::read(dst.join("scripts/shrink.bin")).unwrap(), b"");
        assert_eq!(fs::read(dst.join("scripts/new_empty.txt")).unwrap(), b"");

        // Rollback full transaction
        tx.recover(None).unwrap();
        assert_eq!(fs::read(dst.join("scripts/same_empty.bin")).unwrap(), b"");
        assert_eq!(fs::read(dst.join("scripts/grow.bin")).unwrap(), b"");
        assert_eq!(fs::read(dst.join("scripts/shrink.bin")).unwrap(), big_old);
        assert!(!dst.join("scripts/new_empty.txt").exists());
        assert!(!tx.pending());
        drop(tx);

        // Simulate interrupted mid-replace: prepare all 3, replace only grow.bin (not shrink.bin or new_empty.txt)
        let tx2 = RuntimeTransaction::new(dst.clone(), tx_dir.clone()).unwrap();
        let rels = vec![
            "scripts\\grow.bin".to_string(),
            "scripts\\shrink.bin".to_string(),
            "scripts\\new_empty.txt".to_string(),
        ];
        let mut staged_meta = Vec::new();
        for rel in &rels {
            let s = src.join(rel.replace('\\', "/"));
            let st = tx2.stage(rel).unwrap();
            let tg = tx2.target(rel).unwrap();
            let (len, hash) = stage_runtime_file(&s, &st, &tg).unwrap().unwrap();
            staged_meta.push((rel.clone(), len, hash));
        }
        tx2.prepare(&rels).unwrap();
        let (ref rel0, len0, ref hash0) = staged_meta[0];
        replace_file_with_hash(
            &tx2.stage(rel0).unwrap(),
            &tx2.target(rel0).unwrap(),
            "midcrash",
            len0,
            hash0,
        )
        .unwrap();
        assert_eq!(fs::read(dst.join("scripts/grow.bin")).unwrap(), big_new);
        assert_eq!(fs::read(dst.join("scripts/shrink.bin")).unwrap(), big_old);

        tx2.recover(None).unwrap();
        assert_eq!(fs::read(dst.join("scripts/grow.bin")).unwrap(), b"");
        assert_eq!(fs::read(dst.join("scripts/shrink.bin")).unwrap(), big_old);
        assert!(!dst.join("scripts/new_empty.txt").exists());
        assert!(!tx2.pending());

        let _ = fs::remove_dir_all(&root);
    }
}
