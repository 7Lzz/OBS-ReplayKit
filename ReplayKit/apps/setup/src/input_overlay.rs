// install the input-overlay plugin from its raw bundled files and extract its preset pack. downloads the vc++ redist on demand if missing
use crate::authenticode;
use crate::bundled_files;
use crate::config;
use crate::download;
use crate::obs;
use crate::obs_versions;
use crate::win32::{self, RegKeyGuard};
use replaykit_shared::values::{BUNDLE_INPUT_OVERLAY_ZIP_ROOT, BUNDLE_PRESETS_ZIP_ROOT};
use replaykit_shared::windows_env;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY};

const MOUSE_LAYOUT_REL: &str = "mouse/mouse-no-movement.json";
const MOUSE_LAYOUT_WIDTH: i64 = 285;
const MOUSE_LAYOUT_HEIGHT: i64 = 421;
const PLUGIN_ZIP_ROOT: &str = BUNDLE_INPUT_OVERLAY_ZIP_ROOT;
const BINARIES: &[&str] = &["input-overlay.dll", "SDL3.dll", "uiohook.dll"];
const CREATE_NO_WINDOW: u32 = 0x08000000;

// the install paths older setups used -- same locations the official inno setup installer used to write. obs before 34 still loads from them, so they are cleared once the plugin folder copy is in
fn legacy_dll() -> PathBuf {
    config::programfiles_obs_dir()
        .join("obs-plugins")
        .join("64bit")
        .join("input-overlay.dll")
}

fn legacy_sdl2() -> PathBuf {
    config::programfiles_obs_dir()
        .join("obs-plugins")
        .join("64bit")
        .join("SDL2.dll")
}

fn legacy_data() -> PathBuf {
    config::programfiles_obs_dir()
        .join("data")
        .join("obs-plugins")
        .join("input-overlay")
}

// the plugin folder under programdata, which every supported obs reads in the layout of its line
fn plugin_dir() -> PathBuf {
    config::programdata()
        .join("obs-studio")
        .join("plugins")
        .join("input-overlay")
}

// the plugin folder and the copy older setups put into the obs folder, which an uninstall takes away
pub fn installed_paths() -> Vec<PathBuf> {
    vec![legacy_dll(), legacy_sdl2(), legacy_data(), plugin_dir()]
}

