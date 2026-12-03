// OBS ReplayKit build runner (cargo xtask ...)

mod build_helper;
mod build_setup;
mod check_ffmpeg;
mod check_ui;
mod http;
mod i18n;
mod layout;
mod obs_versions;
mod pack_bundle;
mod pipeline;
mod plugins;
mod process_host;
mod share_window;
mod sync_shared;
mod sync_version;
mod test_ui;
mod update_games;
mod verify_obs;
mod vs;
mod zip_util;

use std::path::PathBuf;
use std::process::ExitCode;

use layout::BuildLayout;
use pipeline::BuildKind;

fn usage() {
    eprintln!(
        "Usage: cargo xtask <command> [options]

Commands:
  build [--dev | --release] [--no-pause]   Run the full ReplayKit build (also: dev, release)
  sync-version                             Write build/payload/version.json from version.json
  sync-shared                              Generate C++ headers and helper-endpoint.js from shared/src/values.rs
  i18n [--output DIR] [--dock DIR] [--seed-obs DIR]
                                           Validate and package message catalogs
  build-helper [--profile release|dist]    Build native Rust helper + stub
  build-plugin [--work-dir DIR] [--out PATH] [--install]
                                           Build replaykit.dll OBS plugin
  build-wca [--work-dir DIR] [--out-dir DIR] [--pristine] [--force]
                                           Build vendored win-capture-audio plugin
  build-input-overlay [--work-dir DIR] [--out-dir DIR]
                                           Build pinned input-overlay plugin
  build-share-window [--profile release|dist] [--out-dir DIR]
                                           Build ReplayKitShare.exe
  verify-obs                               Check bundled plugins against every OBS line
  build-process-host [--version VER] [--work-dir DIR] [--out-dir DIR]
                                           Build OBS browser/helper process host roles
  verify-process-host [--version VER] [--work-dir DIR]
                                           Verify process host against portable OBS
  pack-bundle [--bundle ZIP]               Pack build/cache/setup/assets.bundle.zip
  build-setup [--profile release|dist] [--bundle ZIP] [--out EXE]
                                           Build setup exe and embed ASSETS_BUNDLE_ZIP
  update-games [--force]                   Check and refresh resources/data/games.json from Discord
  check-ui                                 Validate UI #include targets and JS syntax
  test-ui                                  Run opt-in headless Chrome/Edge UI smoke & footer layout tests
  check-ffmpeg                             Check downloads/ffmpeg-tools.zip against gyan.dev"
    );
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("Missing value for {flag}"))
}

fn parse_build_args(args: &[String], preset: Option<BuildKind>) -> Result<BuildKind, (i32, String)> {
    let mut kind = preset;
    let mut no_pause = false;
    for arg in args {
        if arg.eq_ignore_ascii_case("--no-pause") {
            no_pause = true;
        } else if arg.eq_ignore_ascii_case("--dev") {
            if kind.is_some() {
                return Err((2, "Pass only one of --dev and --release.".to_string()));
            }
            kind = Some(BuildKind::Dev);
        } else if arg.eq_ignore_ascii_case("--release") {
            if kind.is_some() {
                return Err((2, "Pass only one of --dev and --release.".to_string()));
            }
            kind = Some(BuildKind::Release);
        } else {
            return Err((
                2,
                format!(
                    "Unknown argument: {arg}\nUse --dev or --release, and --no-pause to skip the prompt and the pause."
                ),
            ));
        }
    }
    match kind {
        Some(k) => Ok(k),
        None if no_pause => Ok(BuildKind::Dev),
        None => pipeline::prompt_build_kind().map_err(|e| (1, e)),
    }
}

