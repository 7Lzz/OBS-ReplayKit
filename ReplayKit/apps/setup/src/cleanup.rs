// cleanup for OBS ReplayKit installs, used by the uninstall window and the headless --cleanup mode
use crate::apply::{self, InstallProgress};
use crate::bongo_cat;
use crate::config;
use crate::error::SetupError;
use crate::helper_port;
use crate::input_overlay;
use crate::obs;
use crate::obs_update_lock;
use crate::prefs;
use crate::process_host;
use crate::runtime_transaction::RuntimeTransaction;
use crate::scheduled_task;
use crate::setup_cache;
use crate::setup_locale::{self, Text};
use crate::shader_filter;
use crate::share_window_install;
use crate::shortcuts;
use crate::sleep_override;
use crate::startup;
use crate::transform;
use crate::vb_cable;
use crate::virtual_display_driver;
use crate::win32::{self, RegKeyGuard, wide, wide_path};
use crate::win_capture;
use replaykit_shared::obs_ini;
use replaykit_shared::state_layout;
use replaykit_shared::values::*;
use replaykit_shared::windows_env;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, GetLastError, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    KEY_WRITE, REG_SAM_FLAGS, RegDeleteTreeW, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::PCWSTR;

// the clip state that is kept across an uninstall; it is looked up with state_layout::resolve, so an install that has not been moved to the new layout yet is kept too
pub const REPLAYKIT_RUNTIME_STATE_FILES: &[&str] = &[
    STATE_LAYOUT_CLIPS_DB_FILE,
    STATE_LAYOUT_CLIPS_INDEX_FILE,
    STATE_LAYOUT_COMPRESSION_HISTORY_FILE,
];

const CREATE_NO_WINDOW: u32 = 0x08000000;

// MoveFileEx with a null target queues the path for deletion by the session manager on the next boot; needs admin, which this setup exe already has
fn queue_delete_on_reboot(path: &Path) -> bool {
    let wp = wide_path(path);
    unsafe { MoveFileExW(PCWSTR(wp.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) }.is_ok()
}

// required before recovery or removal can change the installation
pub fn stop_obs_and_helpers(log: &mut dyn FnMut(&str)) -> Result<bool, SetupError> {
    obs::close_obs(Some(log), true)?;
    stop_encoder(log)?;
    if !share_window_install::stop(log) {
        return Err(SetupError::plain(setup_locale::message(
            "screenshare.theShareWindowDidNotClose",
            &[],
        )));
    }
    Ok(true)
}

// an encode the helper started keeps running through its ffmpeg link after the helper is gone, and holds the files the removal deletes
fn stop_encoder(log: &mut dyn FnMut(&str)) -> Result<(), SetupError> {
    let helper_dir = config::helper_exe()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let target = win32::full_path(&helper_dir.join(VIDEO_TOOLS_ENCODER_ALIAS));
    let exe_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(VIDEO_TOOLS_ENCODER_ALIAS);

    for proc in win32::list_processes_by_names(&[exe_name]) {
        // hold the process handle from the image check through termination and the exit wait
        let handle = match unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                false,
                proc.pid,
            )
        } {
            Ok(h) => h,
            Err(_) => continue,
        };
        let step: Result<(), String> = (|| {
            if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            let Some(image) = win32::query_handle_image_path(handle) else {
                if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
                    return Ok(());
                }
                return Err("could not verify the encoder image path".into());
            };
            if !win32::eq_path(&image, &target) {
                return Ok(());
            }
            if unsafe { TerminateProcess(handle, 1) }.is_err()
                && unsafe { WaitForSingleObject(handle, 0) } != WAIT_OBJECT_0
            {
                return Err("could not terminate the encoder".into());
            }
            if unsafe { WaitForSingleObject(handle, 3000) } != WAIT_OBJECT_0 {
                return Err("the encoder did not exit in time".into());
            }
            Ok(())
        })();
        unsafe {
            let _ = CloseHandle(handle);
        }
        if let Err(msg) = step {
            log(&format!("warn: encoder stop failed for pid {}: {msg}", proc.pid));
            return Err(SetupError::plain(setup_locale::message(
                "setup.obsOrItsHelperBrowserProcesses",
                &[],
            )));
        }
    }
    Ok(())
}

pub fn remove_replaykit_plugins(log: &mut dyn FnMut(&str)) -> bool {
    let mut targets: Vec<PathBuf> = Vec::new();
    targets.extend(win_capture::installed_paths());
    targets.extend(input_overlay::installed_paths());
    targets.extend(bongo_cat::installed_paths());
    targets.extend(shader_filter::installed_paths());
    // the obs updater comes back with replaykit gone
    targets.push(config::get().replaykit_plugin_dir.clone());
    targets.push(obs_update_lock::marker_path());

    let mut ok = true;
    for target in targets {
        let is_dir = target.is_dir();
        let is_file = target.is_file();
        if !is_dir && !is_file {
            continue;
        }
        if win32::is_reparse_point(&target) {
            ok = false;
            log(&format!("warn: refused to remove link {}", target.display()));
            continue;
        }
        let res = if is_dir {
            fs::remove_dir_all(&target)
        } else {
            fs::remove_file(&target)
        };
        if let Err(e) = res {
            ok = false;
            log(&format!("warn: could not remove {}: {e}", target.display()));
        }
    }
    // a broken/phantom C:\Program Files\obs-studio (no obs64.exe, just our plugins + stale uninstaller stubs) is what seeds the "installer wrote plugins into a dead folder" bug on the next run. drop it here even on a keep-OBS uninstall -- remove_broken_obs_install_dir never touches a real install.
    let _ = remove_broken_obs_install_dir(config::programfiles_obs_dir(), log);
    ok
}

