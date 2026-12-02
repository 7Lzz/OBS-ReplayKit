// pin the obs tray icon so windows never buries it behind the '^' overflow arrow
use crate::config;
use crate::win32::{self, RegKeyGuard, wide};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::core::PCWSTR;

const NOTIFY_ICON_SETTINGS: &str = r"Control Panel\NotifyIconSettings";

// last n path segments, lowercased -- windows stores a standard installs executablepath knownfolderid-relative instead of a plain drive letter, so comparing full paths would never match, but the tail is stable either way.
fn path_tail(path_str: &str, parts: usize) -> String {
    let normalized = path_str.replace('/', "\\");
    let segments: Vec<&str> = normalized.split('\\').filter(|s| !s.is_empty()).collect();
    let skip = segments.len().saturating_sub(parts);
    segments[skip..].join("\\").to_ascii_lowercase()
}

// sets isPromoted=1 on obss tray icon entry so windows always shows it instead of hiding it behind the overflow arrow; no-op if obs has never registered a tray icon yet or the registry layout looks unexpected, since this is a reverse-engineered per-user scheme, not a documented api.
pub fn pin_obs_tray_icon(log: &mut dyn FnMut(&str)) -> bool {
    let Some(obs_exe) = config::find_obs_exe_candidate() else {
        return false;
    };
    let target = path_tail(&obs_exe.to_string_lossy(), 4);

    let Some(root) = win32::reg_open_read(HKEY_CURRENT_USER, NOTIFY_ICON_SETTINGS, 0) else {
        log("OBS tray icon not pinned: no tray icons registered on this account yet");
        return false;
    };
    let _root_guard = RegKeyGuard(root);

    for subkey_name in win32::reg_enum_subkeys(root) {
        let wsub = wide(&subkey_name);
        let mut sub = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(wsub.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut sub,
            )
        }
        .is_err()
        {
            continue;
        }
        let _sub_guard = RegKeyGuard(sub);
        let Some(exe_path) = win32::reg_query_sz(sub, "ExecutablePath") else {
            continue;
        };
        if path_tail(&exe_path, 4) != target {
            continue;
        }
        if win32::reg_query_dword(sub, "IsPromoted").unwrap_or(0) == 1 {
            log("OBS tray icon already pinned");
            return true;
        }
        let wval = wide("IsPromoted");
        let one: u32 = 1;
        let bytes = one.to_le_bytes();
        if unsafe { RegSetValueExW(sub, PCWSTR(wval.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) }
            .is_ok()
        {
            log("OBS tray icon pinned to the taskbar");
            return true;
        }
    }

    log("OBS tray icon not pinned: no matching entry yet (run OBS at least once first)");
    false
}

// sets isPromoted=0, restoring windows default overflow behaviour; same match/no-op rules as pin_obs_tray_icon.
pub fn unpin_obs_tray_icon(log: &mut dyn FnMut(&str)) -> bool {
    let Some(obs_exe) = config::find_obs_exe_candidate() else {
        return false;
    };
    let target = path_tail(&obs_exe.to_string_lossy(), 4);

    let Some(root) = win32::reg_open_read(HKEY_CURRENT_USER, NOTIFY_ICON_SETTINGS, 0) else {
        return false;
    };
    let _root_guard = RegKeyGuard(root);

    for subkey_name in win32::reg_enum_subkeys(root) {
        let wsub = wide(&subkey_name);
        let mut sub = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(wsub.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut sub,
            )
        }
        .is_err()
        {
            continue;
        }
        let _sub_guard = RegKeyGuard(sub);
        let Some(exe_path) = win32::reg_query_sz(sub, "ExecutablePath") else {
            continue;
        };
        if path_tail(&exe_path, 4) != target {
            continue;
        }
        let wval = wide("IsPromoted");
        let zero: u32 = 0;
        let bytes = zero.to_le_bytes();
        if unsafe { RegSetValueExW(sub, PCWSTR(wval.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) }
            .is_ok()
        {
            log("OBS tray icon unpinned");
            return true;
        }
    }
    false
}
