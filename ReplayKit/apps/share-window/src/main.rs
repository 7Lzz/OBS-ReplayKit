// the share window: the window discord streams for share preview, in a process of its own so it outlives obs restarts, updates and crashes; the helper starts it while share preview is on and drives it over its command pipe
#![windows_subsystem = "windows"]

mod app;
mod audio_out;
mod card;
mod card_video;
mod control_pipe;
mod log;
mod protocol;
mod renderer;
mod security;
mod shared_state;
mod window;

use std::ffi::c_void;
use std::process::ExitCode;

use replaykit_shared::values::SHARE_WINDOW_INSTANCE_MUTEX_NAME;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HLOCAL, LocalFree};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows::Win32::System::Environment::GetCommandLineW;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, ReleaseMutex, SetProcessInformation,
};
use windows::Win32::UI::Shell::CommandLineToArgvW;
use windows::core::{PCSTR, PCWSTR};

use crate::app::{Options, ShareApp};
use crate::log::log;
use crate::security::UserOnlySecurity;

const REPLAYKIT_VERSION: &str = env!("REPLAYKIT_VERSION");

pub(crate) fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn windows_11_or_newer() -> bool {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OSVERSIONINFOW) -> i32;
    unsafe {
        let ntdll = wide_null("ntdll.dll");
        let Ok(module) = GetModuleHandleW(PCWSTR(ntdll.as_ptr())) else {
            return false;
        };
        let Some(proc) = GetProcAddress(module, PCSTR(c"RtlGetVersion".as_ptr().cast())) else {
            return false;
        };
        let get_version: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        get_version(&mut info) == 0 && info.dwMajorVersion == 10 && info.dwBuildNumber >= 22000
    }
}

// a window nobody looks at would otherwise run as a throttled background process, and discord captures it at the pace it presents
fn opt_out_of_power_throttling() {
    let mut control_mask = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    if windows_11_or_newer() {
        control_mask |= PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    }
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control_mask,
        StateMask: 0,
    };
    let ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const PROCESS_POWER_THROTTLING_STATE as *const c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    };
    if ok.is_err() {
        log!(
            "could not opt out of windows power throttling: {}",
            unsafe { GetLastError().0 }
        );
    }
}

// --title <text> --keep <seconds>, both required, since the helper owns both values
fn parse_options() -> Option<Options> {
    let mut count = 0i32;
    let argv = unsafe { CommandLineToArgvW(GetCommandLineW(), &mut count) };
    if argv.is_null() {
        return None;
    }
    let mut title = String::new();
    let mut have_title = false;
    let mut keep_seconds = 0i64;
    let mut have_keep = false;
    let mut i = 1isize;
    while i + 1 < count as isize {
        let name = unsafe { (*argv.offset(i)).to_string().unwrap_or_default() };
        let value = unsafe { (*argv.offset(i + 1)).to_string().unwrap_or_default() };
        if name == "--title" && !value.is_empty() && value.encode_utf16().count() <= 256 {
            title = value;
            have_title = true;
        } else if name == "--keep"
            && let Ok(keep) = value.parse::<i64>()
            && (-1..=86400).contains(&keep)
        {
            keep_seconds = keep;
            have_keep = true;
        }
        i += 2;
    }
    unsafe {
        let _ = LocalFree(Some(HLOCAL(argv as *mut c_void)));
    }
    if have_title && have_keep {
        Some(Options {
            title,
            keep_seconds,
        })
    } else {
        None
    }
}

fn main() -> ExitCode {
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
    }
    log::open();
    let Some(options) = parse_options() else {
        log!("started without a valid --title and --keep, so not starting");
        return ExitCode::from(2);
    };
    let security = UserOnlySecurity::new();
    let mutex_name = wide_null(&format!("Local\\{SHARE_WINDOW_INSTANCE_MUTEX_NAME}"));
    let instance = unsafe { CreateMutexW(security.attributes(), true, PCWSTR(mutex_name.as_ptr())) };
    let instance = match instance {
        Ok(h) if !h.0.is_null() => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                log!("another share window already runs");
                unsafe {
                    let _ = CloseHandle(h);
                }
                return ExitCode::SUCCESS;
            }
            h
        }
        _ => {
            log!("another share window already runs");
            return ExitCode::SUCCESS;
        }
    };
    opt_out_of_power_throttling();
    let co = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    log!("share window {} starting", REPLAYKIT_VERSION);
    let result = ShareApp::run(&options);
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
    unsafe {
        let _ = ReleaseMutex(instance);
        let _ = CloseHandle(instance);
    }
    log!("share window exited ({})", result);
    ExitCode::from(result as u8)
}
