// the headless modes of the release installer: --update, --cleanup, --uninstall and the discord screenshare install/removal
use crate::apply::{self, InstallProgress};
use crate::cleanup;
use crate::config;
use crate::config_backups;
use crate::detached_spawn;
use crate::error::SetupError;
use crate::installer;
use crate::obs;
use crate::obs_downloader;
use crate::obs_versions;
use crate::page_progress::PageProgress;
use crate::prefs;
use crate::runtime_transaction::RuntimeTransaction;
use crate::setup_instance;
use crate::setup_locale::{self, Text};
use crate::share_window_install;
use crate::startup;
use crate::uninstall_window::UninstallWindow;
use crate::vb_cable;
use crate::version_info;
use crate::webview2_runtime;
use crate::win32;
use chrono::{Local, Utc};
use replaykit_shared::values::{
    OBS_EXIT_SETUP_GATE_WAIT_MS, REPLAYKIT_REPO_LATEST_RELEASE_PAGE, STATE_LAYOUT_UPDATE_PENDING_FILE,
    TEMP_LAYOUT_UPDATE_RESULT_FILE,
};
use replaykit_shared::windows_env;
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};

const RELEASE_PAGE: &str = REPLAYKIT_REPO_LATEST_RELEASE_PAGE;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x80000000;

fn log_file() -> PathBuf {
    let dir = windows_env::temp_logs();
    let _ = fs::create_dir_all(&dir);
    dir.join("OBSReplayKitUpdate.log")
}

// the helper serves this back over /update/install-result so the update popup can say what actually happened. it lives beside the helper logs, not in the update folder this exe runs from, which the helper clears once the update is over (ClearStaleUpdateFolders).
fn result_file(attempt_id: Option<&str>) -> Result<PathBuf, String> {
    let fname = windows_env::update_file(TEMP_LAYOUT_UPDATE_RESULT_FILE, attempt_id.unwrap_or(""))?;
    Ok(windows_env::temp_logs().join(fname))
}

fn write_progress(path: &Path, step: &Value) {
    if step.get("type").and_then(Value::as_str) != Some("step") {
        return;
    }
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        path.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create_new(&temporary)?;
        let raw = serde_json::to_string(step).unwrap_or_default();
        f.write_all(raw.as_bytes())?;
        drop(f);
        win32::move_file_replace(&temporary, path)
    })();
    if let Err(e) = res {
        log(&format!("could not publish update progress: {e}"));
    }
    let _ = fs::remove_file(&temporary);
}

fn pending_file() -> PathBuf {
    config::replaykit_config().join(STATE_LAYOUT_UPDATE_PENDING_FILE)
}

pub fn record_setup_result(complete: bool) -> bool {
    if complete {
        let _ = fs::remove_file(pending_file());
    }
    let msg = if complete {
        setup_locale::message("setup.replaykitSetupCompleted", &[])
    } else {
        setup_locale::message("setup.replaykitSetupIsIncompleteRunThe", &[])
    };
    write_result(
        complete,
        if complete { "done" } else { "incomplete" },
        &msg,
        RELEASE_PAGE,
        None,
    )
}

pub fn record_setup_failure(error: &SetupError) {
    let _ = write_result(false, "install", error.message(), RELEASE_PAGE, None);
}

pub fn mark_update_pending() -> Result<(), SetupError> {
    let path = pending_file();
    if path.is_file() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = PathBuf::from(format!(
        "{}.{}.tmp",
        path.display(),
        uuid::Uuid::new_v4().simple()
    ));
    let res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .open(&temporary)?;
        let payload = json!({
            "version": version_info::version(),
            "startedAt": Utc::now().to_rfc3339(),
        });
        let raw = serde_json::to_string(&payload).unwrap_or_default();
        file.write_all(raw.as_bytes())?;
        file.sync_all()?;
        drop(file);
        win32::move_file_replace(&temporary, &path)
    })();
    if temporary.is_file() {
        let _ = fs::remove_file(&temporary);
    }
    res?;
    Ok(())
}

