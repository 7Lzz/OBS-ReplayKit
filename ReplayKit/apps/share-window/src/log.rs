// the log of the share window, in the replaykit logs folder under %TEMP%, where the helper reads it for the sdk
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use replaykit_shared::values::{
    TEMP_LAYOUT_FOLDER, TEMP_LAYOUT_LOGS_FOLDER, TEMP_LAYOUT_SHARE_WINDOW_LOG_FILE,
};
use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::Storage::FileSystem::{
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetTempPathW, MOVEFILE_REPLACE_EXISTING,
    MoveFileExW,
};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringA;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::{PCSTR, PCWSTR};

const MAX_BYTES: u64 = 1024 * 1024;

struct Logger {
    path: PathBuf,
    file: Option<File>,
}

fn state() -> &'static Mutex<Logger> {
    static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();
    LOGGER.get_or_init(|| {
        Mutex::new(Logger {
            path: PathBuf::new(),
            file: None,
        })
    })
}

fn open_shared_append(path: &PathBuf) -> Option<File> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(path)
        .ok()?;
    let _ = file.seek(SeekFrom::End(0));
    Some(file)
}

pub fn open() {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut buf = [0u16; MAX_PATH as usize + 1];
    let len = unsafe { GetTempPathW(Some(&mut buf)) } as usize;
    if len == 0 || len > MAX_PATH as usize {
        return;
    }
    let temp = String::from_utf16_lossy(&buf[..len]);
    let dir = PathBuf::from(temp)
        .join(TEMP_LAYOUT_FOLDER)
        .join(TEMP_LAYOUT_LOGS_FOLDER);
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(TEMP_LAYOUT_SHARE_WINDOW_LOG_FILE);
    guard.file = open_shared_append(&path);
    guard.path = path;
}

pub fn write_line(message: &str) {
    let now = unsafe { GetLocalTime() };
    let pid = unsafe { GetCurrentProcessId() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{}] {}\n",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds, pid,
        message
    );
    let mut cstr = Vec::with_capacity(line.len() + 1);
    cstr.extend_from_slice(line.as_bytes());
    cstr.push(0);
    unsafe { OutputDebugStringA(PCSTR(cstr.as_ptr())) };

    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = guard.file.as_mut() else {
        return;
    };
    let _ = file.write_all(line.as_bytes());
    let _ = file.flush();
    // one older copy is kept, so a long running window never grows the log past two megabytes
    if file.stream_position().unwrap_or(0) >= MAX_BYTES {
        guard.file = None;
        let old = PathBuf::from(format!("{}.1", guard.path.display()));
        let from_w = crate::wide_null(&guard.path.to_string_lossy());
        let to_w = crate::wide_null(&old.to_string_lossy());
        unsafe {
            let _ = MoveFileExW(
                PCWSTR(from_w.as_ptr()),
                PCWSTR(to_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            );
        }
        guard.file = open_shared_append(&guard.path);
    }
}

macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write_line(&format!($($arg)*))
    };
}

pub(crate) use log;
