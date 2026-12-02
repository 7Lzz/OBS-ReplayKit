// the share window (ReplayKitShare.exe) keeps running while obs and replaykit update, so discord keeps streaming its window, unless the update changes the window itself: then it is ended for the copy and the helper opens the new one once obs is back. uninstall and the share preview audio removal end it
use crate::config;
use crate::installer;
use crate::win32;
use replaykit_shared::values::{
    REPLAYKIT_FOLDER_NAME, SHARE_WINDOW_EXE_NAME, SHARE_WINDOW_FOLDER, SHARE_WINDOW_PIPE_NAME,
};
use replaykit_shared::windows_env;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::core::PCWSTR;

pub fn folder_rel() -> String {
    format!("{REPLAYKIT_FOLDER_NAME}\\{SHARE_WINDOW_FOLDER}")
}

fn folder() -> PathBuf {
    config::replaykit_config().join(SHARE_WINDOW_FOLDER)
}

fn target() -> PathBuf {
    folder().join(SHARE_WINDOW_EXE_NAME)
}

// the files of the share window folder in the bundle, which the plain file copy of setup and update leave to install
pub fn is_share_window_file(rel: &str) -> bool {
    let prefix = format!("{}\\", folder_rel());
    let norm = rel.replace('/', "\\");
    norm.len() >= prefix.len() && norm[..prefix.len()].eq_ignore_ascii_case(&prefix)
}

// true once the bundled exe is the installed one
pub fn install(log: &mut dyn FnMut(&str)) -> bool {
    let Ok(obs_assets) = config::obs_assets_dir() else {
        return false;
    };
    let source = obs_assets.join(folder_rel()).join(SHARE_WINDOW_EXE_NAME);
    if !source.is_file() {
        log(&format!("warn: the bundle has no share window at {}", source.display()));
        return false;
    }
    let _ = fs::create_dir_all(folder());
    let Ok(hash) = windows_env::sha256_file_hex(&source) else {
        return false;
    };
    let tgt = target();
    if tgt.is_file()
        && windows_env::sha256_file_hex(&tgt)
            .map(|h| h.eq_ignore_ascii_case(&hash))
            .unwrap_or(false)
    {
        log("share window unchanged");
        return true;
    }
    // a running window holds its exe, so a changed one is ended first and the old exe stays when it does not close
    if !stop(log) {
        log("warn: the share window was not updated becuase the running one did not close");
        return false;
    }
    let incoming = PathBuf::from(format!(
        "{}.{}.tmp",
        tgt.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = (|| -> std::io::Result<()> {
        fs::copy(&source, &incoming)?;
        if !windows_env::sha256_file_hex(&incoming)?.eq_ignore_ascii_case(&hash) {
            return Err(std::io::Error::other(
                "the copied share window does not match the bundle",
            ));
        }
        installer::write_with_retry(|| win32::move_file_replace(&incoming, &tgt))?;
        if !windows_env::sha256_file_hex(&tgt)?.eq_ignore_ascii_case(&hash) {
            return Err(std::io::Error::other(
                "the installed share window does not match the bundle",
            ));
        }
        Ok(())
    })();
    if incoming.exists() {
        let _ = fs::remove_file(&incoming);
    }
    match res {
        Ok(()) => {
            log(&format!(
                "-> {}/{SHARE_WINDOW_EXE_NAME}",
                folder_rel().replace('\\', "/")
            ));
            true
        }
        Err(e) => {
            log(&format!("warn: the share window was not installed: {e}"));
            false
        }
    }
}

// asks the window to quit over its pipe, then ends whatever share window still runs from its folder; true once none runs
pub fn stop(log: &mut dyn FnMut(&str)) -> bool {
    let pipe_path = format!(r"\\.\pipe\{SHARE_WINDOW_PIPE_NAME}");
    let wpipe = win32::wide(&pipe_path);
    if unsafe { WaitNamedPipeW(PCWSTR(wpipe.as_ptr()), 500) }.as_bool()
        && let Ok(mut pipe) = OpenOptions::new().read(true).write(true).open(&pipe_path)
    {
        let _ = pipe.write_all(b"QUIT\n");
        let _ = pipe.flush();
        let mut line = String::new();
        let mut reader = BufReader::new(pipe);
        let _ = reader.read_line(&mut line);
    }

    let mut stopped = true;
    let dir = folder();
    let stem = Path::new(SHARE_WINDOW_EXE_NAME)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("ReplayKitShare");
    for entry in win32::list_processes_by_names(&[stem]) {
        let Some(ref img) = entry.image_path else {
            continue;
        };
        if !win32::starts_with_dir(img, &dir) {
            continue;
        }
        let Ok(handle) = (unsafe {
            OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, entry.pid)
        }) else {
            continue;
        };
        if unsafe { WaitForSingleObject(handle, 3000) }.0 != 0 {
            log(&format!("ending share window pid {}", entry.pid));
            if let Err(e) = unsafe { TerminateProcess(handle, 1) } {
                log(&format!(
                    "warn: share window stop failed for pid {}: {e}",
                    entry.pid
                ));
                stopped = false;
            } else if unsafe { WaitForSingleObject(handle, 3000) }.0 != 0 {
                stopped = false;
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
    stopped
}