// remove C:\Program Files\obs-studio ONLY when it holds no working OBS (no bin\64bit\obs64.exe). a real install is left for OBSs own uninstaller; a phantom folder is force-removed so the next install starts clean.
fn remove_broken_obs_install_dir(dir: &Path, log: &mut dyn FnMut(&str)) -> bool {
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return true;
    }
    if obs::core_installed_at(dir) {
        return true;
    }
    let trimmed = dir.to_string_lossy();
    let base = Path::new(trimmed.trim_end_matches(['\\', '/']))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if !base.eq_ignore_ascii_case("obs-studio") {
        log(&format!(
            "warn: refusing to remove unexpected OBS path {}",
            dir.display()
        ));
        return false;
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => {
            log(&format!(
                "removed broken OBS folder {} (no obs64.exe present)",
                dir.display()
            ));
            true
        }
        Err(e) => {
            log(&format!(
                "warn: could not remove {}: {e} (a file may be locked; a reboot will clear it)",
                dir.display()
            ));
            false
        }
    }
}

// the items of deleted history live in a hidden folder of the clip folder, which the config wipe never reaches, so they would stay hidden on the disk for good; only the files the history recorded, inside a folder of that name, are removed
pub fn empty_deleted_history(log: &mut dyn FnMut(&str)) -> bool {
    let store = state_layout::resolve(config::replaykit_config(), STATE_LAYOUT_DELETED_HISTORY_FILE);
    if !store.is_file() {
        return true;
    }
    let db: Map<String, Value> = match fs::read_to_string(&store)
        .map_err(|e| e.to_string())
        .and_then(|raw| {
            serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| e.to_string())
        }) {
        Ok(Value::Object(m)) => m,
        Ok(_) => {
            log("warn: deleted history could not be read: not a JSON object");
            return false;
        }
        Err(e) => {
            log(&format!("warn: deleted history could not be read: {e}"));
            return false;
        }
    };

    let mut ok = true;
    let mut removed = 0i32;
    let mut folders: HashSet<PathBuf> = HashSet::new();
    for (_key, val) in db {
        let res: Result<(), SetupError> = (|| {
            let Some(stored_str) = val
                .as_object()
                .and_then(|o| o.get("stored"))
                .and_then(Value::as_str)
            else {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDeletedHistoryPathIsInvalid",
                    &[],
                )));
            };
            let p = Path::new(stored_str);
            if !p.is_absolute() {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDeletedHistoryPathIsInvalid",
                    &[],
                )));
            }
            let stored = win32::full_path(p);
            let Some(folder) = stored.parent().map(Path::to_path_buf) else {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDeletedHistoryFolderIsInvalid",
                    &[],
                )));
            };
            let folder_name = folder.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !folder_name.eq_ignore_ascii_case(STATE_LAYOUT_DELETED_HISTORY_FOLDER) {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.theDeletedHistoryFolderIsInvalid",
                    &[],
                )));
            }
            // check only the item and its _deleted_history folder so a junctioned Videos/Users ancestor does not block uninstall cleanup
            for c in [stored.as_path(), folder.as_path()] {
                if c.exists() && win32::is_reparse_point(c) {
                    let pstr = c.display().to_string();
                    return Err(setup_locale::error(
                        "setup.theDeletedHistoryRunsThroughALink",
                        &[("path", pstr.as_str())],
                    ));
                }
            }
            match fs::remove_file(&stored) {
                Ok(()) => {
                    folders.insert(folder);
                    removed += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            Ok(())
        })();
        if let Err(e) = res {
            ok = false;
            log(&format!("warn: could not remove a deleted history item: {e}"));
        }
    }

    for folder in folders {
        if folder.is_dir() {
            let is_empty = fs::read_dir(&folder)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if is_empty
                && let Err(e) = fs::remove_dir(&folder)
            {
                log(&format!("warn: could not remove {}: {e}", folder.display()));
            }
        }
    }
    log(&format!("deleted history emptied: {removed} item(s)"));
    ok
}

fn copy_tree_safe(src: &Path, dst: &Path, kept: &mut i32) -> std::io::Result<()> {
    if !src.is_dir() || win32::is_reparse_point(src) {
        return Ok(());
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        if win32::is_reparse_point(&from) {
            continue;
        }
        let Some(name) = from.file_name() else { continue };
        let to = dst.join(name);
        if from.is_dir() {
            copy_tree_safe(&from, &to, kept)?;
        } else if from.is_file() {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&from, &to)?;
            *kept += 1;
        }
    }
    Ok(())
}

pub fn wipe_obs_config(log: &mut dyn FnMut(&str)) -> bool {
    let dir = config::replaykit_config();
    if !dir.is_dir() {
        return true;
    }
    if win32::is_reparse_point(dir) {
        log(&format!("warn: refused to wipe link {}", dir.display()));
        return false;
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => true,
        Err(e) => {
            log(&format!("warn: could not wipe {}: {e}", dir.display()));
            false
        }
    }
}

pub fn save_user_settings(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    let p = prefs::load_prefs(false);
    match p.save() {
        Ok(()) => log(&format!(
            "ReplayKit user settings kept -> {}",
            prefs::prefs_file().display()
        )),
        Err(e) => {
            ok = false;
            log(&format!("warn: could not keep ReplayKit user settings: {e}"));
        }
    }

    let state_cache = &config::get().replaykit_user_state_cache;
    let rk_root = config::replaykit_config();
    let copy_res = (|| -> std::io::Result<i32> {
        if state_cache.is_dir() && !win32::is_reparse_point(state_cache) {
            let _ = fs::remove_dir_all(state_cache);
        }
        let user_data_cache = state_cache.join(STATE_LAYOUT_FOLDER);
        fs::create_dir_all(&user_data_cache)?;
        let mut kept = 0i32;
        let mut copied_lower: HashSet<String> = HashSet::new();

        // preserve all user-owned files in user-data/ (settings, drafts, presets, game mappings, profile picture, window state, share cover, clip databases), skipping only regenerated runtime caches
        let live_user_data = rk_root.join(STATE_LAYOUT_FOLDER);
        if live_user_data.is_dir() && !win32::is_reparse_point(&live_user_data) {
            for entry in fs::read_dir(&live_user_data)? {
                let entry = entry?;
                let source = entry.path();
                if !source.is_file() || win32::is_reparse_point(&source) {
                    continue;
                }
                let Some(file) = source.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if state_layout::is_regenerated(file) {
                    continue;
                }
                fs::copy(&source, user_data_cache.join(file))?;
                copied_lower.insert(file.to_ascii_lowercase());
                kept += 1;
            }
        }

        // also catch any un-migrated user state files still sitting in legacy STATE_OLD_PLACES
        for &(file, _) in STATE_OLD_PLACES {
            if state_layout::is_regenerated(file)
                || copied_lower.contains(&file.to_ascii_lowercase())
            {
                continue;
            }
            let source = state_layout::resolve(rk_root, file);
            if !source.is_file() || win32::is_reparse_point(&source) {
                continue;
            }
            fs::copy(&source, user_data_cache.join(file))?;
            copied_lower.insert(file.to_ascii_lowercase());
            kept += 1;
        }

        // preserve custom user icons and custom user themes
        copy_tree_safe(
            &rk_root.join("icons").join("user"),
            &state_cache.join("icons").join("user"),
            &mut kept,
        )?;
        copy_tree_safe(
            &rk_root.join("themes-user"),
            &state_cache.join("themes-user"),
            &mut kept,
        )?;
        Ok(kept)
    })();
    match copy_res {
        Ok(kept) if kept > 0 => log(&format!(
            "ReplayKit user state kept ({kept} file(s)) -> {}",
            state_cache.display()
        )),
        Ok(_) => {}
        Err(e) => {
            ok = false;
            log(&format!("warn: could not keep ReplayKit user state: {e}"));
        }
    }
    ok
}