pub fn recover_install(
    transaction: &RuntimeTransaction,
    snapshot: Option<&mut config_backups::Snapshot>,
    error: SetupError,
    log_fn: &mut dyn FnMut(&str),
    consistent: &mut bool,
) -> SetupError {
    let runtime_error = match transaction.recover(Some(log_fn)) {
        Ok(()) => None,
        Err(ex) => {
            log_fn(&format!("ReplayKit runtime rollback failed: {ex}"));
            Some(ex)
        }
    };

    let (failure, ok) = match snapshot {
        Some(snap) => config_backups::rollback(snap, &error, Some(log_fn)),
        None => (error, false),
    };
    *consistent = ok;
    let Some(rerr) = runtime_error else {
        return failure;
    };
    *consistent = false;
    SetupError::plain(setup_locale::message(
        "setup.theUpdateFailedAndCouldNotRollBack",
        &[("error", failure.message()), ("rollbackError", rerr.message())],
    ))
}

fn write_result(
    ok: bool,
    stage: &str,
    message: &str,
    release_url: &str,
    attempt_id: Option<&str>,
) -> bool {
    let res: Result<(), String> = (|| {
        let path = result_file(attempt_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let payload = json!({
            "ok": ok,
            "stage": stage,
            "message": message,
            "version": version_info::version(),
            "releaseUrl": if release_url.trim().is_empty() { RELEASE_PAGE } else { release_url },
            "finishedAt": Utc::now().to_rfc3339(),
        });
        let temporary = PathBuf::from(format!(
            "{}.{}",
            path.display(),
            uuid::Uuid::new_v4().simple()
        ));
        let write_res = (|| -> std::io::Result<()> {
            let text = format!("{}\n", serde_json::to_string_pretty(&payload).unwrap_or_default());
            fs::write(&temporary, text.as_bytes())?;
            win32::move_file_replace(&temporary, &path)
        })();
        let _ = fs::remove_file(&temporary);
        write_res.map_err(|e| e.to_string())
    })();
    match res {
        Ok(()) => true,
        Err(e) => {
            log(&format!("could not write setup result: {e}"));
            false
        }
    }
}

fn log(message: &str) {
    let stamp = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{stamp}] {message}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_file()) {
        let _ = f.write_all(line.as_bytes());
    }
}

// the pid is checked against the image it runs: the close before this already waited for every owned process, so a pid that is still there can be one windows has handed to another program since
fn wait_for_pid(pid: u32, timeout_s: u32, log_fn: &mut dyn FnMut(&str)) -> bool {
    if pid == 0 {
        return true;
    }
    let Ok(handle) = (unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    }) else {
        return true;
    };
    let result = (|| {
        let Some(image) = win32::query_handle_image_path(handle) else {
            return (unsafe { WaitForSingleObject(handle, 0) }) == WAIT_OBJECT_0;
        };
        if !obs::is_owned_image(&image) {
            log_fn(&format!(
                "pid {pid} no longer belongs to the old ReplayKit helper; not waiting for it"
            ));
            return true;
        }
        let wait = unsafe { WaitForSingleObject(handle, timeout_s * 1000) };
        if wait == WAIT_OBJECT_0 {
            return true;
        }
        log_fn(&format!(
            "old ReplayKit helper did not exit within {timeout_s}s; terminating it before the file transaction"
        ));
        if unsafe { TerminateProcess(handle, 1) }.is_err() {
            return false;
        }
        (unsafe { WaitForSingleObject(handle, 10000) }) == WAIT_OBJECT_0
    })();
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}

// the update runs elevated and can hand obs its rights, so the path the command line names is only a check against the obs this setup found, never a program it starts
fn launch_obs_path(obs_path: &str, log_fn: &mut dyn FnMut(&str)) -> bool {
    let found = obs::find_obs_exe();
    if !obs_path.is_empty()
        && !found
            .as_deref()
            .is_some_and(|f| win32::eq_path(Path::new(obs_path), f))
    {
        log_fn(&format!(
            "the OBS to relaunch is not the OBS this setup found, starting that one instead: {obs_path}"
        ));
    }
    let Some(obs_exe) = found.filter(|p| p.is_file()) else {
        log_fn("OBS executable was not found for relaunch.");
        return false;
    };
    let started = obs::launch_obs_at(&obs_exe, Some(log_fn));
    if started {
        log_fn(&format!("relaunched OBS: {}", obs_exe.display()));
    } else {
        log_fn("OBS relaunch failed");
    }
    started
}

