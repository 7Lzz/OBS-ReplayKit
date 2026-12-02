// fetch the official OBS Studio installer of the newest version obs-versions.json supports, check its hash and signature and run it silently. called when OBS is missing or older than that version -- the setup exe is already elevated (app.manifest), so the nsis installer needs no extra prompt. nothing is bundled; there is no offline path.
use crate::authenticode;
use crate::config;
use crate::download;
use crate::error::SetupError;
use crate::installer_window::InstallProgress;
use crate::obs;
use crate::obs_versions;
use crate::setup_locale;
use crate::win32;
use chrono::Local;
use replaykit_shared::windows_env;
use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::core::PCWSTR;

// obss windows installer is ~150 mb; the cap only exists so a hijacked url cannot fill the disk.
const MAX_INSTALLER_BYTES: i64 = 500 * 1024 * 1024;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

// files OBSs installer must overwrite that get loaded (and locked) by other processes -- the virtual-camera DirectShow filter is loaded by chrome / Medal / Discord / the Camera app the moment they enumerate cameras.
const LOCK_PRONE_REL_PATHS: &[&str] = &[
    r"data\obs-plugins\win-dshow\obs-virtualcam-module64.dll",
    r"data\obs-plugins\win-dshow\obs-virtualcam-module32.dll",
];

// the update flow has only a log, and the obs download is the one step that reports more than lines
struct LogProgress<'a> {
    log: &'a mut dyn FnMut(&str),
    total_steps: usize,
    issues: Vec<String>,
}

impl<'a> InstallProgress for LogProgress<'a> {
    fn set_total_steps(&mut self, n: usize) {
        self.total_steps = n;
    }
    fn issues(&self) -> &[String] {
        &self.issues
    }
    fn render(&mut self, _completed: usize, _title: &setup_locale::Text, _detail: &setup_locale::Text, _state: &str) {}
    fn log_line(&mut self, message: &str) {
        (self.log)(message);
    }
    fn add_issue(&mut self, message: &setup_locale::Text) {
        (self.log)(&format!("warn: {}", message.english));
    }
    fn sub_progress(&mut self, _fraction: f64, _detail: &str) {}
}

pub fn ensure_obs_version_log(log: &mut dyn FnMut(&str)) -> Result<bool, SetupError> {
    let mut progress = LogProgress {
        log,
        total_steps: 0,
        issues: Vec::new(),
    };
    ensure_obs_version(&mut progress, false)
}

// replaykit supports one obs version, the tested version of the newest line: obs is installed when it is missing, updated when it is older, and put back on that version when it is a newer release of the same major (its settings carry over within a major). a newer major is left alone and reported, since going back across majors can break the settings of obs; steam keeps its own copy, so that one is never touched. callers check obs_versions::is_installed_supported afterwards
pub fn ensure_obs_version(
    progress: &mut dyn InstallProgress,
    force_close: bool,
) -> Result<bool, SetupError> {
    let target = obs_versions::install_line()?.tested;
    let exe = obs::find_obs_exe();
    let installed = exe.as_ref().and_then(|_| obs_versions::installed_version());
    if installed == Some(target) {
        progress.log_line(&format!("OBS {target} is installed"));
        return Ok(true);
    }
    if let Some(unreachable) = unreachable_obs()? {
        progress.log_line(&format!("warn: {unreachable}"));
        return Ok(false);
    }
    if exe.is_some() {
        let verb = if installed.is_some_and(|v| v > target) {
            "moving OBS "
        } else {
            "updating OBS "
        };
        let ver_text = installed
            .map(|v| v.to_string())
            .unwrap_or_else(|| "(unknown version)".into());
        progress.log_line(&format!(
            "{verb}{ver_text} to {target}, the version this ReplayKit supports"
        ));
        let mut log_fn = |msg: &str| progress.log_line(msg);
        obs::close_obs(Some(&mut log_fn), force_close)?;
    }
    if !ensure_obs_installed(progress) {
        return Ok(false);
    }
    let after = obs_versions::installed_version();
    if after == Some(target) {
        return Ok(true);
    }
    let after_text = after.map(|v| v.to_string()).unwrap_or_else(|| "(none)".into());
    progress.log_line(&format!(
        "warn: OBS {target} was installed but OBS reports version {after_text}"
    ));
    Ok(false)
}