pub fn remove_user_settings(log: &mut dyn FnMut(&str)) -> bool {
    let cache = &config::get().replaykit_setup_cache;
    let targets = [
        prefs::prefs_file(),
        cache.join("prefs.json"),
        cache.join("clips_state.json"),
    ];

    let mut ok = true;
    let mut seen = HashSet::new();
    for target in targets {
        let key = win32::full_path_str(&target).to_ascii_lowercase();
        if !seen.insert(key) || !target.is_file() {
            continue;
        }
        if let Err(e) = fs::remove_file(&target) {
            ok = false;
            log(&format!("warn: could not remove {}: {e}", target.display()));
        }
    }
    let state_cache = &config::get().replaykit_user_state_cache;
    if state_cache.is_dir() && !win32::is_reparse_point(state_cache)
        && let Err(e) = fs::remove_dir_all(state_cache)
    {
        ok = false;
        log(&format!(
            "warn: could not remove {}: {e}",
            state_cache.display()
        ));
    }
    ok
}

// clears %localappdata%\OBS ReplayKit after an uninstall -- deletes what is unlocked, and hands the still-running exe (and the folder itself on a full uninstall) to the session manager for delete-on-reboot rather than a self-deleting cmd stub that av would flag.
pub fn clear_setup_cache(keep_user_settings: bool, log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    if !keep_user_settings {
        let credentials = config::get()
            .localappdata
            .join(STATE_LAYOUT_STREAMABLE_CREDENTIALS_FOLDER);
        if credentials.exists() {
            if win32::is_reparse_point(&credentials) {
                ok = false;
                log(&format!(
                    "warn: could not remove Streamable credentials: {}",
                    setup_locale::message("setup.theStreamableSignInFolderIsALink", &[])
                ));
            } else {
                for fname in [
                    STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE,
                    STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE,
                ] {
                    let f = credentials.join(fname);
                    if f.is_file()
                        && let Err(e) = fs::remove_file(&f)
                    {
                        ok = false;
                        log(&format!("warn: could not remove Streamable credentials: {e}"));
                    }
                }
            }
        }
    }

    let cache_dir = &config::get().replaykit_setup_cache;
    if !cache_dir.is_dir() {
        return ok;
    }

    // the streamable sign-in webview2 profile -- nothing reads it after an uninstall and no other step touches it
    let streamable = cache_dir.join(REPLAYKIT_FOLDER_STREAMABLE_PROFILE_FOLDER);
    if streamable.is_dir() && !win32::is_reparse_point(&streamable) {
        match fs::remove_dir_all(&streamable) {
            Ok(()) => log(&format!("removed {}", streamable.display())),
            Err(e) => {
                ok = false;
                log(&format!("warn: could not remove {}: {e}", streamable.display()));
            }
        }
    }

    // the speech engine and model of auto subtitles, fetched by the helper the first time they were used
    let speech = cache_dir.join(REPLAYKIT_FOLDER_SPEECH_FOLDER);
    if speech.is_dir() && !win32::is_reparse_point(&speech) {
        match fs::remove_dir_all(&speech) {
            Ok(()) => log(&format!("removed {}", speech.display())),
            Err(e) => {
                ok = false;
                log(&format!("warn: could not remove {}: {e}", speech.display()));
            }
        }
    }

    // the cached uninstaller -- usually the exe this process is running from, so it is locked; fall back to a session-manager delete-on-reboot, queued before the folder below so the folder is empty by the time that entry runs
    let exe = &config::get().replaykit_setup_exe;
    let exe_meta = setup_cache::meta_path(exe);
    if exe_meta.is_file()
        && let Err(e) = fs::remove_file(&exe_meta)
    {
        log(&format!("warn: could not remove {}: {e}", exe_meta.display()));
    }
    if exe.is_file() {
        match fs::remove_file(exe) {
            Ok(()) => log(&format!(
                "removed {}",
                exe.file_name().and_then(|s| s.to_str()).unwrap_or("")
            )),
            Err(_) => {
                if queue_delete_on_reboot(exe) {
                    log(&format!(
                        "scheduled {} for removal on the next reboot (in use now)",
                        exe.file_name().and_then(|s| s.to_str()).unwrap_or("")
                    ));
                } else {
                    ok = false;
                    log(&format!(
                        "warn: could not schedule {} for removal (win32 {})",
                        exe.display(),
                        unsafe { GetLastError().0 }
                    ));
                }
            }
        }
    }

    // remove the cache directory only when empty; the config archives survive uninstall
    if !keep_user_settings {
        let has_other = fs::read_dir(cache_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .any(|e| !win32::eq_path(&e.path(), exe))
            })
            .unwrap_or(true);
        if !has_other {
            match fs::remove_dir(cache_dir) {
                Ok(()) => log(&format!("removed {}", cache_dir.display())),
                Err(_) => {
                    if queue_delete_on_reboot(cache_dir) {
                        log(&format!(
                            "scheduled {} for removal on the next reboot",
                            cache_dir.display()
                        ));
                    } else {
                        ok = false;
                        log(&format!(
                            "warn: could not schedule {} for removal (win32 {})",
                            cache_dir.display(),
                            unsafe { GetLastError().0 }
                        ));
                    }
                }
            }
        }
    }

    ok
}

