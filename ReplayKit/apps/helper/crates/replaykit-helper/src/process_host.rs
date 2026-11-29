// tracks whether replaykit_helper.dll was loaded by the OBS role host (replaykit-host\obs64.exe) or by the standalone OBSReplayKit.exe stub
use crate::process_args;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::PCWSTR;

static HOSTED: AtomicBool = AtomicBool::new(false);

pub fn hosted() -> bool {
    HOSTED.load(Ordering::Relaxed)
}

pub fn set_hosted(val: bool) {
    HOSTED.store(val, Ordering::Relaxed);
}

// directory containing replaykit_helper.dll itself (works both when hosted inside obs64.exe and when run via OBSReplayKit.exe)
pub fn module_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let mut hmod = HMODULE::default();
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(module_dir as *const () as *const u16),
                &mut hmod,
            )
        };
        if ok.is_err() || hmod.is_invalid() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let len = unsafe { GetModuleFileNameW(Some(hmod), &mut buf) } as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        buf.truncate(len);
        PathBuf::from(OsString::from_wide(&buf)).parent().map(PathBuf::from)
    })
    .clone()
}

pub fn helper_executable() -> PathBuf {
    if let Some(dir) = module_dir() {
        let exe = dir.join("OBSReplayKit.exe");
        if exe.is_file() {
            return exe;
        }
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("OBSReplayKit.exe"))
}

pub fn grouped() -> bool {
    let mut in_job = windows::core::BOOL(0);
    unsafe { IsProcessInJob(GetCurrentProcess(), None, &mut in_job).is_ok() && in_job.as_bool() }
}

pub fn command_line(arguments: &[&str]) -> String {
    let host_exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| helper_executable().to_string_lossy().into_owned());
    let mut args: Vec<&str> = Vec::with_capacity(arguments.len() + 1);
    if hosted() {
        args.push("--replaykit-helper");
    }
    args.extend_from_slice(arguments);
    format!("{} {}", process_args::quote(&host_exe), process_args::join(&args))
}
