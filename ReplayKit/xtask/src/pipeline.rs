// top-level dev/release build orchestration (1:1 port of build.bat menu + scripts/build.ps1)

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_DELETE_ON_CLOSE, MOVEFILE_REPLACE_EXISTING, MoveFileExW,
};
use windows::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
    GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, SetConsoleTitleW,
};
use windows::core::PCWSTR;

use crate::build_helper;
use crate::build_setup;
use crate::check_ffmpeg;
use crate::check_ui;
use crate::layout::{
    BuildLayout, assert_build_path, remove_work_dir, sha256_file_lower, to_wide_null,
};
use crate::pack_bundle;
use crate::plugins;
use crate::process_host;
use crate::share_window;
use crate::sync_shared;
use crate::sync_version;
use crate::update_games;
use crate::verify_obs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildKind {
    Dev,
    Release,
}

impl BuildKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Release => "release",
        }
    }

    pub fn installer_name(self) -> &'static str {
        match self {
            Self::Dev => "OBSReplayKit-dev.exe",
            Self::Release => "OBSReplayKit.exe",
        }
    }

    pub fn cargo_profile(self) -> &'static str {
        match self {
            Self::Dev => "release",
            Self::Release => "dist",
        }
    }
}

fn enable_vt_and_width() -> (bool, usize) {
    unsafe {
        let Ok(stdout) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return (false, 0);
        };
        let mut mode = Default::default();
        let vt = if GetConsoleMode(stdout, &mut mode).is_ok() {
            SetConsoleMode(stdout, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
        } else {
            false
        };
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        let cols = if GetConsoleScreenBufferInfo(stdout, &mut info).is_ok() {
            let w = (info.srWindow.Right - info.srWindow.Left + 1).max(0) as usize;
            if w > 0 { w } else { info.dwSize.X.max(0) as usize }
        } else {
            0
        };
        (vt, cols)
    }
}

fn set_console_title(title: &str) {
    let w = to_wide_null(title);
    unsafe {
        let _ = SetConsoleTitleW(PCWSTR(w.as_ptr()));
    }
}

// read a single console keypress without waiting for Enter; returns None if stdin is redirected
fn read_console_choice() -> Option<Result<BuildKind, String>> {
    unsafe {
        let stdin = GetStdHandle(STD_INPUT_HANDLE).ok()?;
        let mut mode = Default::default();
        GetConsoleMode(stdin, &mut mode).ok()?;
        loop {
            let mut rec = INPUT_RECORD::default();
            let mut read = 0u32;
            if ReadConsoleInputW(stdin, std::slice::from_mut(&mut rec), &mut read).is_err()
                || read == 0
            {
                return Some(Err("Could not read build choice.".to_string()));
            }
            if rec.EventType as u32 != KEY_EVENT {
                continue;
            }
            let key = rec.Event.KeyEvent;
            if !key.bKeyDown.as_bool() {
                continue;
            }
            let ch = key.uChar.UnicodeChar;
            match ch {
                0x31 => {
                    println!("1");
                    return Some(Ok(BuildKind::Dev));
                }
                0x32 => {
                    println!("2");
                    return Some(Ok(BuildKind::Release));
                }
                0x03 | 0x1b => {
                    println!();
                    return Some(Err("Build cancelled.".to_string()));
                }
                _ => continue,
            }
        }
    }
}

/// prompts for dev vs release with the centered figlet wordmark when launched interactively without --dev/--release
pub fn prompt_build_kind() -> Result<BuildKind, String> {
    const ART: &[&str] = &[
        r" ____  _____ ____  _        _ __   ___  _____ _____",
        r"|  _ \| ____|  _ \| |      / \\ \ / / |/ /_ _|_   _|",
        r"| |_) |  _| | |_) | |     / _ \\ V /| ' / | |  | |",
        r"|  _ <| |___|  __/| |___ / ___ \| | | . \ | |  | |",
        r"|_| \_\_____|_|   |_____/_/   \_\_| |_|\_\___| |_|",
    ];
    let (vt, cols) = enable_vt_and_width();
    let art_w = ART.iter().map(|l| l.len()).max().unwrap_or(0);
    let pad = if cols > art_w { (cols - art_w) / 2 } else { 0 };
    let indent = " ".repeat(pad);
    let (yellow, green, reset) = if vt {
        ("\x1b[33m", "\x1b[32m", "\x1b[0m")
    } else {
        ("", "", "")
    };

    println!();
    for line in ART {
        println!("{indent}{line}");
    }
    println!();
    println!("{yellow}  1  Development build  - fast, build\\OBSReplayKit-dev.exe{reset}");
    println!("{green}  2  Release build      - slow and optimized, build\\OBSReplayKit.exe{reset}");
    print!("Build which one? [1/2] ");
    let _ = io::stdout().flush();
    if let Some(choice) = read_console_choice() {
        return choice;
    }
    loop {
        let mut input = String::new();
        let n = io::stdin()
            .read_line(&mut input)
            .map_err(|e| format!("Could not read build choice: {e}"))?;
        if n == 0 {
            return Err("Build cancelled.".to_string());
        }
        match input.trim() {
            "1" => return Ok(BuildKind::Dev),
            "2" => return Ok(BuildKind::Release),
            _ => {
                print!("Build which one? [1/2] ");
                let _ = io::stdout().flush();
            }
        }
    }
}