// ReplayKits fingerprints inside OBSs OWN config -- wipe_obs_config only deletes the obs-replayKit/ folder, so without this the scene collection keeps listing replaykit.lua ("Error opening file: (null)" every launch), the All-In-One scene + its sources, the Custom Controls browser dock, and the generated obs theme all stay behind.
pub fn remove_replaykit_from_obs_config(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    ok &= scrub_scene_collections(log);
    ok &= scrub_obs_inis(log);
    ok &= remove_generated_obs_themes(log);
    ok
}

// the plugin adds the game out of focus card to the scenes of any collection with a capture source, the ones of the user too, and it has no settings to recognise it by; it goes even where a kept scene lists it, since its source type leaves with the plugin
fn is_focus_card(src: &Map<String, Value>) -> bool {
    src.get("id").and_then(Value::as_str) == Some(OVERLAY_SCENE_FOCUS_CARD_SOURCE_KIND)
}

fn looks_like_replaykit_source(src: &Map<String, Value>) -> bool {
    let id = src.get("id").and_then(Value::as_str).unwrap_or("");
    let name = src.get("name").and_then(Value::as_str).unwrap_or("");
    if id.eq_ignore_ascii_case(OVERLAY_SCENE_INPUT_OVERLAY_SOURCE_KIND) {
        return true;
    }
    if is_focus_card(src) {
        return true;
    }
    if name == OVERLAY_SCENE_DESKTOP_AUDIO_SOURCE_NAME
        || name == OVERLAY_SCENE_DISCORD_AUDIO_SOURCE_NAME
    {
        return true;
    }
    if let Some(settings) = src.get("settings")
        && let Ok(raw) = serde_json::to_string(settings)
        && raw.to_ascii_lowercase().contains("obs-replaykit")
    {
        return true;
    }
    false
}