// vc++ 2015-2022 (x64) redistributable -- prerequisite for input-overlay.dll. downloaded from microsoft only when missing.
fn vcpp_allowed_download_hosts() -> HashSet<String> {
    ["aka.ms", "download.visualstudio.microsoft.com"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

// check the hklm ...\visualstudio\14.0\vc\runtimes\x64\installed flag microsoft flips to 1 on a successful redist install.
fn is_vcpp_2015_2022_x64_installed() -> bool {
    let Some(h) = win32::reg_open_read(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64",
        KEY_WOW64_64KEY.0,
    ) else {
        return false;
    };
    let _g = RegKeyGuard(h);
    win32::reg_query_dword(h, "Installed") == Some(1)
}

fn download_vcpp_redist(log: &mut dyn FnMut(&str)) -> Option<PathBuf> {
    let tmpdir = std::env::temp_dir().join(format!(
        "obsreplaykit_vcredist_{}",
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(e) = fs::create_dir_all(&tmpdir) {
        log(&format!("VC++ redist download failed: {e}"));
        return None;
    }
    let target = tmpdir.join("vc_redist.x64.exe");
    let hosts = vcpp_allowed_download_hosts();
    match download::save(
        config::VCPP_REDIST_DOWNLOAD_URL,
        &target,
        config::VCPP_REDIST_DOWNLOAD_MAX_BYTES,
        Duration::from_secs(60),
        0,
        None,
        Some(&hosts),
    ) {
        Ok(()) => {
            let hex = windows_env::sha256_file_hex(&target).unwrap_or_default();
            let size = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
            let mb = (size / (1024 * 1024)).max(1);
            let prefix = &hex[..hex.len().min(12)];
            log(&format!(
                "downloaded VC++ redist from Microsoft ({mb} MB, sha256 {prefix}...)"
            ));
            Some(target)
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&tmpdir);
            log(&format!("VC++ redist download failed: {e}"));
            None
        }
    }
}

// download + run the vc++ redist if missing. without it the plugin dlls msvcp140/vcruntime140 imports fail and obs reports "plugin load error".
pub fn install_vcpp_redist(log: &mut dyn FnMut(&str)) -> bool {
    if is_vcpp_2015_2022_x64_installed() {
        log("VC++ 2015-2022 (x64) Redistributable already installed");
        return true;
    }

    log("VC++ redist missing; downloading latest x64 package from Microsoft...");
    let Some(redist) = download_vcpp_redist(log) else {
        return false;
    };
    let redist_dir = redist.parent().map(Path::to_path_buf);
    if !authenticode::is_microsoft_signed(&redist, Some(log)) {
        if let Some(dir) = redist_dir {
            let _ = fs::remove_dir_all(&dir);
        }
        return false;
    }

    log("installing VC++ 2015-2022 Redistributable (silent)...");

    let run_res = (|| -> Result<(i32, String), String> {
        let mut child = Command::new(&redist)
            .args(["/install", "/quiet", "/norestart"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_h = thread::spawn(move || {
            if let Some(mut s) = stdout_pipe {
                let mut sink = Vec::new();
                let _ = io::Read::read_to_end(&mut s, &mut sink);
            }
        });
        let err_h = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr_pipe {
                let _ = io::Read::read_to_end(&mut s, &mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let deadline = Instant::now() + Duration::from_secs(300);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("TIMEOUT".into());
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let _ = out_h.join();
        let stderr = err_h.join().unwrap_or_default();
        Ok((status.code().unwrap_or(-1), stderr))
    })();

    if let Some(dir) = redist_dir {
        let _ = fs::remove_dir_all(&dir);
    }

    let (exit_code, stderr) = match run_res {
        Ok(v) => v,
        Err(e) if e == "TIMEOUT" => {
            log("VC++ redist install timed out after 300s");
            return false;
        }
        Err(e) => {
            log(&format!("VC++ redist launch failed: {e}"));
            return false;
        }
    };

    // ms installer success codes: 0 installed, 1638 newer already installed, 3010 success-with-restart-requested (we passed /norestart so we treat it as ok).
    if exit_code == 0 || exit_code == 1638 || exit_code == 3010 {
        log(&format!("VC++ redist install completed (exit {exit_code})"));
        return true;
    }

    log(&format!("VC++ redist install FAILED (exit {exit_code})"));
    if !stderr.trim().is_empty()
        && let Some(first) = stderr.trim().lines().next()
    {
        log(&format!("stderr: {first}"));
    }
    false
}

// the dlls sit where the line of the installed obs loads a plugin from, the data always beside them in data\
fn bin_dir(modern: bool) -> PathBuf {
    if modern {
        plugin_dir()
    } else {
        plugin_dir().join("bin").join("64bit")
    }
}

fn is_binary(relative: &str) -> bool {
    !relative.contains('/')
}

fn is_data(relative: &str) -> bool {
    relative.starts_with("data/")
}

// install the bundled input-overlay where the installed obs line loads it from and verify obs can load its dlls.
pub fn install_input_overlay_plugin(log: &mut dyn FnMut(&str)) -> bool {
    if !install_vcpp_redist(log) {
        log("input-overlay prerequisite missing; skipping input-overlay install");
        return false;
    }

    let Ok(zip_path) = config::input_overlay_plugin_zip() else {
        return false;
    };
    if !zip_path.is_file() {
        log(&format!(
            "(no {} bundled, skipping)",
            zip_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
        return false;
    }

    let obs_dir = config::programfiles_obs_dir();
    if !obs::core_installed_at(obs_dir) {
        log(&format!(
            "OBS not installed at {} (no bin\\64bit\\obs64.exe) - install OBS first, then re-run",
            obs_dir.display()
        ));
        return false;
    }
    let Ok(Some(line)) = obs_versions::current_line() else {
        log("warn: the OBS version could not be read, so where OBS loads input-overlay from is unknown");
        return false;
    };
    let bin = bin_dir(line.modern_plugins);
    let pdir = plugin_dir();

    if bundled_files::is_current(&zip_path, &bin, PLUGIN_ZIP_ROOT, Some(&is_binary), None)
        && bundled_files::is_current(&zip_path, &pdir, PLUGIN_ZIP_ROOT, Some(&is_data), None)
    {
        log(&format!("already installed at {}", bin.join(BINARIES[0]).display()));
        return remove_stale_copies(line.modern_plugins, log);
    }

    log(&format!(
        "extracting {} -> {}",
        zip_path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        pdir.display()
    ));
    match bundled_files::install(
        &zip_path,
        &bin,
        Some(log),
        PLUGIN_ZIP_ROOT,
        Some(&is_binary),
        None,
    ) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            log(&format!("input-overlay extraction failed: {e}"));
            return false;
        }
    }
    match bundled_files::install(
        &zip_path,
        &pdir,
        Some(log),
        PLUGIN_ZIP_ROOT,
        Some(&is_data),
        None,
    ) {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            log(&format!("input-overlay extraction failed: {e}"));
            return false;
        }
    }

    for &name in BINARIES {
        if bin.join(name).is_file() {
            continue;
        }
        // every bundled dll is required; a partial install must be reported as failed.
        log(&format!(
            "warn: {name} missing at {} - plugin cannot be verified",
            bin.display()
        ));
        return false;
    }
    if !remove_stale_copies(line.modern_plugins, log) {
        return false;
    }

    log(&format!("installed -> {}", bin.join(BINARIES[0]).display()));
    log("    OBS will load it on next launch (Tools menu)");
    true
}

// the copy older setups put into the obs install folder, and the dlls of the other layout from before obs changed line: an older build next to a newer obs fails to load and shows as an error in its plugin manager, and two copies load as duplicates
fn remove_stale_copies(modern: bool, log: &mut dyn FnMut(&str)) -> bool {
    let pdir = plugin_dir();
    let mut stale = vec![
        legacy_dll(),
        legacy_sdl2(),
        legacy_data(),
        pdir.join("data").join("overlay_render"),
    ];
    if modern {
        stale.push(pdir.join("bin"));
    } else {
        for &name in BINARIES {
            stale.push(pdir.join(name));
        }
    }
    let mut ok = true;
    for path in stale {
        let res = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else if path.is_file() {
            fs::remove_file(&path)
        } else {
            continue;
        };
        match res {
            Ok(()) => log(&format!("removed an old input-overlay copy: {}", path.display())),
            Err(e) => {
                log(&format!("warn: could not remove {}: {e}", path.display()));
                ok = false;
            }
        }
    }
    ok
}

fn preset_bytes(relative: &str, bytes: Vec<u8>) -> Vec<u8> {
    if relative != MOUSE_LAYOUT_REL {
        return bytes;
    }
    let text = String::from_utf8_lossy(&bytes);
    let Ok(mut val) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return bytes;
    };
    if let Some(obj) = val.as_object_mut() {
        obj.insert("default_width".into(), Value::from(MOUSE_LAYOUT_WIDTH));
        obj.insert("default_height".into(), Value::from(MOUSE_LAYOUT_HEIGHT));
    }
    serde_json::to_string_pretty(&val)
        .map(|s| s.into_bytes())
        .unwrap_or(bytes)
}

pub fn install_input_overlay_presets(log: &mut dyn FnMut(&str)) -> bool {
    let Ok(zip_path) = config::input_overlay_zip() else {
        log("warn: the bundled input-overlay presets are missing.");
        return false;
    };
    if !zip_path.is_file() {
        log("warn: the bundled input-overlay presets are missing.");
        return false;
    }
    let target = config::input_overlay_target();
    if bundled_files::is_current(
        &zip_path,
        target,
        BUNDLE_PRESETS_ZIP_ROOT,
        None,
        Some(&preset_bytes),
    ) {
        return true;
    }
    match bundled_files::install(
        &zip_path,
        target,
        Some(log),
        BUNDLE_PRESETS_ZIP_ROOT,
        None,
        Some(&preset_bytes),
    ) {
        Ok(ok) => ok,
        Err(e) => {
            log(&format!("warn: input-overlay preset repair failed: {e}"));
            false
        }
    }
}
