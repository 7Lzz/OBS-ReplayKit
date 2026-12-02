// builds ReplayKitShare.exe, the share window that outlives obs, with cmake/ninja from the vs build tools into build/payload/share-window/

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, copy_file_creating_parents,
    is_output_current, remove_work_dir,
};
use crate::sync_shared;
use crate::sync_version;
use crate::vs::{apply_vs_env, run_streaming};

pub fn run(
    layout: &BuildLayout,
    work_dir_override: Option<&Path>,
    out_dir_override: Option<&Path>,
) -> Result<(), String> {
    let share_src = layout.kit_root.join("apps/share-window");
    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.native.join("share-window"));
    assert_build_path(&work_dir)?;

    // writes share_window_values.hpp, the names the window shares with the plugin and the helper
    sync_shared::run(layout)?;

    let out_dir = out_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.payload.join("share-window"));
    let out_exe = out_dir.join("ReplayKitShare.exe");
    assert_build_path(&out_exe)?;

    let icon_dir = layout.kit_root.join("resources/icons");
    let motion = layout.kit_root.join("ui/partials/_share-motion.html");
    let swirl = icon_dir.join("share/obs-swirl-mask.png");
    let version = sync_version::read_version(layout)?;

    // the version is stamped when the window is built but is no input, since an update ends a running window whose exe changed and a release that leaves the window alone should keep the stream
    let mut inputs = collect_files_recursive(&share_src)?;
    inputs.push(layout.generated.join("share_window_values.hpp"));
    inputs.push(motion.clone());
    inputs.push(swirl);
    inputs.push(icon_dir.join("replaykit.ico"));

    if is_output_current(&out_exe, &inputs) {
        println!("Current: {}", out_exe.display());
        return Ok(());
    }

    let build_dir = work_dir.join("build");
    remove_work_dir(&work_dir, &build_dir)?;
    fs::create_dir_all(&build_dir)
        .map_err(|e| format!("Could not create {}: {e}", build_dir.display()))?;

    let mut cfg = Command::new("cmake");
    apply_vs_env(&mut cfg)?;
    cfg.current_dir(&build_dir)
        .args([
            "-G",
            "Ninja",
            "-DCMAKE_BUILD_TYPE=Release",
            &format!("-DREPLAYKIT_GENERATED_DIR={}", layout.generated.display()),
            &format!("-DREPLAYKIT_VERSION={version}"),
            &format!("-DREPLAYKIT_ICON_DIR={}", icon_dir.display()),
            &format!("-DREPLAYKIT_SHARE_MOTION={}", motion.display()),
        ])
        .arg(&share_src);
    run_streaming(&mut cfg, "share window cmake configure failed")?;

    let mut build = Command::new("cmake");
    apply_vs_env(&mut build)?;
    build
        .current_dir(&build_dir)
        .args(["--build", ".", "--config", "Release"]);
    run_streaming(&mut build, "share window build failed")?;

    let built_exe = build_dir.join("ReplayKitShare.exe");
    if !built_exe.is_file() {
        return Err(format!(
            "share window build left no exe at {}",
            built_exe.display()
        ));
    }
    copy_file_creating_parents(&built_exe, &out_exe)?;
    println!("bundled -> {}", out_exe.display());
    Ok(())
}