fn scrub_scene_collections(log: &mut dyn FnMut(&str)) -> bool {
    let scenes_dir = config::obs_config().join("basic").join("scenes");
    if !scenes_dir.is_dir() {
        return true;
    }
    let Ok(entries) = fs::read_dir(&scenes_dir) else {
        return true;
    };
    let mut ok = true;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }
        let path_str = path.to_string_lossy();
        if path_str.to_ascii_lowercase().contains(".bak") {
            continue;
        }
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");

        let mut root_val: Value = match fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
                    .map_err(|e| e.to_string())
            }) {
            Ok(v) => v,
            Err(e) => {
                log(&format!("warn: could not read {fname}: {e}"));
                continue;
            }
        };
        let Some(root) = root_val.as_object_mut() else {
            continue;
        };

        let mut sources = root
            .remove("sources")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let mut groups = root
            .remove("groups")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let mut removed_scenes: Vec<String> = Vec::new();
        let mut removed_sources: Vec<String> = Vec::new();
        let mut changed = false;

        // drop the replaykit.lua entry from the scripts-tool module
        if let Some(scripts) = root
            .get_mut("modules")
            .and_then(Value::as_object_mut)
            .and_then(|m| m.get_mut("scripts-tool"))
            .and_then(Value::as_array_mut)
        {
            let before = scripts.len();
            scripts.retain(|s| {
                !s.as_object()
                    .and_then(|o| o.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("replaykit")
            });
            if scripts.len() != before {
                changed = true;
            }
        }

        // remove the scenes of replaykit, keeping the first as a shell in case the collection ends up empty
        let mut shell: Option<Map<String, Value>> = None;
        let mut rk_item_names: HashSet<String> = HashSet::new();
        sources.retain(|token| {
            let Some(scene) = token.as_object() else {
                return true;
            };
            let is_rk_scene = scene.get("id").and_then(Value::as_str) == Some("scene")
                && scene.get("name").and_then(Value::as_str) == Some("All-In-One");
            if !is_rk_scene {
                return true;
            }
            if let Some(items) = scene
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|s| s.get("items"))
                .and_then(Value::as_array)
            {
                for it in items {
                    if let Some(n) = it.get("name").and_then(Value::as_str)
                        && !n.is_empty()
                    {
                        rk_item_names.insert(n.to_string());
                    }
                }
            }
            if shell.is_none() {
                shell = Some(scene.clone());
            }
            if let Some(n) = scene.get("name").and_then(Value::as_str) {
                removed_scenes.push(n.to_string());
            }
            changed = true;
            false
        });
        if !removed_scenes.is_empty()
            && let Some(order) = root.get_mut("scene_order").and_then(Value::as_array_mut)
        {
            order.retain(|o| {
                let n = o.get("name").and_then(Value::as_str).unwrap_or("");
                !removed_scenes.iter().any(|r| r == n)
            });
        }

        // names the surviving scenes still list (a doomed group must not shield its children, so groups are not counted yet)
        let mut scene_refs: HashSet<String> = HashSet::new();
        for scene in sources
            .iter()
            .filter_map(Value::as_object)
            .filter(|s| s.get("id").and_then(Value::as_str) == Some("scene"))
        {
            if let Some(items) = scene
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|s| s.get("items"))
                .and_then(Value::as_array)
            {
                for it in items {
                    if let Some(n) = it.get("name").and_then(Value::as_str)
                        && !n.is_empty()
                    {
                        scene_refs.insert(n.to_string());
                    }
                }
            }
        }

        // drop the groups of replaykit first -- one no surviving scene lists and that is replaykits own or came from the removed scene
        groups.retain(|token| {
            let Some(g) = token.as_object() else {
                return true;
            };
            let name = g.get("name").and_then(Value::as_str).unwrap_or("");
            if scene_refs.contains(name) {
                return true;
            }
            if !looks_like_replaykit_source(g) && !rk_item_names.contains(name) {
                return true;
            }
            removed_sources.push(name.to_string());
            changed = true;
            false
        });

        // now the reference set is the surviving scenes plus the groups that survived
        let mut referenced = scene_refs;
        for g in groups.iter().filter_map(Value::as_object) {
            if let Some(items) = g
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|s| s.get("items"))
                .and_then(Value::as_array)
            {
                for it in items {
                    if let Some(n) = it.get("name").and_then(Value::as_str)
                        && !n.is_empty()
                    {
                        referenced.insert(n.to_string());
                    }
                }
            }
        }

        // remove the replaykit sources and whatever the removed scene held that nothing kept still uses
        sources.retain(|token| {
            let Some(src) = token.as_object() else {
                return true;
            };
            if src.get("id").and_then(Value::as_str) == Some("scene") {
                return true;
            }
            let name = src.get("name").and_then(Value::as_str).unwrap_or("");
            if referenced.contains(name) && !is_focus_card(src) {
                return true;
            }
            if !looks_like_replaykit_source(src) && !rk_item_names.contains(name) {
                return true;
            }
            removed_sources.push(name.to_string());
            changed = true;
            false
        });

        // drop now-dangling items from the scenes and groups that survived
        let known: HashSet<String> = sources
            .iter()
            .chain(groups.iter())
            .filter_map(Value::as_object)
            .filter_map(|s| s.get("name").and_then(Value::as_str))
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect();
        for container in sources.iter_mut().chain(groups.iter_mut()) {
            if let Some(items) = container
                .as_object_mut()
                .and_then(|o| o.get_mut("settings"))
                .and_then(Value::as_object_mut)
                .and_then(|s| s.get_mut("items"))
                .and_then(Value::as_array_mut)
            {
                let before = items.len();
                items.retain(|it| {
                    it.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| known.contains(n))
                });
                if items.len() != before {
                    changed = true;
                }
            }
        }

        // never leave the collection with zero scenes
        let has_scene = sources
            .iter()
            .filter_map(Value::as_object)
            .any(|s| s.get("id").and_then(Value::as_str) == Some("scene"));
        if !has_scene && let Some(mut sh) = shell {
            sh.insert("name".into(), json!("Scene"));
            sh.insert("uuid".into(), json!(uuid::Uuid::new_v4().to_string()));
            sh.insert(
                "settings".into(),
                json!({ "id_counter": 0, "custom_size": false, "items": [] }),
            );
            sources.push(Value::Object(sh));
            root.insert("scene_order".into(), json!([{ "name": "Scene" }]));
            log(&format!(
                "scrubbed {fname}: collection was entirely ReplayKit, left a blank \"Scene\""
            ));
        }

        // repoint the active scene if it named something removed
        let first_scene: Option<String> = root
            .get("scene_order")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                sources
                    .iter()
                    .filter_map(Value::as_object)
                    .find(|s| s.get("id").and_then(Value::as_str) == Some("scene"))
                    .and_then(|s| s.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        if let Some(ref fs_name) = first_scene {
            for key in ["current_scene", "current_program_scene"] {
                if let Some(cur) = root.get(key).and_then(Value::as_str)
                    && removed_scenes.iter().any(|r| r == cur)
                {
                    root.insert(key.into(), json!(fs_name));
                    changed = true;
                }
            }
        }

        if !changed {
            continue;
        }
        root.insert("sources".into(), Value::Array(sources));
        root.insert("groups".into(), Value::Array(groups));

        match serde_json::to_string_pretty(&root_val)
            .map_err(|e| std::io::Error::other(e.to_string()))
            .and_then(|s| replaykit_shared::win32_common::write_file_atomic(&path, s.as_bytes()))
        {
            Ok(()) => {
                let mut distinct_sources = Vec::new();
                let mut seen = HashSet::new();
                for s in &removed_sources {
                    if seen.insert(s.clone()) {
                        distinct_sources.push(s.clone());
                    }
                }
                let mut msg = format!("scrubbed {fname}");
                if !removed_scenes.is_empty() {
                    msg.push_str(&format!("; scene(s): {}", removed_scenes.join(", ")));
                }
                if !distinct_sources.is_empty() {
                    msg.push_str(&format!("; source(s): {}", distinct_sources.join(", ")));
                }
                log(&msg);
            }
            Err(e) => {
                ok = false;
                log(&format!("warn: could not write {fname}: {e}"));
            }
        }
    }
    ok
}

fn scrub_obs_inis(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    for name in ["user.ini", "global.ini"] {
        let path = config::obs_config().join(name);
        if !path.is_file() {
            continue;
        }
        let original = match config::read_text_file_flexible(&path) {
            Ok(t) => t,
            Err(e) => {
                ok = false;
                log(&format!("warn: read {name}: {e}"));
                continue;
            }
        };
        let mut text = original.clone();

        // [BasicWindow] ExtraBrowserDocks -- pull the Custom Controls entry, keep every other dock
        if let Some(docks) = obs_ini::get(&text, "BasicWindow", "ExtraBrowserDocks") {
            let kept = strip_replaykit_dock(&docks);
            if kept != docks {
                text = obs_ini::set(&text, "BasicWindow", "ExtraBrowserDocks", &kept);
            }
        }

        // [BasicWindow] DockState -- the native plugin hid OBSs native "Controls" dock and OBS persisted that into this blob. it is an opaque QMainWindow::saveState() so there is no clean way to flip one dock; drop the whole line and OBS rebuilds its default layout (Controls dock visible) on next launch.
        if obs_ini::get(&text, "BasicWindow", "DockState").is_some() {
            text = obs_ini::remove(&text, "BasicWindow", "DockState");
        }

        // [Appearance] Theme= / [General] CurrentTheme= pointing at a generated ReplayKit theme -- drop the line, obs falls back to its default
        if obs_ini::get(&text, "Appearance", "Theme")
            .as_deref()
            .is_some_and(|v| {
                v.to_ascii_lowercase()
                    .starts_with(&THEME_SHEET_OBS_THEME_ID_PREFIX.to_ascii_lowercase())
            })
        {
            text = obs_ini::remove(&text, "Appearance", "Theme");
        }
        if obs_ini::get(&text, "General", "CurrentTheme")
            .as_deref()
            .is_some_and(|v| {
                v.to_ascii_lowercase()
                    .starts_with(&THEME_SHEET_OBS_THEME_ID_PREFIX.to_ascii_lowercase())
            })
        {
            text = obs_ini::remove(&text, "General", "CurrentTheme");
        }

        if text == original {
            continue;
        }
        match replaykit_shared::win32_common::write_file_atomic(&path, text.as_bytes()) {
            Ok(()) => log(&format!(
                "scrubbed {name} (Controls dock, ReplayKit theme; OBS dock layout resets to default)"
            )),
            Err(e) => {
                ok = false;
                log(&format!("warn: write {name}: {e}"));
            }
        }
    }
    ok
}

