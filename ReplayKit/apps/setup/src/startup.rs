// windows startup integration for launching obs with replaykit: a shortcut in the startup folder of the user, written in-process thru com with no script or shell started for it, since that shape is what av heuristics flag
use crate::config;
use crate::obs;
use crate::setup_locale;
use crate::win32::{self, RegKeyGuard, wide, wide_path};
use replaykit_shared::values::{
    OBS_LAUNCH_ARGUMENTS, OBS_LAUNCH_LEGACY_RUN_VALUE_NAME, OBS_LAUNCH_STARTUP_SHORTCUT_NAME,
};
use std::fs;
use std::path::PathBuf;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, RegDeleteValueW, RegOpenKeyExW,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{Interface, PCWSTR};

const VALUE_NAME: &str = OBS_LAUNCH_LEGACY_RUN_VALUE_NAME;
const SHORTCUT_NAME: &str = OBS_LAUNCH_STARTUP_SHORTCUT_NAME;

fn startup_folder() -> Option<PathBuf> {
    let appdata = config::appdata();
    if appdata.as_os_str().is_empty() {
        return None;
    }
    Some(
        appdata
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup"),
    )
}

fn startup_shortcut_path() -> Option<PathBuf> {
    Some(startup_folder()?.join(SHORTCUT_NAME))
}

fn remove_legacy_run_value(log: &mut dyn FnMut(&str)) -> bool {
    let wkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut h = HKEY::default();
    let res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wkey.as_ptr()),
            Some(0),
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut h,
        )
    };
    if res.is_err() {
        return true;
    }
    let _g = RegKeyGuard(h);
    if win32::reg_query_sz(h, VALUE_NAME).is_some() {
        let wval = wide(VALUE_NAME);
        let dres = unsafe { RegDeleteValueW(h, PCWSTR(wval.as_ptr())) };
        if dres.is_err() {
            log(&format!(
                "warn: could not remove legacy Windows startup registry entry: {dres:?}"
            ));
            return false;
        }
        log("Windows startup: removed legacy registry entry");
    }
    true
}

// write the startup shortcut directly through IShellLinkW COM with no script host started
fn create_startup_shortcut(log: &mut dyn FnMut(&str)) -> bool {
    let Some(obs_exe) = obs::find_obs_exe() else {
        log("warn: OBS install not found - Windows startup was not changed");
        return false;
    };
    let Some(shortcut_path) = startup_shortcut_path() else {
        log("warn: Windows Startup folder was not found");
        return false;
    };

    if let Some(parent) = shortcut_path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log(&format!("warn: could not create Windows Startup folder: {e}"));
        return false;
    }

    let desc = setup_locale::message("settings.startObsReplaykitWhenWindowsSigns", &[]);
    let res: Result<(), String> = (|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let wexe = wide_path(&obs_exe);
        link.SetPath(PCWSTR(wexe.as_ptr())).map_err(|e| e.to_string())?;
        let wargs = wide(OBS_LAUNCH_ARGUMENTS);
        link.SetArguments(PCWSTR(wargs.as_ptr())).map_err(|e| e.to_string())?;
        if let Some(dir) = obs_exe.parent() {
            let wdir = wide_path(dir);
            link.SetWorkingDirectory(PCWSTR(wdir.as_ptr())).map_err(|e| e.to_string())?;
        }
        link.SetIconLocation(PCWSTR(wexe.as_ptr()), 0).map_err(|e| e.to_string())?;
        let wdesc = wide(&desc);
        link.SetDescription(PCWSTR(wdesc.as_ptr())).map_err(|e| e.to_string())?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let wlnk = wide_path(&shortcut_path);
        pf.Save(PCWSTR(wlnk.as_ptr()), true).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = res {
        log(&format!("warn: could not create Windows startup shortcut: {e}"));
        return false;
    }

    log(&format!(
        "Windows startup: created shortcut at {}",
        shortcut_path.display()
    ));
    true
}

fn delete_startup_shortcut(log: &mut dyn FnMut(&str)) -> bool {
    let Some(shortcut_path) = startup_shortcut_path() else {
        return true;
    };
    if shortcut_path.is_file()
        && let Err(e) = fs::remove_file(&shortcut_path)
    {
        log(&format!("warn: could not remove Windows startup shortcut: {e}"));
        return false;
    }
    log("Windows startup: removed Startup folder shortcut");
    true
}

// an update can bring new launch flags, and a startup shortcut written by an older version would keep starting obs without them; a shortcut that is not there stays away, since that was the users choice
pub fn refresh_obs_startup(log: &mut dyn FnMut(&str)) {
    let Some(shortcut_path) = startup_shortcut_path() else {
        return;
    };
    if !shortcut_path.is_file() {
        return;
    }
    if create_startup_shortcut(log) {
        log("Windows startup: shortcut refreshed");
    }
}

// add or remove obs replaykit from the current users windows startup apps.
pub fn configure_obs_startup(enabled: bool, log: &mut dyn FnMut(&str)) -> bool {
    if enabled {
        let mut registry_removed = remove_legacy_run_value(log);
        let created = create_startup_shortcut(log);
        if created {
            registry_removed = remove_legacy_run_value(log) && registry_removed;
            log("Windows startup: OBS will start when you sign in");
        }
        return created && registry_removed;
    }

    let shortcut_removed = delete_startup_shortcut(log);
    let reg_removed = remove_legacy_run_value(log);
    log("Windows startup: off");
    shortcut_removed && reg_removed
}