pub fn run_update_mode(
    relaunch_obs: &str,
    wait_pid: u32,
    start_delay_ms: u32,
    relaunch: bool,
    release_url: &str,
    attempt_id: Option<&str>,
    mut progress: Option<&mut dyn InstallProgress>,
) -> i32 {
    let mut log_both = |message: &str| {
        log(message);
        let _ = writeln!(std::io::stdout(), "{message}");
    };
    let report = |ok: bool, stage: &str, message: &str| -> bool {
        write_result(ok, stage, message, release_url, attempt_id)
    };

    if let Some(ref mut p) = progress {
        p.set_total_steps(if relaunch { 8 } else { 6 });
    }
    let mut completed = 0usize;
    let empty_text = Text::default();

    let mut obs_closed = false;
    let mut launch_attempted = false;
    let mut relaunched = false;
    let mut config_writing = false;
    let mut config_consistent = true;
    let mut external_runtime_writing = false;
    let mut config_backup: Option<config_backups::Snapshot> = None;
    let mut failure_stage = "startup";

    let Some(_update_gate) = windows_env::try_take_obs_operation(OBS_EXIT_SETUP_GATE_WAIT_MS as u32)
    else {
        let busy = setup_locale::message("setup.anotherReplaykitUpdateIsAlready", &[]);
        log_both(&busy);
        if attempt_id.is_some() {
            let _ = report(false, "busy", &busy);
        }
        return 1;
    };

    detached_spawn::write_pid(std::process::id(), attempt_id.unwrap_or(""));
    log(&format!("update starting version={}", version_info::version()));
    if start_delay_ms > 0 {
        thread::sleep(Duration::from_millis(start_delay_ms.min(5000) as u64));
    }

    // the payload is checked before obs is touched. a release exe built without its embedded assets used to get past here, kill obs, then discover it had nothing to install -- leaving no obs, no helper, and an update popup waiting on a restart that never came.
    if let Some(ref mut p) = progress {
        let t = setup_locale::pair("setup.verifyUpdateFiles", &[]);
        p.render(completed, &t, &empty_text, "working");
        completed += 1;
    }
    if let Err(ex) = installer::validate_runtime_assets() {
        log_both(&format!("preflight failed, OBS was left running: {ex}"));
        let _ = report(false, "preflight", ex.message());
        return 1;
    }

    // an obs this release can never be put on stops the update before obs is closed or the update is marked pending, otherwise the startup check would close obs for it on every launch
    if let Ok(Some(unreachable)) = obs_downloader::unreachable_obs() {
        log_both(&format!("preflight failed, OBS was left running: {unreachable}"));
        let _ = report(false, "preflight", &unreachable);
        return 1;
    }

    if let Some(ref mut p) = progress {
        let t = setup_locale::pair("setup.closeObs", &[]);
        let d = setup_locale::pair("setup.stopsObsToWriteSettings", &[]);
        p.render(completed, &t, &d, "working");
        completed += 1;
    }

    let transaction = match RuntimeTransaction::open() {
        Ok(t) => t,
        Err(ex) => {
            log(&format!("update failed: {ex}"));
            let _ = report(false, failure_stage, ex.message());
            return 1;
        }
    };

    let run_res: Result<i32, SetupError> = (|| {
        obs::close_obs(Some(&mut log_both), true)?;
        obs_closed = true;
        failure_stage = "install";
        // stage markers: a process that is killed leaves no exception behind, so the last line in the log is the only thing that says where it got to.
        log(&format!("stage: obs closed, waiting for helper pid {wait_pid}"));
        if !wait_for_pid(wait_pid, 60, &mut log_both) {
            return Err(SetupError::plain(setup_locale::message(
                "setup.theOldReplaykitHelperCouldNot",
                &[],
            )));
        }
        if let Some(ref mut p) = progress {
            let t = setup_locale::pair("setup.backUpCurrentObsSettings", &[]);
            let d = setup_locale::pair("setup.savesARestoreCopyFirst", &[]);
            p.render(completed, &t, &d, "working");
            completed += 1;
        }
        match config_backups::create("app-update", Some(&mut log_both)) {
            Ok(snap) => config_backup = Some(snap),
            Err(ex) => {
                log_both(&format!("preflight failed while backing up OBS config: {ex}"));
                let _ = report(false, "preflight", ex.message());
                return Ok(1);
            }
        }
        if let Some(ref mut p) = progress {
            let t = setup_locale::pair("setup.updateReplaykitFiles", &[]);
            let d = setup_locale::pair("setup.replacesTheReplaykitFilesAndKeeps", &[]);
            p.render(completed, &t, &d, "working");
            completed += 1;
        }
        transaction.recover(Some(&mut log_both))?;
        mark_update_pending()?;
        config_writing = true;
        log("stage: helper gone, clearing crash flags");
        obs::cleanup_crash_flags(Some(&mut log_both));
        log("stage: copying runtime files");
        let mut problems = Vec::new();
        external_runtime_writing = !obs_versions::is_installed_supported()?;
        let count =
            installer::install_replaykit_runtime_update(&transaction, &mut log_both, Some(&mut problems))?;
        log_both(&format!("runtime update copied {count} file(s)"));
        if problems.is_empty() {
            if let Some(ref mut p) = progress {
                let t = setup_locale::pair("setup.setWindowsStartup", &[]);
                p.render(completed, &t, &empty_text, "working");
                completed += 1;
            }
            startup::refresh_obs_startup(&mut log_both);
            if relaunch {
                if let Some(ref mut p) = progress {
                    let t = setup_locale::pair("setup.prepareObsTheme", &[]);
                    let d = setup_locale::pair("setup.appliesYourThemeBeforeObsStarts", &[]);
                    p.render(completed, &t, &d, "working");
                    completed += 1;
                }
                installer::prepare_obs_theme(&mut log_both)?;
            }
            if let Some(ref mut p) = progress {
                let t = setup_locale::pair("setup.refreshVideoToolsAndPlugins", &[]);
                p.render(completed, &t, &empty_text, "working");
                completed += 1;
            }
            external_runtime_writing = true;
            if !share_window_install::install(&mut log_both) {
                problems.push(setup_locale::message("setup.theSharePreviewWindow", &[]));
            }
            match installer::run_update_driver_refresh(&mut log_both) {
                Ok(refresh_problems) => problems.extend(refresh_problems),
                Err(ex) => {
                    log_both(&format!("tool and plugin refresh failed: {}", ex.message()));
                    problems.push(setup_locale::message("setup.theVideoToolsAndPlugins", &[]));
                }
            }
        }
        if !problems.is_empty() {
            failure_stage = "incomplete";
            return Err(SetupError::plain(setup_locale::message(
                "setup.replaykitFilesWereInstalledButThe",
                &[
                    ("version", version_info::version()),
                    ("parts", &problems.join(", ")),
                ],
            )));
        }
        transaction.complete(Some(&mut log_both))?;
        config_writing = false;
        external_runtime_writing = false;
        installer::cleanup_replaykit_legacy_files(&mut log_both);

        if relaunch {
            if let Some(ref mut p) = progress {
                let t = setup_locale::pair("setup.launchObs", &[]);
                let d = setup_locale::pair("setup.startsObs", &[]);
                p.render(completed, &t, &d, "working");
            }
            failure_stage = "relaunch";
            launch_attempted = true;
            relaunched = launch_obs_path(relaunch_obs, &mut log_both);
            if !relaunched {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.replaykitWasInstalledButObsCould",
                    &[("version", version_info::version())],
                )));
            }
        }
        let _ = fs::remove_file(pending_file());
        let ok_msg = setup_locale::message(
            "setup.replaykitVersionWasInstalled",
            &[
                ("version", version_info::version()),
                ("count", &count.to_string()),
            ],
        );
        if report(true, "done", &ok_msg) && relaunched {
            config_backups::start_cleanup();
        }
        Ok(0)
    })();

    let rc = match run_res {
        Ok(code) => code,
        Err(exc) => {
            let failure = if config_writing {
                recover_install(
                    &transaction,
                    config_backup.as_mut(),
                    exc,
                    &mut log_both,
                    &mut config_consistent,
                )
            } else {
                exc
            };
            if external_runtime_writing {
                failure_stage = "incomplete";
                log("OBS was left closed because an external runtime change may require repair");
            }
            log(&format!("update failed: {failure}"));
            let _ = report(false, failure_stage, failure.message());
            1
        }
    };

    // bring obs back once the runtime is consistent, including after a successful rollback.
    if obs_closed
        && relaunch
        && !launch_attempted
        && config_consistent
        && !external_runtime_writing
        && !transaction.pending()
    {
        let _ = launch_obs_path(relaunch_obs, &mut log_both);
    }

    drop(config_backup);
    drop(transaction);
    rc
}