// the ExtraBrowserDocks value with the ReplayKit "Custom Controls" entry removed, re-escaped for obss ini parser (\ -> \\).
fn strip_replaykit_dock(ini_value: &str) -> String {
    let unescaped = ini_value.replace("\\\\", "\\");
    let Ok(Value::Array(docks)) = serde_json::from_str::<Value>(&unescaped) else {
        return ini_value.to_string();
    };
    let kept: Vec<Value> = docks
        .iter()
        .filter(|d| !is_replaykit_dock(d))
        .cloned()
        .collect();
    if kept.len() == docks.len() {
        return ini_value.to_string();
    }
    serde_json::to_string(&Value::Array(kept))
        .unwrap_or_else(|_| "[]".into())
        .replace('\\', "\\\\")
}

// the managed dock as Transform knows it, and any other dock page of the replaykit folder or the helper
fn is_replaykit_dock(item: &Value) -> bool {
    if transform::is_obs_replaykit_dock(item) {
        return true;
    }
    let url = item
        .as_object()
        .and_then(|o| o.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\\', "/")
        .to_ascii_lowercase();
    url.contains("obs-replaykit/obs-custom-dock/") || url.contains("controls_app.html")
}

fn remove_generated_obs_themes(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    let themes_dir = config::obs_config().join("themes");
    let prefix_lower = THEME_SHEET_OBS_THEME_FILE_PREFIX.to_ascii_lowercase();
    if let Ok(entries) = fs::read_dir(&themes_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let lower = fname.to_ascii_lowercase();
            if !lower.starts_with(&prefix_lower) || !lower.ends_with(".ovt") {
                continue;
            }
            match fs::remove_file(&p) {
                Ok(()) => log(&format!("removed generated theme {fname}")),
                Err(e) => {
                    ok = false;
                    log(&format!("warn: delete {fname}: {e}"));
                }
            }
        }
    }
    if let Ok(entries) = fs::read_dir(config::obs_config()) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().starts_with(".replaykit-"))
            {
                let _ = fs::remove_file(&p);
            }
        }
    }
    ok
}

// remove OBS Studio the way its own installer would: run the registered uninstaller silently (QuietUninstallString from the Uninstall key -- OBS writes it under WOW6432Node even for the 64-bit build -- else <obs>\uninstall.exe /S), wait for obs64.exe to go, then clear what it leaves behind (install dir, Start Menu shortcuts, a dangling Uninstall row). a broken/partial OBS has no working uninstaller, so the dir is force-removed when no obs64.exe remains. scenes + profiles under %APPDATA%\obs-studio are kept -- that matches a normal OBS uninstall.
pub fn uninstall_obs_studio(log: &mut dyn FnMut(&str)) -> bool {
    let obs_dir = config::programfiles_obs_dir();
    let had_core = obs::core_installed_at(obs_dir) || obs::find_obs_exe().is_some();

    let command = read_obs_quiet_uninstall_string();
    let mut exe: Option<PathBuf> = None;
    let mut arguments = String::from("/S");
    if let Some(cmd) = command
        && !cmd.is_empty()
    {
        let (e, mut args) = split_command_line(&cmd);
        if !args.to_ascii_lowercase().contains("/s") {
            args = format!("/S {args}").trim().to_string();
        }
        exe = Some(PathBuf::from(e));
        arguments = args;
    } else {
        let fallback = obs_dir.join("uninstall.exe");
        if fallback.is_file() {
            exe = Some(fallback);
        }
    }

    if let Some(ref exe_path) = exe
        && exe_path.is_file()
    {
        log(&format!(
            "running OBS Studio uninstaller: {} {arguments}",
            exe_path.display()
        ));
        match Command::new(exe_path)
            .raw_arg(&arguments)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(mut child) => {
                let deadline = Instant::now() + Duration::from_secs(120);
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => thread::sleep(Duration::from_millis(100)),
                        Err(_) => break,
                    }
                }
            }
            Err(e) => log(&format!("warn: OBS Studio uninstaller could not start: {e}")),
        }
        // nsis /S keeps running after the launcher returns -- wait for obs64.exe to actually be gone
        for _ in 0..120 {
            if obs::find_obs_exe().is_none() {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
    } else if had_core {
        log("warn: OBS Studio is installed but its uninstaller was not found; removing its files directly.");
    } else {
        log("OBS Studio is not installed; clearing any leftover files.");
    }

    // a real obs64.exe still there means the uninstaller genuinely failed -- never force-delete a working install
    if obs::core_installed_at(obs_dir) || obs::find_obs_exe().is_some() {
        log("warn: OBS Studio is still present after the uninstaller ran; it may need a manual uninstall.");
        return false;
    }

    let ok = remove_broken_obs_install_dir(obs_dir, log);
    remove_obs_start_menu_shortcuts(log);
    remove_dangling_obs_uninstall_keys(log);
    log(if had_core {
        "OBS Studio removed."
    } else {
        "OBS Studio leftovers cleared."
    });
    ok
}

