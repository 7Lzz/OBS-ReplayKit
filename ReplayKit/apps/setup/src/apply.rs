// the flow behind the setup window buttons: make sure OBS is present, write the ReplayKit setup, launch OBS. the only choice it takes from the window is discord screenshare
use crate::bongo_cat;
use crate::config;
use crate::config_backups;
use crate::defaults_migration;
use crate::error::SetupError;
use crate::helper_port;
use crate::input_overlay;
use crate::installer;
pub use crate::installer_window::InstallProgress;
use crate::native_plugin;
use crate::obs;
use crate::obs_downloader;
use crate::obs_update_lock;
use crate::obs_versions;
use crate::prefs;
use crate::process_host;
use crate::runtime_transaction::RuntimeTransaction;
use crate::setup_locale::{self, Text};
use crate::setup_log;
use crate::shader_filter;
use crate::share_window_install;
use crate::startup;
use crate::transform;
use crate::tray_pin;
use crate::update;
use crate::vb_cable;
use crate::version_info;
use crate::win_capture;
use regex::Regex;
use replaykit_shared::state_layout;
use replaykit_shared::values::{
    OBS_EXIT_SETUP_GATE_WAIT_MS, STATE_LAYOUT_DEFAULTS_APPLIED_FILE, STATE_LAYOUT_SETTINGS_FILE,
};
use replaykit_shared::windows_env;
use std::collections::HashSet;
use std::fs;
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

// the three buttons of the setup window: Install on a pc without replaykit, Update and Re-Install on one that has it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupMode {
    Install,
    Update,
    Reinstall,
}

fn issue_words_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:warn\w*|failed|missing|not found|skipped|timed out|permission denied)\b")
            .unwrap()
    })
}

// a path or a file name is never a problem by itself: the list of copied files ("-> icons/action/warning.svg") used to count as two failed steps and left setup "incomplete" when everything had worked
fn path_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?:[A-Za-z]:)?[^\s"']*[\\/][^\s"']*|\S+\.[A-Za-z0-9]{1,5}\b"#).unwrap()
    })
}

// whether a log line of a step says something went wrong; shared by the install, uninstall and cleanup runs
pub fn looks_like_issue(line: &str) -> bool {
    let text = line.trim();
    if text.is_empty() || text.starts_with("->") {
        return false;
    }
    let scrubbed = path_token_re().replace_all(text, " ");
    issue_words_re().is_match(&scrubbed)
}

// exceptions stop the flow; false results are reported as incomplete steps.
pub fn run_apply_step<F>(
    progress: &mut dyn InstallProgress,
    index: usize,
    title: &Text,
    detail: &Text,
    action: F,
) -> Result<bool, SetupError>
where
    F: FnOnce(&mut dyn InstallProgress) -> Result<bool, SetupError>,
{
    progress.render(index - 1, title, detail, "working");
    let ok = match action(progress) {
        Ok(b) => b,
        Err(ex) => {
            let shown = setup_locale::message(
                "setup.stepFailedError",
                &[("step", title.shown.as_str()), ("error", ex.message())],
            );
            let eng_err = ex.english();
            let english = setup_locale::pair(
                "setup.stepFailedError",
                &[("step", title.english.as_str()), ("error", eng_err.as_ref())],
            )
            .english;
            progress.add_issue(&Text::new(shown, english));
            progress.render(index - 1, title, detail, "failed");
            return Err(ex);
        }
    };
    if !ok {
        let shown = setup_locale::message("setup.stepDidNotComplete", &[("step", title.shown.as_str())]);
        let english =
            setup_locale::pair("setup.stepDidNotComplete", &[("step", title.english.as_str())])
                .english;
        progress.add_issue(&Text::new(shown, english));
        progress.render(index, title, detail, "failed");
        return Ok(false);
    }
    progress.render(index, title, detail, "done");
    thread::sleep(Duration::from_millis(120));
    Ok(true)
}

