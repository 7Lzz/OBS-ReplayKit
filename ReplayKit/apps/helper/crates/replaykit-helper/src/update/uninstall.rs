// uninstall and Discord screenshare setup launcher
use crate::locales;
use crate::log;
use crate::process_args;
use crate::shared_values::REPLAYKIT_FOLDER_SETUP_EXE;
use crate::state::constants;
use crate::update::setup_exe::{self, SetupExeError};
use crate::update::updater;
use crate::win32;
use serde_json::{Value, json};
use std::path::PathBuf;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub fn get_setup_cache_dir() -> PathBuf {
    constants::user_state_dir()
}

pub fn get_setup_executable() -> PathBuf {
    get_setup_cache_dir().join(REPLAYKIT_FOLDER_SETUP_EXE)
}

pub fn start_cleanup_from_settings(body: &str) -> Result<Value, SetupExeError> {
    if body.trim().is_empty() {
        return Err(SetupExeError::plain(locales::message(
            "update.missingUninstallConfirmation",
            &[],
        )));
    }
    let incoming: Value = serde_json::from_str(body)
        .map_err(|e| SetupExeError::plain(e.to_string()))?;
    if incoming.get("confirm").and_then(Value::as_str) != Some("confirm") {
        return Err(SetupExeError::plain(locales::message(
            "update.invalidUninstallConfirmation",
            &[],
        )));
    }
    let keep_user_settings = match incoming.get("keepUserSettings") {
        None => true,
        Some(v) => v.as_bool().ok_or_else(|| {
            SetupExeError::plain(locales::message("update.keepUserSettingsMustBeA", &[]))
        })?,
    };
    let remove_obs = match incoming.get("removeObs") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            SetupExeError::plain(locales::message("update.removeObsMustBeAJson", &[]))
        })?,
    };

    let mut args: Vec<&str> = vec!["--uninstall"];
    if !keep_user_settings {
        args.push("--remove-user-settings");
    }
    if remove_obs {
        args.push("--remove-obs");
    }
    let pid = start_setup(
        &args,
        &locales::message("update.couldNotStartReplaykitUninstall", &[]),
        "ReplayKit uninstall",
    )?;
    Ok(json!({
        "ok": true,
        "processId": pid,
        "message": locales::message("update.uninstallStartedFollowTheProgressWindow", &[]),
    }))
}

pub fn start_discord_screenshare_install() -> Result<Value, SetupExeError> {
    run_discord_screenshare_mode(true)
}

pub fn start_discord_screenshare_removal() -> Result<Value, SetupExeError> {
    run_discord_screenshare_mode(false)
}

fn run_discord_screenshare_mode(install: bool) -> Result<Value, SetupExeError> {
    let verb = if install {
        "--install-discord-screenshare"
    } else {
        "--uninstall-discord-screenshare"
    };
    let failed = if install {
        locales::message("update.couldNotStartDiscordScreenshareInstall", &[])
    } else {
        locales::message("update.couldNotStartDiscordScreenshareRemoval", &[])
    };
    let what = if install {
        "Discord screenshare install"
    } else {
        "Discord screenshare removal"
    };
    let pid = start_setup(&[verb, "--start-delay-ms", "900"], &failed, what)?;

    if let Err(e) = updater::update_settings_fields(|s| {
        s.insert("discord_screenshare_enabled".into(), Value::Bool(install));
        s.insert("discord_projector_enabled".into(), Value::Bool(install));
    }) {
        log::write(&format!("Discord screenshare settings flip failed: {e}"));
    }

    let message = if install {
        locales::message("common.installingDiscordScreenshareSupportObsWill", &[])
    } else {
        locales::message("common.removingDiscordScreenshareSupportObsWill", &[])
    };
    Ok(json!({ "ok": true, "processId": pid, "message": message }))
}

fn start_setup(args: &[&str], failed: &str, what: &str) -> Result<u32, SetupExeError> {
    let cache_dir = get_setup_cache_dir();
    let setup_exe = get_setup_executable();
    let cache_prefix = format!(
        "{}\\",
        cache_dir.to_string_lossy().trim_end_matches('\\').to_ascii_lowercase()
    );
    if !setup_exe
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(&cache_prefix)
    {
        return Err(SetupExeError::plain(locales::message(
            "update.invalidSetupExecutablePath",
            &[],
        )));
    }
    setup_exe::ensure(true)?;

    let joined = process_args::join(args);
    if win32::is_admin() {
        let cmd_line = format!("{} {joined}", process_args::quote(&setup_exe.to_string_lossy()));
        let pid = win32::spawn_detached(&cmd_line, Some(&cache_dir));
        if pid == 0 {
            return Err(SetupExeError::plain(failed.to_string()));
        }
        log::write(&format!("{what} started detached as PID {pid}."));
        return Ok(pid);
    }

    let pid = updater::shell_execute_runas(&setup_exe, &joined, &cache_dir, SW_SHOWNORMAL.0)
        .map_err(|e| SetupExeError::plain(e))?;
    if pid == 0 {
        return Err(SetupExeError::plain(failed.to_string()));
    }
    log::write(&format!("{what} started elevated as PID {pid}."));
    Ok(pid)
}