// why the installed obs can never be put on the supported version by this installer, in the language of the setup, or None: steam decides the version of its own copy, and going back across majors can break the settings of obs
pub fn unreachable_obs() -> Result<Option<String>, SetupError> {
    let target = obs_versions::install_line()?.tested;
    let Some(exe) = obs::find_obs_exe() else {
        return Ok(None);
    };
    let installed = obs_versions::installed_version();
    if installed == Some(target) {
        return Ok(None);
    }
    if exe.to_string_lossy().to_ascii_lowercase().contains(r"\steamapps\") {
        let inst_s = installed.map(|v| v.to_string()).unwrap_or_else(|| "?".into());
        let tgt_s = target.to_string();
        return Ok(Some(setup_locale::message(
            "setup.theSteamCopyOfObsIsVersion",
            &[("installed", inst_s.as_str()), ("target", tgt_s.as_str())],
        )));
    }
    if let Some(inst) = installed
        && inst.major > target.major
    {
        let inst_s = inst.to_string();
        let tgt_s = target.to_string();
        return Ok(Some(setup_locale::message(
            "setup.obsIsNewerThanTheVersionReplaykitSupports",
            &[("installed", inst_s.as_str()), ("target", tgt_s.as_str())],
        )));
    }
    Ok(None)
}

pub fn ensure_obs_installed(progress: &mut dyn InstallProgress) -> bool {
    let mut work_dir: Option<PathBuf> = None;
    let res: Result<bool, SetupError> = (|| {
        let dl = &obs_versions::install_line()?.installer;
        let asset_name = dl.url.rsplit('/').next().unwrap_or("OBS-Studio-Installer.exe");
        progress.log_line(&format!("OBS installer: {asset_name}"));

        let dir = win32::create_temp_subdirectory("ReplayKit-obs-setup-")?;
        work_dir = Some(dir.clone());
        let installer = dir.join(asset_name);
        if !download_installer(&dl.url, &installer, progress)? {
            return Ok(false);
        }

        let actual = windows_env::sha256_file_hex(&installer)?.to_ascii_lowercase();
        if actual != dl.sha256 {
            progress.log_line(&format!(
                "The downloaded OBS installer is not the one ReplayKit expects (sha256 {actual}). Try again later, or install OBS yourself from obsproject.com."
            ));
            return Ok(false);
        }

        let signed = authenticode::is_obs_signed(&installer, |msg| progress.log_line(msg));
        if !signed {
            progress.log_line("The downloaded OBS installer is not validly signed by OBS Project. Install OBS yourself from obsproject.com, then re-run this installer.");
            return Ok(false);
        }

        progress.sub_progress(1.0, &setup_locale::message("setup.installingObsStudio", &[]));
        progress.log_line("running the OBS installer silently...");
        // OBSs /S installer aborts (exit 6, ~1s) when it cannot overwrite a loaded file -- almost always the virtual-camera filter that a browser / capture app holds locked. move any locked file aside first.
        prepare_obs_install_dir(config::programfiles_obs_dir(), |msg| progress.log_line(msg));
        if !run_silent_installer(&installer, |msg| progress.log_line(msg)) {
            return Ok(false);
        }

        let mut found = obs::find_obs_exe();
        if found.is_none()
            && prepare_obs_install_dir(config::programfiles_obs_dir(), |msg| progress.log_line(msg)) > 0
        {
            progress.log_line("retrying the OBS installer after moving locked files aside...");
            if run_silent_installer(&installer, |msg| progress.log_line(msg)) {
                found = obs::find_obs_exe();
            }
        }
        let Some(found_path) = found else {
            progress.log_line("OBS Studio's installer did not complete -- if it reported a file in use, close OBS / your browser / any screen-capture app (or reboot) and run this installer again.");
            return Ok(false);
        };
        progress.log_line(&format!("OBS installed: {}", found_path.display()));
        Ok(true)
    })();

    if let Some(dir) = work_dir {
        let _ = fs::remove_dir_all(dir);
    }
    match res {
        Ok(v) => v,
        Err(e) => {
            progress.log_line(&format!(
                "Could not download OBS: {}. Install OBS yourself from obsproject.com, then re-run this installer.",
                e.english()
            ));
            false
        }
    }
}

