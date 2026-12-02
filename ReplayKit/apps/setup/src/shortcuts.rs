// minimal .lnk COM interop for the clip-notification shortcut. windows toasts from an unpackaged app need SOME start-menu shortcut carrying the apps AppUserModelID; rather than ship a separate "OBS ReplayKit" entry we stamp that id onto OBS Studios own shortcut (or, if that one is not writable, a same-named copy in the user scope so the start menu still shows a single "OBS Studio"). mirrors the interop the helpers toast code uses.
use crate::config;
use crate::win32::{wide, wide_path};
use replaykit_shared::values::TOAST_IDENTITY_APP_ID;
use std::fs;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
    STGM, STGM_READWRITE,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{GUID, Interface, PCWSTR};

pub const CLIP_NOTIFY_AUMID: &str = TOAST_IDENTITY_APP_ID;

const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

pub fn all_users_programs() -> PathBuf {
    config::programdata()
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
}

pub fn user_programs() -> PathBuf {
    config::appdata()
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
}

// add the AppUserModelID property to an existing .lnk. returns false if the file is missing or not writable.
pub fn stamp_aumid(lnk_path: &Path, aumid: &str, log: &mut dyn FnMut(&str)) -> bool {
    if !lnk_path.is_file() {
        return false;
    }
    let res: Result<(), String> = (|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let wlnk = wide_path(lnk_path);
        // IPersistFile.Load with STGM_READ is refused for .lnk property edits (STG_E_ACCESSDENIED even elevated); READWRITE works.
        pf.Load(PCWSTR(wlnk.as_ptr()), STGM(STGM_READWRITE.0))
            .map_err(|e| e.to_string())?;
        set_aumid_prop(&link, aumid)?;
        pf.Save(PCWSTR(wlnk.as_ptr()), true)
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!(
                "note: could not stamp notification id onto {}: {e}",
                lnk_path.display()
            ));
            false
        }
    }
}

// clear the AppUserModelID property from a .lnk (leave OBSs own shortcut pristine on a keep-OBS uninstall).
pub fn clear_aumid(lnk_path: &Path, log: &mut dyn FnMut(&str)) {
    if !lnk_path.is_file() {
        return;
    }
    let res: Result<(), String> = (|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let wlnk = wide_path(lnk_path);
        pf.Load(PCWSTR(wlnk.as_ptr()), STGM(STGM_READWRITE.0))
            .map_err(|e| e.to_string())?;
        let store: IPropertyStore = link.cast().map_err(|e| e.to_string())?;
        let pv = PROPVARIANT::default();
        store
            .SetValue(&PKEY_APP_USER_MODEL_ID, &pv)
            .map_err(|e| e.to_string())?;
        store.Commit().map_err(|e| e.to_string())?;
        pf.Save(PCWSTR(wlnk.as_ptr()), true)
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = res {
        log(&format!(
            "note: could not clear notification id from {}: {e}",
            lnk_path.display()
        ));
    }
}

// create a launcher .lnk (target obs64.exe, OBSs own icon) carrying the AppUserModelID.
pub fn write(lnk_path: &Path, target: &Path, aumid: &str, log: &mut dyn FnMut(&str)) -> bool {
    if target.as_os_str().is_empty() || !target.is_file() {
        return false;
    }
    if let Some(parent) = lnk_path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        log(&format!("note: could not write {}: {e}", lnk_path.display()));
        return false;
    }
    let res: Result<(), String> = (|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let wtarget = wide_path(target);
        link.SetPath(PCWSTR(wtarget.as_ptr()))
            .map_err(|e| e.to_string())?;
        let wempty = wide("");
        link.SetArguments(PCWSTR(wempty.as_ptr()))
            .map_err(|e| e.to_string())?;
        let wdir = target
            .parent()
            .map(wide_path)
            .unwrap_or_else(|| wide(""));
        link.SetWorkingDirectory(PCWSTR(wdir.as_ptr()))
            .map_err(|e| e.to_string())?;
        link.SetIconLocation(PCWSTR(wtarget.as_ptr()), 0)
            .map_err(|e| e.to_string())?;
        set_aumid_prop(&link, aumid)?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let wlnk = wide_path(lnk_path);
        pf.Save(PCWSTR(wlnk.as_ptr()), true)
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!("note: could not write {}: {e}", lnk_path.display()));
            false
        }
    }
}

pub fn has_aumid(lnk_path: &Path, aumid: &str) -> bool {
    if !lnk_path.is_file() {
        return false;
    }
    let res: Result<bool, String> = (|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        let pf: IPersistFile = link.cast().map_err(|e| e.to_string())?;
        let wlnk = wide_path(lnk_path);
        pf.Load(PCWSTR(wlnk.as_ptr()), STGM(STGM_READWRITE.0))
            .map_err(|e| e.to_string())?;
        let store: IPropertyStore = link.cast().map_err(|e| e.to_string())?;
        let pv = store
            .GetValue(&PKEY_APP_USER_MODEL_ID)
            .map_err(|e| e.to_string())?;
        let val = pv.to_string();
        Ok(val.eq_ignore_ascii_case(aumid))
    })();
    res.unwrap_or(false)
}

unsafe fn set_aumid_prop(link: &IShellLinkW, aumid: &str) -> Result<(), String> {
    let store: IPropertyStore = link.cast().map_err(|e| e.to_string())?;
    let pv = PROPVARIANT::from(aumid);
    unsafe {
        store
            .SetValue(&PKEY_APP_USER_MODEL_ID, &pv)
            .map_err(|e| e.to_string())?;
        store.Commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}