fn dispatch(args: &[String]) -> Result<(), (i32, String)> {
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        usage();
        return Err((2, String::new()));
    };
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        usage();
        return Ok(());
    }
    let rest = &args[1..];
    let layout = BuildLayout::discover().map_err(|e| (1, e))?;

    match cmd {
        "build" => {
            let kind = parse_build_args(rest, None)?;
            pipeline::run(&layout, kind).map_err(|e| (1, e))
        }
        "dev" => {
            let kind = parse_build_args(rest, Some(BuildKind::Dev))?;
            pipeline::run(&layout, kind).map_err(|e| (1, e))
        }
        "release" => {
            let kind = parse_build_args(rest, Some(BuildKind::Release))?;
            pipeline::run(&layout, kind).map_err(|e| (1, e))
        }
        "sync-version" => sync_version::run(&layout).map(|_| ()).map_err(|e| (1, e)),
        "sync-shared" => sync_shared::run(&layout).map_err(|e| (1, e)),
        "i18n" => {
            let mut output: Option<PathBuf> = None;
            let mut dock: Option<PathBuf> = None;
            let mut seed_obs: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--output" => output = Some(PathBuf::from(next_arg(rest, &mut i, "--output").map_err(|e| (2, e))?)),
                    "--dock" => dock = Some(PathBuf::from(next_arg(rest, &mut i, "--dock").map_err(|e| (2, e))?)),
                    "--seed-obs" => seed_obs = Some(PathBuf::from(next_arg(rest, &mut i, "--seed-obs").map_err(|e| (2, e))?)),
                    other => return Err((2, format!("Unknown i18n option: {other}"))),
                }
                i += 1;
            }
            if let Some(ref dir) = seed_obs {
                i18n::seed_obs(&layout, dir).map_err(|e| (1, e))?;
            }
            i18n::compile_messages(&layout, output.as_deref()).map_err(|e| (1, e))?;
            if let Some(ref dir) = dock {
                i18n::write_dock_scripts(&layout, dir).map_err(|e| (1, e))?;
            }
            Ok(())
        }
        "build-helper" => {
            let mut profile = "release".to_string();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--profile" => profile = next_arg(rest, &mut i, "--profile").map_err(|e| (2, e))?,
                    other => return Err((2, format!("Unknown build-helper option: {other}"))),
                }
                i += 1;
            }
            build_helper::run(&layout, &profile).map_err(|e| (1, e))
        }
        "build-plugin" => {
            let mut work_dir: Option<PathBuf> = None;
            let mut out: Option<PathBuf> = None;
            let mut install = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--work-dir" => work_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--work-dir").map_err(|e| (2, e))?)),
                    "--out" => out = Some(PathBuf::from(next_arg(rest, &mut i, "--out").map_err(|e| (2, e))?)),
                    "--install" => install = true,
                    other => return Err((2, format!("Unknown build-plugin option: {other}"))),
                }
                i += 1;
            }
            plugins::replaykit::run(&layout, work_dir.as_deref(), out.as_deref(), install)
                .map_err(|e| (1, e))
        }
        "build-wca" => {
            let mut work_dir: Option<PathBuf> = None;
            let mut out_dir: Option<PathBuf> = None;
            let mut pristine = false;
            let mut force = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--work-dir" => work_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--work-dir").map_err(|e| (2, e))?)),
                    "--out-dir" => out_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--out-dir").map_err(|e| (2, e))?)),
                    "--pristine" => pristine = true,
                    "--force" => force = true,
                    other => return Err((2, format!("Unknown build-wca option: {other}"))),
                }
                i += 1;
            }
            plugins::win_capture_audio::run(
                &layout,
                work_dir.as_deref(),
                out_dir.as_deref(),
                pristine,
                force,
            )
            .map_err(|e| (1, e))
        }
        "build-input-overlay" => {
            let mut work_dir: Option<PathBuf> = None;
            let mut out_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--work-dir" => work_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--work-dir").map_err(|e| (2, e))?)),
                    "--out-dir" => out_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--out-dir").map_err(|e| (2, e))?)),
                    other => return Err((2, format!("Unknown build-input-overlay option: {other}"))),
                }
                i += 1;
            }
            plugins::input_overlay::run(&layout, work_dir.as_deref(), out_dir.as_deref())
                .map_err(|e| (1, e))
        }
        "build-share-window" => {
            let mut profile = "release".to_string();
            let mut out_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--profile" => profile = next_arg(rest, &mut i, "--profile").map_err(|e| (2, e))?,
                    "--out-dir" => out_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--out-dir").map_err(|e| (2, e))?)),
                    other => return Err((2, format!("Unknown build-share-window option: {other}"))),
                }
                i += 1;
            }
            share_window::run(&layout, &profile, out_dir.as_deref()).map_err(|e| (1, e))
        }
        "verify-obs" => verify_obs::run(&layout).map_err(|e| (1, e)),
        "build-process-host" => {
            let mut version: Option<String> = None;
            let mut work_dir: Option<PathBuf> = None;
            let mut out_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--version" => version = Some(next_arg(rest, &mut i, "--version").map_err(|e| (2, e))?),
                    "--work-dir" => work_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--work-dir").map_err(|e| (2, e))?)),
                    "--out-dir" => out_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--out-dir").map_err(|e| (2, e))?)),
                    other => return Err((2, format!("Unknown build-process-host option: {other}"))),
                }
                i += 1;
            }
            process_host::build(
                &layout,
                version.as_deref(),
                work_dir.as_deref(),
                out_dir.as_deref(),
            )
            .map_err(|e| (1, e))
        }
        "verify-process-host" => {
            let mut version: Option<String> = None;
            let mut work_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--version" => version = Some(next_arg(rest, &mut i, "--version").map_err(|e| (2, e))?),
                    "--work-dir" => work_dir = Some(PathBuf::from(next_arg(rest, &mut i, "--work-dir").map_err(|e| (2, e))?)),
                    other => return Err((2, format!("Unknown verify-process-host option: {other}"))),
                }
                i += 1;
            }
            process_host::verify_versions(&layout, version.as_deref(), work_dir.as_deref())
                .map_err(|e| (1, e))
        }
        "pack-bundle" => {
            let mut bundle: Option<PathBuf> = None;
            let mut release_mode = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--bundle" => bundle = Some(PathBuf::from(next_arg(rest, &mut i, "--bundle").map_err(|e| (2, e))?)),
                    "--release" => release_mode = true,
                    other => return Err((2, format!("Unknown pack-bundle option: {other}"))),
                }
                i += 1;
            }
            pack_bundle::run(&layout, bundle.as_deref(), release_mode).map_err(|e| (1, e))
        }
        "build-setup" => {
            let mut profile = "release".to_string();
            let mut bundle = layout.cache.join("setup/assets.bundle.zip");
            let mut out = layout.cache.join("setup/publish/OBSReplayKit.exe");
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--profile" => profile = next_arg(rest, &mut i, "--profile").map_err(|e| (2, e))?,
                    "--bundle" => bundle = PathBuf::from(next_arg(rest, &mut i, "--bundle").map_err(|e| (2, e))?),
                    "--out" => out = PathBuf::from(next_arg(rest, &mut i, "--out").map_err(|e| (2, e))?),
                    other => return Err((2, format!("Unknown build-setup option: {other}"))),
                }
                i += 1;
            }
            build_setup::run(&layout, &profile, &bundle, &out).map_err(|e| (1, e))
        }
        "update-games" => {
            let mut force = false;
            for arg in rest {
                if arg == "--force" {
                    force = true;
                } else {
                    return Err((2, format!("Unknown update-games option: {arg}")));
                }
            }
            update_games::update(&layout, force).map(|_| ()).map_err(|e| (1, e))
        }
        "check-ui" => check_ui::run(&layout).map_err(|e| (1, e)),
        "test-ui" => test_ui::run(&layout).map_err(|e| (1, e)),
        "check-ffmpeg" => {
            check_ffmpeg::run(&layout);
            Ok(())
        }
        other => {
            usage();
            Err((2, format!("Unknown xtask command: {other}")))
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, msg)) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            ExitCode::from(code as u8)
        }
    }
}