// headless progress reporter for --cleanup and the discord screenshare modes (log lines only); PageProgress is the one of the setup and uninstall windows
pub struct CleanupProgress {
    pub total_steps: usize,
    pub issues: Vec<String>,
}

impl CleanupProgress {
    pub fn new(total_steps: usize) -> Self {
        Self {
            total_steps,
            issues: Vec::new(),
        }
    }
}

impl InstallProgress for CleanupProgress {
    fn set_total_steps(&mut self, n: usize) {
        self.total_steps = n;
    }

    fn issues(&self) -> &[String] {
        &self.issues
    }

    fn render(&mut self, completed: usize, title: &Text, detail: &Text, state: &str) {
        let status = match state {
            "done" => "done",
            "failed" => "failed",
            _ => "working",
        };
        let mut message = format!(
            "[{completed}/{}] {status}: {}",
            self.total_steps.max(1),
            title.english
        );
        if !detail.english.is_empty() {
            message.push_str(" - ");
            message.push_str(&detail.english);
        }
        log(&message);
        let _ = writeln!(std::io::stdout(), "{message}");
    }

    fn log_line(&mut self, message: &str) {
        let text = message.trim();
        if text.is_empty() {
            return;
        }
        log(text);
        if apply::looks_like_issue(text) {
            self.add_issue(&Text::same(text));
        }
        let _ = writeln!(std::io::stdout(), "{text}");
    }