// undo register_clip_notification_shortcut / the helpers toast notify: delete our own Start Menu shortcuts and the HKCU header registration, and un-stamp our AppUserModelID from OBS Studios own shortcut (left pristine).
pub fn remove_clip_notification_shortcut(log: &mut dyn FnMut(&str)) -> bool {
    let mut ok = true;
    let aumid = shortcuts::CLIP_NOTIFY_AUMID;

    let mut delete_if_present = |p: &Path| {
        if p.is_file() {
            match fs::remove_file(p) {
                Ok(()) => log(&format!("removed {}", p.display())),
                Err(e) => {
                    ok = false;
                    log(&format!("warn: could not remove {}: {e}", p.display()));
                }
            }
        }
    };

    delete_if_present(&shortcuts::user_programs().join("OBS ReplayKit.lnk"));
    delete_if_present(&shortcuts::all_users_programs().join("OBS ReplayKit.lnk"));

    // a user-scope "OBS Studio.lnk" only exists if we wrote it as a fallback -- drop it when it carries our id
    let user_obs = shortcuts::user_programs().join("OBS Studio.lnk");
    if shortcuts::has_aumid(&user_obs, aumid) {
        delete_if_present(&user_obs);
    }

    // OBSs own all-users shortcut: never delete it here, only clear our property
    let all_obs = shortcuts::all_users_programs().join("OBS Studio.lnk");
    if shortcuts::has_aumid(&all_obs, aumid) {
        shortcuts::clear_aumid(&all_obs, log);
    }

    let wkey = wide(r"Software\Classes\AppUserModelId");
    let mut h = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wkey.as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut h,
        )
    }
    .is_ok()
    {
        let _g = RegKeyGuard(h);
        let waumid = wide(aumid);
        let _ = unsafe { RegDeleteTreeW(h, PCWSTR(waumid.as_ptr())) };
    }
    ok
}

fn remove_obs_start_menu_shortcuts(log: &mut dyn FnMut(&str)) {
    let roots = [shortcuts::all_users_programs(), shortcuts::user_programs()];
    for root in roots {
        let folder = root.join("OBS Studio");
        if folder.is_dir()
            && !win32::is_reparse_point(&folder)
            && fs::remove_dir_all(&folder).is_ok()
        {
            log(&format!("removed Start Menu folder {}", folder.display()));
        }
        let lnk = root.join("OBS Studio.lnk");
        if lnk.is_file() && !win32::is_reparse_point(&lnk) && fs::remove_file(&lnk).is_ok() {
            log(&format!("removed {}", lnk.display()));
        }
    }
}

// drop the "OBS Studio" Add/Remove Programs row, but only when what it points at is gone -- never orphan a live install.
fn remove_dangling_obs_uninstall_keys(log: &mut dyn FnMut(&str)) {
    let hives = [
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY.0),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY.0),
        (HKEY_CURRENT_USER, KEY_WOW64_64KEY.0),
    ];
    let wsub = wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall");
    for (hive, view) in hives {
        let mut uninstall = HKEY::default();
        let sam = REG_SAM_FLAGS(KEY_READ.0 | KEY_WRITE.0 | view);
        if unsafe { RegOpenKeyExW(hive, PCWSTR(wsub.as_ptr()), Some(0), sam, &mut uninstall) }.is_err()
        {
            continue;
        }
        let _ug = RegKeyGuard(uninstall);
        for name in win32::reg_enum_subkeys(uninstall) {
            let (display, loc) = match win32::reg_open_read(uninstall, &name, view) {
                Some(app) => {
                    let _ag = RegKeyGuard(app);
                    (
                        win32::reg_query_sz(app, "DisplayName"),
                        win32::reg_query_sz(app, "InstallLocation"),
                    )
                }
                None => continue,
            };
            let Some(disp) = display else {
                continue;
            };
            if !disp.to_ascii_lowercase().starts_with("obs studio") {
                continue;
            }
            if let Some(ref l) = loc
                && !l.is_empty()
                && obs::core_installed_at(Path::new(l))
            {
                continue;
            }
            let wname = wide(&name);
            if unsafe { RegDeleteTreeW(uninstall, PCWSTR(wname.as_ptr())) }.is_ok() {
                log(&format!("removed stale registry entry Uninstall\\{name}"));
            }
        }
    }
}

fn read_obs_quiet_uninstall_string() -> Option<String> {
    let hives = [
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY.0),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY.0),
        (HKEY_CURRENT_USER, KEY_WOW64_64KEY.0),
    ];
    for (hive, view) in hives {
        let Some(uninstall) = win32::reg_open_read(
            hive,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            view,
        ) else {
            continue;
        };
        let _ug = RegKeyGuard(uninstall);
        for name in win32::reg_enum_subkeys(uninstall) {
            let Some(app) = win32::reg_open_read(uninstall, &name, view) else {
                continue;
            };
            let _ag = RegKeyGuard(app);
            let Some(disp) = win32::reg_query_sz(app, "DisplayName") else {
                continue;
            };
            if !disp.to_ascii_lowercase().starts_with("obs studio") {
                continue;
            }
            return win32::reg_query_sz(app, "QuietUninstallString")
                .or_else(|| win32::reg_query_sz(app, "UninstallString"));
        }
    }
    None
}

// split "\"C:\\path\\uninstall.exe\" /S" into the exe and the rest.
fn split_command_line(command: &str) -> (String, String) {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('"')
        && let Some(end) = rest.find('"')
    {
        return (rest[..end].to_string(), rest[end + 1..].trim().to_string());
    }
    match command.find(' ') {
        None => (command.to_string(), String::new()),
        Some(space) => (
            command[..space].to_string(),
            command[space + 1..].trim().to_string(),
        ),
    }
}

// the removal behind the uninstall window and the Uninstall button of the setup window, which starts obs again afterwards unless obs itself went too
pub fn run_uninstall(
    progress: &mut dyn InstallProgress,
    keep_user_settings: bool,
    remove_obs: bool,
) -> Result<(), SetupError> {
    run_cleanup(progress, keep_user_settings, remove_obs)?;
    if remove_obs {
        return Ok(());
    }
    if !obs::launch_obs(Some(&mut |m| progress.log_line(m))) {
        progress.log_line("warn: could not relaunch OBS");
    }
    Ok(())
}

