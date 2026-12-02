// visual studio build tools discovery, vcvars64 environment capture, and subprocess runners

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub const VS_NINJA: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe";
pub const VS_VCVARS: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat";
const VS_INSTALLER_DIR: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer";

static VS_ENV_CACHE: OnceLock<Vec<(String, String)>> = OnceLock::new();

pub fn find_vs_build_tools() -> Result<PathBuf, String> {
    for year in ["2022", "2019"] {
        let root = PathBuf::from(format!(
            r"C:\Program Files (x86)\Microsoft Visual Studio\{year}\BuildTools\VC\Tools\MSVC"
        ));
        if !root.is_dir() {
            continue;
        }
        let mut versions: Vec<PathBuf> = fs::read_dir(&root)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Ok(latest.join(r"bin\Hostx64\x64"));
        }
    }
    Err("No VS2022/2019 BuildTools MSVC toolset found. Install 'Desktop development with C++' first."
        .to_string())
}

/// captures vcvars64.bat once per xtask invocation; puts the installer tools dir on PATH first so vcvars64's internal vswhere.exe call succeeds silently, and prepends Ninja's directory
pub fn vs_build_env() -> Result<&'static [(String, String)], String> {
    if let Some(env) = VS_ENV_CACHE.get() {
        return Ok(env.as_slice());
    }
    if !Path::new(VS_VCVARS).is_file() {
        return Err(format!("build tool not found: {VS_VCVARS}"));
    }
    let current_path = std::env::var("PATH").unwrap_or_default();
    let bootstrap_path = format!("{VS_INSTALLER_DIR};{current_path}");
    let out = Command::new("cmd")
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"\"{VS_VCVARS}\" >nul && set\""))
        .env("PATH", bootstrap_path)
        .output()
        .map_err(|e| format!("Could not run vcvars64.bat: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "vcvars64.bat failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let ninja_dir = Path::new(VS_NINJA)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut vars: Vec<(String, String)> = Vec::new();
    let mut saw_path = false;
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if let Some((k, v)) = line.split_once('=') {
            if k.is_empty() {
                continue;
            }
            if k.eq_ignore_ascii_case("PATH") && !ninja_dir.is_empty() {
                saw_path = true;
                vars.push((k.to_string(), format!("{ninja_dir};{v}")));
            } else {
                vars.push((k.to_string(), v.to_string()));
            }
        }
    }
    if !saw_path && !ninja_dir.is_empty() {
        vars.push(("PATH".to_string(), ninja_dir));
    }
    let _ = VS_ENV_CACHE.set(vars);
    Ok(VS_ENV_CACHE.get().unwrap().as_slice())
}

pub fn apply_vs_env(cmd: &mut Command) -> Result<(), String> {
    let vars = vs_build_env()?;
    cmd.env_clear();
    for (k, v) in vars {
        cmd.env(k, v);
    }
    Ok(())
}

pub fn run_streaming(cmd: &mut Command, fail_msg: &str) -> Result<(), String> {
    let status = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("{fail_msg} ({e})"))?;
    if !status.success() {
        return Err(fail_msg.to_string());
    }
    Ok(())
}

pub fn run_capture_stdout(cmd: &mut Command, fail_msg: &str) -> Result<String, String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{fail_msg} ({e})"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stderr = stderr.trim();
        if stderr.is_empty() {
            return Err(fail_msg.to_string());
        }
        return Err(format!("{fail_msg}: {stderr}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