    fn add_issue(&mut self, message: &Text) {
        let mut cleaned: String = message
            .shown
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.chars().count() > 118 {
            cleaned = format!("{}...", cleaned.chars().take(115).collect::<String>());
        }
        if !cleaned.is_empty() && !self.issues.contains(&cleaned) {
            self.issues.push(cleaned);
        }
    }

    // no download step runs in --cleanup mode, so intra-step progress has nothing to show.
    fn sub_progress(&mut self, _fraction: f64, _detail: &str) {}
}

pub fn run_cleanup_mode(start_delay_ms: u32, keep_user_settings: bool, remove_obs: bool) -> i32 {
    log("cleanup starting");
    if start_delay_ms > 0 {
        thread::sleep(Duration::from_millis(start_delay_ms.min(5000) as u64));
    }
    let mut progress = CleanupProgress::new(0);
    match cleanup::run_cleanup(&mut progress, keep_user_settings, remove_obs) {
        Ok(issues) => {
            if !issues.is_empty() {
                log(&format!("cleanup complete with {} warning(s)", issues.len()));
            } else {
                log("cleanup complete");
            }
            0
        }
        Err(exc) => {
            log(&format!("cleanup failed: {exc}"));
            1
        }
    }
}

// headless discord-screenshare install from the settings dock share preview audio row -- close obs, install the virtual audio cable, flip the prefs on. the helper flips replaykit_settings.json once this has started, inside the start delay.
pub fn run_install_discord_screenshare_mode(start_delay_ms: u32) -> i32 {
    let res: Result<(), SetupError> = (|| {
        log("discord screenshare install starting");
        if start_delay_ms > 0 {
            thread::sleep(Duration::from_millis(start_delay_ms.min(5000) as u64));
        }
        // a detached restart would start obs again while the audio driver installs
        let _operation =
            windows_env::try_take_obs_operation(OBS_EXIT_SETUP_GATE_WAIT_MS as u32).ok_or_else(
                || {
                    SetupError::plain(setup_locale::message(
                        "setup.anotherReplaykitUpdateIsAlready",
                        &[],
                    ))
                },
            )?;
        let mut progress = CleanupProgress::new(2);
        apply::run_apply_step(
            &mut progress,
            1,
            &setup_locale::pair("setup.closeObs", &[]),
            &setup_locale::pair("setup.stopsObsAndReplaykitHelpersSo", &[]),
            |p| cleanup::stop_obs_and_helpers(&mut |m| p.log_line(m)),
        )?;
        apply::run_apply_step(
            &mut progress,
            2,
            &setup_locale::pair("setup.installObsStreamAudio", &[]),
            &setup_locale::pair("setup.installsTheReplaykitVirtualAudioDevice", &[]),
            |p| Ok(vb_cable::ensure_vbcable(&mut |m| p.log_line(m))),
        )?;
        let mut prefs = prefs::load_prefs(false);
        prefs.discord_screenshare_enabled = true;
        prefs.discord_projector_enabled = true;
        prefs.save()?;
        if !progress.issues.is_empty() {
            log(&format!(
                "discord screenshare install complete with {} warning(s)",
                progress.issues.len()
            ));
        } else {
            log("discord screenshare install complete");
        }
        Ok(())
    })();
    match res {
        Ok(()) => 0,
        Err(exc) => {
            log(&format!("discord screenshare install failed: {exc}"));
            1
        }
    }
}