pub fn run_cleanup(
    progress: &mut dyn InstallProgress,
    keep_user_settings: bool,
    remove_obs: bool,
) -> Result<Vec<String>, SetupError> {
    // a detached restart would start obs again in the middle of the removal
    let _operation = windows_env::try_take_obs_operation(OBS_EXIT_SETUP_GATE_WAIT_MS as u32)
        .ok_or_else(|| {
            SetupError::plain(setup_locale::message(
                "setup.anotherReplaykitUpdateIsAlready",
                &[],
            ))
        })?;
    let transaction = RuntimeTransaction::open()?;

    struct CleanupState {
        state_saved: bool,
        history_emptied: bool,
    }
    let mut st = CleanupState {
        state_saved: true,
        history_emptied: false,
    };

    type StepFn<'a> =
        Box<dyn FnOnce(&mut dyn InstallProgress, &mut CleanupState) -> Result<bool, SetupError> + 'a>;
    let mut steps: Vec<(Text, Text, StepFn<'_>)> = Vec::new();
    macro_rules! add {
        ($title:expr, $detail:expr, $body:expr) => {
            steps.push(($title, $detail, Box::new($body)));
        };
    }

    add!(
        setup_locale::pair("setup.closeObs", &[]),
        setup_locale::pair("setup.stopsObsAndReplaykitHelpersBut", &[]),
        |p, _st| {
            stop_obs_and_helpers(&mut |m| p.log_line(m))?;
            transaction.recover(Some(&mut |m| p.log_line(m)))?;
            Ok(true)
        }
    );
    add!(
        setup_locale::pair("setup.restoreObsBrowser", &[]),
        setup_locale::pair("setup.restoresTheOriginalObsBrowserProcess", &[]),
        |p, _st| {
            match process_host::restore(Some(&mut |m| p.log_line(m))) {
                Ok(ok) => Ok(ok),
                Err(e) => {
                    p.log_line(&format!("warn: OBS browser restore failed: {e}"));
                    Ok(false)
                }
            }
        }
    );
    add!(
        setup_locale::pair("setup.removeLaunchPermission", &[]),
        setup_locale::pair("setup.deletesTheReplaykitScheduledTask", &[]),
        |p, _st| Ok(scheduled_task::delete_elevation_task(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeWindowsStartup", &[]),
        setup_locale::pair("setup.stopsReplaykitFromLaunchingObsWhen", &[]),
        |p, _st| Ok(startup::configure_obs_startup(false, &mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeWindowsSleepOverride", &[]),
        setup_locale::pair("setup.restoresDefaultWindowsSleepBehaviorFor", &[]),
        |p, _st| Ok(sleep_override::remove_sleep_override(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.releaseTheHelperPort", &[]),
        setup_locale::pair("setup.givesThePortReplaykitReservedBack", &[]),
        |p, _st| {
            helper_port::release(&mut |m| p.log_line(m));
            Ok(true)
        }
    );
    add!(
        setup_locale::pair("setup.removeObsPlugins", &[]),
        setup_locale::pair("setup.deletesReplaykitObsPluginsFromThe", &[]),
        |p, _st| Ok(remove_replaykit_plugins(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeReplaykitFromObs", &[]),
        setup_locale::pair("setup.removesTheReplaykitSceneSourcesCustom", &[]),
        |p, _st| Ok(remove_replaykit_from_obs_config(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeClipNotifications", &[]),
        setup_locale::pair("setup.removesTheStartMenuShortcutAnd", &[]),
        |p, _st| Ok(remove_clip_notification_shortcut(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeObsStreamAudio", &[]),
        setup_locale::pair("setup.uninstallsTheReplaykitVirtualAudioDevice", &[]),
        |p, _st| Ok(vb_cable::uninstall_vbcable(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.removeVirtualDisplayDriver", &[]),
        setup_locale::pair("setup.deletesTheOptionalVirtualDisplayDriver", &[]),
        |p, _st| Ok(virtual_display_driver::remove(&mut |m| p.log_line(m)))
    );
    if keep_user_settings {
        add!(
            setup_locale::pair("setup.keepReplaykitSettings", &[]),
            setup_locale::pair("setup.savesCurrentReplaykitSettingsForThe", &[]),
            |p, st| {
                st.state_saved = save_user_settings(&mut |m| p.log_line(m));
                Ok(st.state_saved)
            }
        );
    } else {
        add!(
            setup_locale::pair("setup.removeReplaykitSettings", &[]),
            setup_locale::pair("setup.deletesSavedReplaykitPreferences", &[]),
            |p, _st| Ok(remove_user_settings(&mut |m| p.log_line(m)))
        );
    }
    add!(
        setup_locale::pair("setup.emptyDeletedHistory", &[]),
        setup_locale::pair("setup.deletesTheClipsAndScreenshotsThat", &[]),
        |p, st| {
            st.history_emptied = empty_deleted_history(&mut |m| p.log_line(m));
            Ok(st.history_emptied)
        }
    );
    add!(
        setup_locale::pair("setup.wipeObsReplaykitConfig", &[]),
        setup_locale::pair("setup.deletesReplaykitSObsConfigFolder", &[]),
        |p, st| Ok(st.state_saved && st.history_emptied && wipe_obs_config(&mut |m| p.log_line(m)))
    );
    add!(
        setup_locale::pair("setup.clearTheSetupCache", &[]),
        setup_locale::pair("setup.removesStreamableLoginDataAndSchedules", &[]),
        |p, _st| Ok(clear_setup_cache(keep_user_settings, &mut |m| p.log_line(m)))
    );
    if remove_obs {
        add!(
            setup_locale::pair("setup.uninstallObsStudio", &[]),
            setup_locale::pair("setup.runsObsStudioSOwnUninstaller", &[]),
            |p, _st| Ok(uninstall_obs_studio(&mut |m| p.log_line(m)))
        );
    }

    let total = steps.len();
    progress.set_total_steps(total);
    for (i, (title, detail, action)) in steps.into_iter().enumerate() {
        apply::run_apply_step(progress, i + 1, &title, &detail, |p| action(p, &mut st))?;
    }
    let done_title = setup_locale::pair("setup.cleanupComplete", &[]);
    let done_detail = setup_locale::pair("setup.obsReplaykitChangesWereRemoved", &[]);
    progress.render(total, &done_title, &done_detail, "done");
    Ok(progress.issues().to_vec())
}
