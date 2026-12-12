// visual studio build tools discovery, vcvars64 environment capture, and subprocess runners

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const VS_INSTALLER_DIR: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer";

static VS_ENV_CACHE: OnceLock<Vec<(String, String)>> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct VsInstallation {
    pub root: PathBuf,
    pub major: u32,
}

fn find_vs_installations() -> Vec<VsInstallation> {
    let mut found = Vec::new();
    let vswhere = Path::new(VS_INSTALLER_DIR).join("vswhere.exe");
    if vswhere.is_file()
        && let Ok(out) = Command::new(&vswhere)
            .args([
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                "installationPath",
                "-sort",
            ])
            .output()
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let p = PathBuf::from(line.trim());
            if p.is_dir() {
                let major = vs_major_from_path(&p);
                found.push(VsInstallation { root: p, major });
            }
        }
    }
    for base in [
        r"C:\Program Files\Microsoft Visual Studio",
        r"C:\Program Files (x86)\Microsoft Visual Studio",
    ] {
        for (year, major) in [("18", 18), ("2026", 18), ("2022", 17), ("2019", 16)] {
            for edition in ["BuildTools", "Community", "Professional", "Enterprise"] {
                let p = PathBuf::from(format!(r"{base}\{year}\{edition}"));
                let p_str = p.to_string_lossy();
                if p.is_dir()
                    && !found
                        .iter()
                        .any(|x| x.root.to_string_lossy().eq_ignore_ascii_case(&p_str))
                {
                    found.push(VsInstallation { root: p, major });
                }
            }
        }
    }
    found
}

fn vs_major_from_path(root: &Path) -> u32 {
    let s = root.to_string_lossy();
    if s.contains("\\18\\") || s.contains("\\2026\\") {
        18
    } else if s.contains("\\2022\\") {
        17
    } else if s.contains("\\2019\\") {
        16
    } else {
        17
    }
}

pub fn detect_cmake_vs_generator() -> Result<&'static str, String> {
    let installs = find_vs_installations();
    if let Some(first) = installs.first() {
        return Ok(match first.major {
            18 => "Visual Studio 18 2026",
            17 => "Visual Studio 17 2022",
            16 => "Visual Studio 16 2019",
            _ => "Visual Studio 17 2022",
        });
    }
    Err("No Visual Studio C++ installation found via vswhere.exe or standard paths.".to_string())
}

pub fn find_vs_build_tools() -> Result<PathBuf, String> {
    for inst in find_vs_installations() {
        let root = inst.root.join(r"VC\Tools\MSVC");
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
            let bin = latest.join(r"bin\Hostx64\x64");
            if bin.is_dir() {
                return Ok(bin);
            }
        }
    }
    Err("No Visual Studio BuildTools MSVC toolset found. Install 'Desktop development with C++' first."
        .to_string())
}

pub fn find_vs_vcvars() -> Result<PathBuf, String> {
    find_vs_installations()
        .into_iter()
        .map(|i| i.root.join(r"VC\Auxiliary\Build\vcvars64.bat"))
        .find(|p| p.is_file())
        .ok_or_else(|| "No Visual Studio vcvars64.bat found.".to_string())
}

pub fn find_vs_ninja() -> Result<PathBuf, String> {
    if let Some(p) = find_vs_installations()
        .into_iter()
        .map(|i| {
            i.root
                .join(r"Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe")
        })
        .find(|p| p.is_file())
    {
        return Ok(p);
    }
    if let Ok(out) = Command::new("where").arg("ninja.exe").output()
        && out.status.success()
        && let Some(p) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
    {
        return Ok(p);
    }
    Err("No ninja.exe found in Visual Studio or PATH.".to_string())
}

/// captures vcvars64.bat once per xtask invocation; discovers VS dynamically via vswhere.exe and prepends Ninja's directory
pub fn vs_build_env() -> Result<&'static [(String, String)], String> {
    if let Some(env) = VS_ENV_CACHE.get() {
        return Ok(env.as_slice());
    }
    let vcvars = find_vs_vcvars()?;
    let ninja = find_vs_ninja().ok();

    let current_path = std::env::var("PATH").unwrap_or_default();
    let bootstrap_path = format!("{VS_INSTALLER_DIR};{current_path}");
    let vcvars_str = vcvars.to_string_lossy();
    let out = Command::new("cmd")
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"\"{vcvars_str}\" >nul && set\""))
        .env("PATH", bootstrap_path)
        .output()
        .map_err(|e| format!("Could not run vcvars64.bat: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "vcvars64.bat failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let ninja_dir = ninja
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| p.is_dir())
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