// headless discord-screenshare removal from the settings dock uninstall box -- same two steps (close obs, remove the virtual audio cable), reported thru CleanupProgress instead of a console.
pub fn run_uninstall_discord_screenshare_mode(start_delay_ms: u32) -> i32 {
    let res: Result<(), SetupError> = (|| {
        log("discord screenshare removal starting");
        if start_delay_ms > 0 {
            thread::sleep(Duration::from_millis(start_delay_ms.min(5000) as u64));
        }
        // a detached restart would start obs again while the audio driver is removed
        let _operation =
            windows_env::try_take_obs_operation(OBS_EXIT_SETUP_GATE_WAIT_MS as u32).ok_or_else(
                || {
                    SetupError::plain(setup_locale::message(
                        "setup.anotherReplaykitUpdateIsAlready",
                        &[],
                    ))
                },
            )?;
        let mut progress = CleanupProgress::new(2);
        apply::run_apply_step(
            &mut progress,
            1,
            &setup_locale::pair("setup.closeObs", &[]),
            &setup_locale::pair("setup.stopsObsAndReplaykitHelpersSo2", &[]),
            |p| cleanup::stop_obs_and_helpers(&mut |m| p.log_line(m)),
        )?;
        apply::run_apply_step(
            &mut progress,
            2,
            &setup_locale::pair("setup.removeObsStreamAudio", &[]),
            &setup_locale::pair("setup.uninstallsTheReplaykitVirtualAudioDevice", &[]),
            |p| Ok(vb_cable::uninstall_vbcable(&mut |m| p.log_line(m))),
        )?;
        let mut prefs = prefs::load_prefs(false);
        prefs.discord_screenshare_enabled = false;
        prefs.discord_projector_enabled = false;
        prefs.save()?;
        if !progress.issues.is_empty() {
            log(&format!(
                "discord screenshare removal complete with {} warning(s)",
                progress.issues.len()
            ));
        } else {
            log("discord screenshare removal complete");
        }
        Ok(())
    })();
    match res {
        Ok(()) => 0,
        Err(exc) => {
            log(&format!("discord screenshare removal failed: {exc}"));
            1
        }
    }
}

