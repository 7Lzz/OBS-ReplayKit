// one setup or uninstall window at a time: a second launch brings the open one forward instead of running a second install over it
use crate::setup_log;
use crate::setup_window;
use crate::uninstall_window;
use crate::win32;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
};
use windows::core::PCWSTR;

const MUTEX_NAME: &str = r"Local\OBSReplayKitSetupWindow";

pub struct InstanceGuard(HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// None when another setup or uninstall window already holds it; the window that gets it keeps it until it closes
pub fn try_take() -> Option<InstanceGuard> {
    let name = win32::wide(MUTEX_NAME);
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
    let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if existed {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(InstanceGuard(handle))
}

// a launch moments after the first one can find no window yet, and then the first one shows itself anyway
pub fn show_open_window() {
    for class_name in [setup_window::CLASS_NAME, uninstall_window::CLASS_NAME] {
        let wclass = win32::wide(class_name);
        let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR(wclass.as_ptr()), PCWSTR::null()) }) else {
            continue;
        };
        if hwnd.0.is_null() {
            continue;
        }
        unsafe {
            let cmd = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            let _ = ShowWindow(hwnd, cmd);
            let _ = SetForegroundWindow(hwnd);
        }
        setup_log::line("another setup window is already open; brought it forward instead of opening a second one");
        return;
    }
}