fn download_installer(
    url: &str,
    dst: &Path,
    progress: &mut dyn InstallProgress,
) -> Result<bool, SetupError> {
    let mut last_tick = Instant::now() - Duration::from_secs(1);
    let mut on_progress = |done: i64, total: i64| {
        let now = Instant::now();
        if now.duration_since(last_tick) < Duration::from_millis(250) {
            return;
        }
        last_tick = now;
        let frac = if total > 0 {
            (done as f64 / total as f64).min(0.99)
        } else {
            0.0
        };
        let mb = if total > 0 {
            format!("{} / {} MB", done / (1024 * 1024), total / (1024 * 1024))
        } else {
            format!("{} MB", done / (1024 * 1024))
        };
        progress.sub_progress(
            frac,
            &setup_locale::message("setup.downloadingObsStudioSize", &[("size", mb.as_str())]),
        );
    };
    download::save(
        url,
        dst,
        MAX_INSTALLER_BYTES,
        Duration::from_secs(15 * 60),
        0,
        Some(&mut on_progress),
        None,
    )?;
    let done = fs::metadata(dst).map(|m| m.len()).unwrap_or(0);
    progress.sub_progress(1.0, &setup_locale::message("setup.downloadedObsStudio", &[]));
    progress.log_line(&format!("OBS installer downloaded ({done} bytes)"));
    Ok(true)
}

// rename every currently-locked file in an existing OBS dir aside (a loaded image can be renamed within its folder) so the installer can lay down a fresh copy, and queue the stale one for delete-on-reboot. returns the count.
fn prepare_obs_install_dir(obs_dir: &Path, mut log: impl FnMut(&str)) -> usize {
    if obs_dir.as_os_str().is_empty() || !obs_dir.is_dir() {
        return 0;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for rel in LOCK_PRONE_REL_PATHS {
        let p = obs_dir.join(rel);
        if p.is_file() {
            candidates.push(p);
        }
    }
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.is_file() && !out.iter().any(|existing| win32::eq_path(existing, &p)) {
                out.push(p);
            }
        }
    }
    walk(obs_dir, &mut candidates);

    let mut moved = 0usize;
    for path in candidates {
        if !is_file_locked(&path) {
            continue;
        }
        let stamp = Local::now().format("%H%M%S%3f");
        let aside = PathBuf::from(format!("{}.rk-old-{stamp}", path.display()));
        match fs::rename(&path, &aside) {
            Ok(()) => {
                let waside = win32::wide_path(&aside);
                unsafe {
                    let _ = MoveFileExW(PCWSTR(waside.as_ptr()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
                }
                moved += 1;
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                log(&format!(
                    "moved a locked file aside so the OBS installer can replace it: {name}"
                ));
            }
            Err(e) => {
                log(&format!(
                    "warn: the OBS installer may fail -- could not move locked file {}: {e}",
                    path.display()
                ));
            }
        }
    }
    if moved > 0 {
        log(&format!(
            "{moved} locked file(s) moved aside; they clear on the next reboot"
        ));
    }
    moved
}

fn is_file_locked(path: &Path) -> bool {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)
        .is_err()
}

fn run_silent_installer(installer: &Path, mut log: impl FnMut(&str)) -> bool {
    let mut cmd = Command::new(installer);
    cmd.arg("/S")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = installer.parent() {
        cmd.current_dir(dir);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(&format!("Could not start the OBS installer: {e}"));
            return false;
        }
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // nsis returns 0 on success. a non-zero code is logged but not treated as fatal on its own -- the caller re-checks for obs64.exe, which is the real signal. exit 6 in ~1s = a file OBS had to overwrite was in use.
                let code = status.code().unwrap_or(-1);
                if code != 0 {
                    log(&format!(
                        "warn: OBS installer exited with code {code} (a nonzero code usually means a file was in use)"
                    ));
                }
                return true;
            }
            Ok(None) => {
                if start.elapsed() >= INSTALL_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    log("OBS installer did not finish within 10 minutes");
                    return false;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                log(&format!("Could not wait for the OBS installer: {e}"));
                return false;
            }
        }
    }
}