// return None for a normal interactive launch
pub fn try_run_update_from_argv(argv: &[String]) -> Option<i32> {
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    if has(config_backups::CLEAR_FLAG) {
        return Some(config_backups::clear_old());
    }
    // the windowed uninstall -- the twin of the setup window. --cleanup is the old headless path, kept as a fallback.
    if has("--uninstall") {
        let remove_user_settings = has("--remove-user-settings");
        let remove_obs = has("--remove-obs");
        // relaunch detached first: the "Close OBS" step kills the helper that started us and, with it, the job we were created inside -- both decided at CreateProcess time and unsheddable. same as --update.
        if !has(detached_spawn::DETACHED_FLAG) {
            let pid = detached_spawn::relaunch(argv);
            if pid > 0 {
                log(&format!(
                    "uninstall relaunched detached as pid {pid}; this launcher is done"
                ));
                return Some(0);
            }
            log("warn: could not relaunch the uninstaller detached, running inline (an OBS teardown may kill it)");
        }
        // taken after the detached relaunch, so the launcher that hands over never holds it
        let Some(_instance) = setup_instance::try_take() else {
            setup_instance::show_open_window();
            return Some(0);
        };
        if !webview2_runtime::ensure(None) {
            return Some(run_cleanup_mode(0, !remove_user_settings, remove_obs)); // no webview2 -> fall back to headless
        }
        return Some(UninstallWindow::run_modal(!remove_user_settings, remove_obs));
    }
    if has("--cleanup") {
        let remove_user_settings = has("--remove-user-settings");
        let remove_obs = has("--remove-obs");
        let start_delay = int_arg(argv, "--start-delay-ms", 0);
        return Some(run_cleanup_mode(start_delay, !remove_user_settings, remove_obs));
    }
    if has("--install-discord-screenshare") {
        let start_delay = int_arg(argv, "--start-delay-ms", 0);
        return Some(run_install_discord_screenshare_mode(start_delay));
    }
    if has("--uninstall-discord-screenshare") {
        let start_delay = int_arg(argv, "--start-delay-ms", 0);
        return Some(run_uninstall_discord_screenshare_mode(start_delay));
    }
    if !has("--update") {
        return None;
    }

    let attempt_id = string_arg(argv, "--attempt-id");
    if let Some(ref aid) = attempt_id
        && !windows_env::valid_attempt(aid)
    {
        return Some(1);
    }

    // hand the whole job to a copy of ourselves that owns no console and belongs to no job object, then get out of the way. everything this process inherited from the helper dies with OBS moments from now; the detached copy inherits none of it, so killing OBS cannot reach it. see detached_spawn.
    if !has(detached_spawn::DETACHED_FLAG) {
        let detached_pid = detached_spawn::relaunch(argv);
        if detached_pid > 0 {
            log(&format!(
                "relaunched detached as pid {detached_pid}; this launcher is done"
            ));
            return Some(0);
        }
        // could not detach -- carry on inline rather than skipping the update, and say so, so a failure right after OBS closes is recognisable instead of looking like a silent death.
        log("warn: could not relaunch detached, running inline (an OBS teardown may kill this process)");
    }

    // the download folder this exe runs from is left to the helper that made it (Update.ClearStaleUpdateFolders); an older helper still passes --cleanup-dir, which is not read
    let relaunch_obs = string_arg(argv, "--relaunch-obs").unwrap_or_default();
    let no_relaunch = has("--no-relaunch-obs");
    let wait_pid = int_arg(argv, "--wait-pid", 0);
    let start_delay_ms = int_arg(argv, "--start-delay-ms", 0);
    let mut release_url = string_arg(argv, "--release-url").unwrap_or_else(|| RELEASE_PAGE.into());
    if !release_url.to_ascii_lowercase().starts_with("https://") {
        release_url = RELEASE_PAGE.into();
    }

    let mut page_reporter: Option<PageProgress> = None;
    if let Some(ref aid) = attempt_id
        && let Ok(update_dir) = windows_env::update_directory(aid)
        && let Some(exe_dir) = win32::current_exe_path().parent()
        && win32::eq_path(exe_dir, &update_dir)
        && let Ok(path) = windows_env::update_progress_path(aid)
    {
        page_reporter = Some(PageProgress::new(move |step| write_progress(&path, &step)));
    }

    let progress_ref: Option<&mut dyn InstallProgress> =
        page_reporter.as_mut().map(|p| p as &mut dyn InstallProgress);
    Some(run_update_mode(
        &relaunch_obs,
        wait_pid,
        start_delay_ms,
        !no_relaunch,
        &release_url,
        attempt_id.as_deref(),
        progress_ref,
    ))
}

fn string_arg(argv: &[String], name: &str) -> Option<String> {
    for i in 0..argv.len().saturating_sub(1) {
        if argv[i] == name {
            return Some(argv[i + 1].clone());
        }
    }
    let prefix = format!("{name}=");
    for a in argv {
        if let Some(rest) = a.strip_prefix(&prefix) {
            return Some(rest.to_string());
        }
    }
    None
}

fn int_arg(argv: &[String], name: &str, default: u32) -> u32 {
    string_arg(argv, name)
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or(default)
}