fn move_replace(from: &Path, to: &Path) -> Result<(), String> {
    let from_w = to_wide_null(&from.to_string_lossy());
    let to_w = to_wide_null(&to.to_string_lossy());
    unsafe {
        MoveFileExW(
            PCWSTR(from_w.as_ptr()),
            PCWSTR(to_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .map_err(|e| {
            format!(
                "Could not replace {} with {}: {e}",
                to.display(),
                from.display()
            )
        })
    }
}

fn acquire_build_lock(lock_path: &Path) -> Result<fs::File, String> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        // delete automatically when the handle closes (normal exit, error, or crash)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
        .open(lock_path)
        .map_err(|e| format!("Could not lock the ReplayKit build directory: {e}"))
}

pub fn run(layout: &BuildLayout, kind: BuildKind) -> Result<(), String> {
    let _ = enable_vt_and_width();
    set_console_title(&format!("ReplayKit {} build", kind.as_str()));

    let publish_dir = layout.cache.join("setup/publish");
    let bundle = layout.cache.join("setup/assets.bundle.zip");
    let installer_name = kind.installer_name();
    let cargo_profile = kind.cargo_profile();
    let installer = layout.build_root.join(installer_name);
    let checksum = layout.build_root.join(format!("{installer_name}.sha256"));
    let lock_path = layout.build_root.join(".build.lock");

    for path in [
        &lock_path,
        &installer,
        &checksum,
        &bundle,
        &publish_dir,
        &layout.payload,
        &layout.cache.join("rust"),
        &layout.cache.join("setup/assets-bundle"),
        &layout.cache.join("setup/assets-zips"),
    ] {
        assert_build_path(path)?;
    }
    fs::create_dir_all(&layout.build_root)
        .map_err(|e| format!("Could not create {}: {e}", layout.build_root.display()))?;

    let _lock = acquire_build_lock(&lock_path)?;

    println!("Building the {} build ({installer_name})", kind.as_str());
    println!("[1/4] Syncing version...");
    sync_version::run(layout)?;
    sync_shared::run(layout)?;
    check_ui::run(layout)?;
    update_games::run_for_build(layout);

    println!("[2/4] Building helper...");
    build_helper::run(layout, cargo_profile)?;

    println!("[3/4] Building OBS plugin...");
    plugins::replaykit::run(layout, None, None, false)?;

    println!("[3b/4] Building win-capture-audio...");
    plugins::win_capture_audio::run(layout, None, None, false, false)?;

    println!("[3c/4] Building input-overlay...");
    plugins::input_overlay::run(layout, None, None)?;

    println!("[3e/4] Building the share window...");
    share_window::run(layout, cargo_profile, None)?;

    println!("[3d/4] Checking the plugins against every OBS version...");
    verify_obs::run(layout)?;

    println!("[4/4] Publishing installer...");
    println!("Building browser and helper process roles for every supported OBS version...");
    process_host::build(layout, None, None, None)?;
    process_host::verify_versions(layout, None, None)?;

    remove_work_dir(&layout.cache, &publish_dir)?;
    let publish_res = (|| -> Result<(), String> {
        pack_bundle::run(layout, Some(&bundle), matches!(kind, BuildKind::Release))?;
        let exe = publish_dir.join("OBSReplayKit.exe");
        build_setup::run(layout, cargo_profile, &bundle, &exe)?;
        if !exe.is_file() {
            return Err("Installer executable is missing.".to_string());
        }
        let size = fs::metadata(&exe)
            .map_err(|e| format!("Could not stat {}: {e}", exe.display()))?
            .len();
        if size < replaykit_shared::values::MIN_INSTALLER_EXE_BYTES {
            return Err("Installer is smaller than the required payload.".to_string());
        }
        for entry in fs::read_dir(&publish_dir)
            .map_err(|e| format!("Could not read {}: {e}", publish_dir.display()))?
        {
            let entry = entry.map_err(|e| format!("Could not read publish dir: {e}"))?;
            if entry.file_name() != "OBSReplayKit.exe" {
                return Err(
                    "Build produced unexpected companion files; refusing an incomplete single-file release."
                        .to_string(),
                );
            }
        }
        let bundle_size = fs::metadata(&bundle).map(|m| m.len()).unwrap_or(0);
        if !bundle.is_file() || bundle_size < 4 * 1024 * 1024 {
            return Err("Embedded asset bundle is missing.".to_string());
        }
        if kind == BuildKind::Release {
            let hash = sha256_file_lower(&exe)?;
            let checksum_file = publish_dir.join(format!("{installer_name}.sha256"));
            fs::write(&checksum_file, format!("{hash}  {installer_name}\n").as_bytes())
                .map_err(|e| format!("Could not write {}: {e}", checksum_file.display()))?;
            move_replace(&exe, &installer)?;
            move_replace(&checksum_file, &checksum)?;
            println!(
                "Built {} ({size} bytes) and {installer_name}.sha256.",
                installer.display()
            );
        } else {
            move_replace(&exe, &installer)?;
            if checksum.exists() {
                let _ = fs::remove_file(&checksum);
            }
            println!("Built {} ({size} bytes).", installer.display());
        }
        Ok(())
    })();

    let _ = remove_work_dir(&layout.cache, &publish_dir);
    publish_res?;

    // last, so the notice is the final thing on screen and only shows once everything built
    check_ffmpeg::run(layout);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_lock_is_exclusive_and_deleted_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "rk-xtask-lock-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join(".build.lock");

        let lock = acquire_build_lock(&lock_path).expect("acquire lock");
        assert!(lock_path.exists());
        assert!(
            acquire_build_lock(&lock_path).is_err(),
            "second concurrent lock must fail"
        );
        drop(lock);
        assert!(
            !lock_path.exists(),
            ".build.lock should be removed automatically when lock drops"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