// clean setup uses the defaults and clears old settings only after prerequisites and backup succeed. an update keeps the obs config as obs saved it and refreshes the replaykit files the way the in-app updater does; one asked for where there is no settings file to keep becomes a full install, since a first install is what that pc needs
pub fn run_install_flow(
    discord_screenshare: Option<bool>,
    progress: &mut dyn InstallProgress,
    mode: SetupMode,
) -> Result<Vec<String>, SetupError> {
    let _operation = windows_env::try_take_obs_operation(OBS_EXIT_SETUP_GATE_WAIT_MS as u32)
        .ok_or_else(|| {
            SetupError::plain(setup_locale::message(
                "setup.anotherReplaykitUpdateIsAlready",
                &[],
            ))
        })?;
    let transaction = RuntimeTransaction::open()?;
    let clean_install = mode == SetupMode::Reinstall;
    let update_requested = mode == SetupMode::Update;
    let runtime_settings = prefs::runtime_settings_file();
    let update_mode = update_requested && runtime_settings.is_file();
    if mode == SetupMode::Update && !update_mode {
        progress.log_line("no ReplayKit settings to keep, so this update runs as a full install");
    }
    transform::set_clean_reinstall(clean_install);
    let mut prefs = prefs::load_prefs(clean_install);
    // the setup checkbox turns the whole Share Preview feature on or off: turning it on from off also switches Share Preview on, turning it off switches it off, and an update that leaves it on keeps the Share Preview state saved in the settings. None (the window did not show the checkbox) leaves whatever was loaded.
    if let Some(ds) = discord_screenshare {
        if ds && !prefs.discord_screenshare_enabled {
            prefs.discord_projector_enabled = true;
        }
        prefs.discord_screenshare_enabled = ds;
    }
    if !prefs.discord_screenshare_enabled {
        prefs.discord_projector_enabled = false;
    }

    // capture before any step runs -- a genuine first install has no runtime settings file yet, and that is the only case that should arm the in-obs first-run wizard. a clean re-install just deleted it, so it counts too.
    let first_install = clean_install || !runtime_settings.is_file();

    struct FlowState {
        external_runtime_writing: bool,
        obs_closed: bool,
        launch_attempted: bool,
        config_writing: bool,
        config_backup: Option<config_backups::Snapshot>,
    }

    let mut state = FlowState {
        external_runtime_writing: false,
        obs_closed: false,
        launch_attempted: false,
        config_writing: false,
        config_backup: None,
    };

    type StepFn<'a> =
        Box<dyn FnOnce(&mut dyn InstallProgress, &mut FlowState) -> Result<bool, SetupError> + 'a>;
    let mut steps: Vec<(Text, Text, StepFn<'_>)> = Vec::new();
    macro_rules! add_step {
        ($title:expr, $detail:expr, $body:expr) => {
            steps.push(($title, $detail, Box::new($body)));
        };
    }

    // hard prerequisite: every step after this writes into the OBS install. a failed download used to fall through as a soft "issue" and the flow kept going, scattering plugins into a dead folder and still showing "Done".
    add_step!(
        setup_locale::pair("setup.installObsStudio", &[]),
        setup_locale::pair("setup.installsObsOrUpdatesItTo", &[]),
        |p, st| {
            installer::validate_runtime_assets()?;
            if transaction.pending() {
                obs::close_obs(Some(&mut |m| p.log_line(m)), !update_requested)?;
            }
            transaction.recover(Some(&mut |m| p.log_line(m)))?;
            st.external_runtime_writing =
                obs::find_obs_exe().is_some() && !obs_versions::is_installed_supported()?;
            obs_downloader::ensure_obs_version(p, !update_requested)?;
            if obs::find_obs_exe().is_none() {
                return Err(SetupError::from_text(setup_locale::pair(
                    "setup.obsCouldNotBeInstalledAutomatically",
                    &[],
                )));
            }
            // every plugin and the process host are made for the one supported version, so nothing is installed into another
            if !obs_versions::is_installed_supported()? {
                let tested = obs_versions::install_line()
                    .map(|l| l.tested.to_string())
                    .unwrap_or_default();
                return Err(SetupError::from_text(setup_locale::pair(
                    "setup.obsVersionNeeded",
                    &[("version", &tested)],
                )));
            }
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.closeObs", &[]),
        setup_locale::pair("setup.stopsObsToWriteSettings", &[]),
        |p, st| {
            let _ = obs::close_obs(Some(&mut |m| p.log_line(m)), !update_requested)?;
            st.obs_closed = true;
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.backUpCurrentObsSettings", &[]),
        setup_locale::pair("setup.savesARestoreCopyFirst", &[]),
        |_p, st| {
            let reason = if clean_install {
                "reinstall"
            } else if mode == SetupMode::Update {
                "update"
            } else {
                "install"
            };
            st.config_backup = Some(config_backups::create(reason, Some(&mut |m| setup_log::line(m)))?);
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.lockObsUpdates", &[]),
        setup_locale::pair("setup.keepsObsOnAVersionReplaykit", &[]),
        |p, _st| Ok(obs_update_lock::lock(Some(&mut |m| p.log_line(m))))
    );

    add_step!(
        setup_locale::pair("setup.installObsProcessRoles", &[]),
        setup_locale::pair("setup.preparesObsBrowserAndReplaykitHelper", &[]),
        |p, st| {
            if st.external_runtime_writing {
                update::mark_update_pending()?;
            }
            process_host::forget_stopped(Some(&mut |m| p.log_line(m)));
            // antivirus can remove the role host from the bundle or block its copy; the copy is rolled back so obs keeps the browser it had, and the step is reported as incomplete while setup goes on; a rollback that failed as well stops setup, since the obs browser files are then in no known state
            let mut wrote = false;
            let mut on_write = || {
                let _ = update::mark_update_pending();
                wrote = true;
            };
            let res = process_host::install(Some(&mut |m| p.log_line(m)), Some(&mut on_write));
            if wrote {
                st.external_runtime_writing = true;
            }
            match res {
                Ok(()) => Ok(true),
                Err(ex) if ex.is_aggregate => Err(ex),
                Err(ex) => {
                    p.log_line(&format!("warn: OBS process roles not installed: {ex}"));
                    Ok(false)
                }
            }
        }
    );

    add_step!(
        setup_locale::pair("setup.prepareObsSettingsFolder", &[]),
        setup_locale::pair("setup.createsTheConfigFolder", &[]),
        |p, st| {
            update::mark_update_pending()?;
            st.config_writing = true;
            fs::create_dir_all(config::obs_config())?;
            obs::cleanup_crash_flags(Some(&mut |m| p.log_line(m)));
            Ok(true)
        }
    );

    // no helper means no dock, no clips, no settings ui -- return Err so run_apply_step stops the flow instead of the old behaviour where a false here only added a "needs attention" line while the rest ran anyway.
    add_step!(
        setup_locale::pair("setup.buildReplaykitHelper", &[]),
        setup_locale::pair("setup.preparesTheLocalHelper", &[]),
        |p, _st| {
            if installer::ensure_launcher_built(&mut |m| p.log_line(m)) {
                return Ok(true);
            }
            Err(SetupError::plain(setup_locale::message(
                "setup.obsReplaykitCannotRunWithoutThe",
                &[],
            )))
        }
    );

    if prefs.discord_screenshare_enabled {
        add_step!(
            setup_locale::pair("setup.enableDiscordScreenshare", &[]),
            setup_locale::pair("setup.installsTheAudioCableDriver", &[]),
            |p, _st| {
                // no double install: if the cable is already there and its endpoint is renamed, ensure_vbcable would only re-bounce audiosrv for nothing.
                if vb_cable::is_share_audio_ready() {
                    p.log_line("OBS Stream Audio already set up -- nothing to install.");
                    return Ok(true);
                }
                Ok(vb_cable::ensure_vbcable(&mut |m| p.log_line(m)))
            }
        );
    } else if discord_screenshare == Some(false) && vb_cable::is_vbcable_installed() {
        // user explicitly unticked the box (not headless) and the cable is on the machine -- take it back off, so the checkbox is a real on/off for the whole feature on Update and Re-Install too.
        add_step!(
            setup_locale::pair("setup.removeDiscordScreenshare", &[]),
            setup_locale::pair("setup.uninstallsTheAudioCableDriver", &[]),
            |p, _st| Ok(vb_cable::uninstall_vbcable(&mut |m| p.log_line(m)))
        );
    } else {
        add_step!(
            setup_locale::pair("setup.skipDiscordScreenshare", &[]),
            setup_locale::pair("setup.sharePreviewStaysOff", &[]),
            |_p, _st| Ok(true)
        );
    }

    if update_mode {
        add_step!(
            setup_locale::pair("setup.updateReplaykitFiles", &[]),
            setup_locale::pair("setup.replacesTheReplaykitFilesAndKeeps", &[]),
            |p, st| {
                if !installer::update_installed_config(
                    &transaction,
                    &prefs,
                    discord_screenshare.is_some(),
                    &mut |m| p.log_line(m),
                )? {
                    return Ok(false);
                }
                st.external_runtime_writing = true;
                Ok(share_window_install::install(&mut |m| p.log_line(m)))
            }
        );
    } else {
        add_step!(
            setup_locale::pair("setup.writeReplaykitObsProfile", &[]),
            setup_locale::pair("setup.writesTheReplaykitObsProfile", &[]),
            |p, _st| {
                if clean_install {
                    wipe_preserved_replaykit_state();
                }
                let ok = installer::install_obs_config(&prefs, &mut |m| p.log_line(m))? > 0;
                if ok && first_install {
                    installer::mark_setup_wizard_pending(&mut |m| p.log_line(m));
                }
                Ok(ok)
            }
        );
    }

    add_step!(
        setup_locale::pair("setup.applyDefaultSettings", &[]),
        setup_locale::pair("setup.turnsOnTheDefaultsThisVersion", &[]),
        |p, _st| Ok(defaults_migration::run(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.installCustomControlsAndClips", &[]),
        setup_locale::pair("setup.addsTheDockAndClipsFiles", &[]),
        |p, _st| Ok(installer::install_obs_custom_dock(&mut |m| p.log_line(m)) > 0)
    );

    add_step!(
        setup_locale::pair("setup.installReplaykitPlugin", &[]),
        setup_locale::pair("setup.addsTheReplaykitWindowNotificationsAnd", &[]),
        |p, _st| Ok(native_plugin::install_replaykit_plugin(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.registerClipNotifications", &[]),
        setup_locale::pair("setup.letsClipReadyNotificationsShowUp", &[]),
        |p, _st| Ok(installer::register_clip_notification_shortcut(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.removeLegacyLauncherTask", &[]),
        setup_locale::pair("setup.removesTheOldLauncherTask", &[]),
        |p, _st| Ok(installer::remove_obs_elevation_task(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.reserveTheHelperPort", &[]),
        setup_locale::pair("setup.keepsWindowsFromGivingTheHelperPort", &[]),
        // the helper falls back to another port when this fails, so it never stops the install
        |p, _st| {
            helper_port::reserve(&mut |m| p.log_line(m));
            Ok(true)
        }
    );

    if prefs.allow_sleep_while_active {
        add_step!(
            setup_locale::pair("setup.allowMonitorAndPcSleep", &[]),
            setup_locale::pair("setup.letsWindowsSleepDuringCapture", &[]),
            |p, _st| Ok(installer::install_obs_sleep_override(true, &mut |m| p.log_line(m)))
        );
    } else {
        add_step!(
            setup_locale::pair("setup.restoreObsSleepBlocking", &[]),
            setup_locale::pair("setup.restoresObsSleepBlocking", &[]),
            |p, _st| Ok(installer::install_obs_sleep_override(false, &mut |m| p.log_line(m)))
        );
    }

    if prefs.pin_obs_tray_icon {
        add_step!(
            setup_locale::pair("setup.pinObsTrayIcon", &[]),
            setup_locale::pair("setup.pinsTheObsTrayIcon", &[]),
            |p, _st| {
                let _ = tray_pin::pin_obs_tray_icon(&mut |m| p.log_line(m));
                Ok(true)
            }
        );
    } else {
        add_step!(
            setup_locale::pair("setup.skipTrayIconPinning", &[]),
            setup_locale::pair("setup.leavesTheTrayIconDefault", &[]),
            |p, _st| {
                let _ = tray_pin::unpin_obs_tray_icon(&mut |m| p.log_line(m));
                Ok(true)
            }
        );
    }

    add_step!(
        setup_locale::pair("setup.installVideoTools", &[]),
        setup_locale::pair("setup.verifiesTheTrimCompressTools", &[]),
        |p, _st| {
            if !installer::install_obs_ffmpeg(&mut |m| p.log_line(m)) {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.ffmpegAndFfprobeCouldNotBe",
                    &[],
                )));
            }
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.installWasdMouseOverlay", &[]),
        setup_locale::pair("setup.addsTheWasdMouseOverlayPlugin", &[]),
        |p, _st| {
            let ok1 = input_overlay::install_input_overlay_plugin(&mut |m| p.log_line(m));
            let ok2 = input_overlay::install_input_overlay_presets(&mut |m| p.log_line(m));
            Ok(ok1 && ok2)
        }
    );

    add_step!(
        setup_locale::pair("setup.installBongoCatOverlay", &[]),
        setup_locale::pair("setup.verifiesTheBongoCatFilesAnd", &[]),
        |p, _st| {
            if !bongo_cat::install_bongo_cat(&mut |m| p.log_line(m)) {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.bongoCatCouldNotBeInstalled",
                    &[],
                )));
            }
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.installMotionBlurFilter", &[]),
        setup_locale::pair("setup.addsTheMotionBlurFilter", &[]),
        |p, _st| Ok(shader_filter::install_replaykit_motion_blur_plugin(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.installDesktopAudioCapture", &[]),
        setup_locale::pair("setup.addsDesktopAudioCapture", &[]),
        |p, _st| Ok(win_capture::install_win_capture_audio(&mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.prepareClipFolders", &[]),
        setup_locale::pair("setup.createsTheClipFolders", &[]),
        |p, _st| {
            installer::ensure_recording_dirs(&prefs, &mut |m| p.log_line(m));
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.setWindowsStartup", &[]),
        setup_locale::pair("setup.addsObsToWindowsStartup", &[]),
        |p, _st| Ok(startup::configure_obs_startup(prefs.obs_startup_enabled, &mut |m| p.log_line(m)))
    );

    add_step!(
        setup_locale::pair("setup.prepareObsTheme", &[]),
        setup_locale::pair("setup.appliesYourThemeBeforeObsStarts", &[]),
        |p, _st| {
            installer::prepare_obs_theme(&mut |m| p.log_line(m))?;
            Ok(true)
        }
    );

    add_step!(
        setup_locale::pair("setup.launchObs", &[]),
        setup_locale::pair("setup.startsObs", &[]),
        |p, st| {
            if update_mode {
                transaction.complete(Some(&mut |m| p.log_line(m)))?;
            }
            st.config_writing = false;
            if update_mode {
                installer::cleanup_replaykit_legacy_files(&mut |m| setup_log::line(m));
            }
            st.launch_attempted = true;
            if !obs::launch_obs(Some(&mut |m| p.log_line(m))) {
                return Err(SetupError::plain(setup_locale::message(
                    "setup.replaykitWasInstalledButObsCould",
                    &[("version", version_info::version())],
                )));
            }
            Ok(true)
        }
    );

    let total_steps = steps.len();
    progress.set_total_steps(total_steps);

    let mut run_error: Option<SetupError> = None;
    for (i, (title, detail, action)) in steps.into_iter().enumerate() {
        match run_apply_step(progress, i + 1, &title, &detail, |p| action(p, &mut state)) {
            Ok(true) => {}
            Ok(false) => {
                if state.config_writing {
                    run_error = Some(SetupError::plain(setup_locale::message(
                        "setup.stepDidNotComplete",
                        &[("step", title.shown.as_str())],
                    )));
                    break;
                }
            }
            Err(err) => {
                run_error = Some(err);
                break;
            }
        }
    }

    if let Some(error) = run_error {
        let mut consistent = true;
        let failure = if state.config_writing {
            update::recover_install(
                &transaction,
                state.config_backup.as_mut(),
                error,
                &mut |m| setup_log::line(m),
                &mut consistent,
            )
        } else {
            error
        };
        update::record_setup_failure(&failure);
        if update_mode
            && state.obs_closed
            && consistent
            && !transaction.pending()
            && !state.launch_attempted
            && !state.external_runtime_writing
        {
            let _ = obs::launch_obs(Some(&mut |m| progress.log_line(m)));
        }
        if update_mode && state.obs_closed && state.external_runtime_writing && !state.launch_attempted
        {
            setup_log::line("OBS was left closed because an external runtime change may require repair");
        }
        return Err(failure);
    }

    drop(state.config_backup);
    let complete = progress.issues().is_empty();
    let recorded = update::record_setup_result(complete);
    let final_title = if complete {
        setup_locale::pair("setup.setupComplete", &[])
    } else {
        setup_locale::pair("setup.setupIncomplete", &[])
    };
    let final_detail = if complete {
        setup_locale::pair("setup.obsReplaykitIsReady", &[])
    } else {
        setup_locale::pair("setup.someStepsNeedAttentionSeeThe", &[])
    };
    progress.render(
        total_steps,
        &final_title,
        &final_detail,
        if complete { "done" } else { "failed" },
    );
    if complete && recorded {
        config_backups::start_cleanup();
    }
    Ok(progress.issues().to_vec())
}

// clean re-install: drop the ReplayKit settings + prefs the normal flow would preserve, so everything is rebuilt from the bundle and defaults and the in-obs first-run wizard re-arms. clip history (clips_db/index) is left alone.
fn wipe_preserved_replaykit_state() {
    let mut targets: HashSet<String> = HashSet::new();
    for p in state_layout::all_paths(config::replaykit_config(), STATE_LAYOUT_SETTINGS_FILE) {
        targets.insert(p.to_string_lossy().into_owned());
    }
    targets.insert(prefs::prefs_file().to_string_lossy().into_owned());
    targets.insert(prefs::setup_cache_prefs_file().to_string_lossy().into_owned());
    for p in state_layout::all_paths(config::replaykit_config(), STATE_LAYOUT_DEFAULTS_APPLIED_FILE) {
        targets.insert(p.to_string_lossy().into_owned());
    }
    for path in targets {
        let _ = fs::remove_file(&path);
    }
}
