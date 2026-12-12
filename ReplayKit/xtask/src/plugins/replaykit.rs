// builds replaykit.dll against the oldest obs line of config/obs-versions.json with cmake/ninja from vs build tools

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::layout::{
    BuildLayout, BuildStamp, assert_build_path, collect_files_recursive,
    copy_file_creating_parents, fingerprint_files, remove_work_dir,
};
use crate::obs_versions::{get_build_line, get_obs_sdk};
use crate::sync_shared;
use crate::vs::{apply_vs_env, run_streaming};

fn install_built_plugin(built_dll: &Path) -> Result<(), String> {
    let root = Path::new(r"C:\ProgramData\obs-studio\plugins\replaykit");
    let dest = if root.join("replaykit.dll").is_file() {
        root.join("replaykit.dll")
    } else {
        root.join(r"bin\64bit\replaykit.dll")
    };
    copy_file_creating_parents(built_dll, &dest)?;
    println!("installed -> {} (restart OBS to load it)", dest.display());
    Ok(())
}

pub fn run(
    layout: &BuildLayout,
    work_dir_override: Option<&Path>,
    out_path_override: Option<&Path>,
    install_after_build: bool,
) -> Result<(), String> {
    let plugin_src = layout.kit_root.join("plugins/replaykit");
    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.native.join("plugins"));
    assert_build_path(&work_dir)?;

    sync_shared::run(layout)?;

    let out_path = out_path_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.plugins.join("replaykit.dll"));
    assert_build_path(&out_path)?;

    let mut inputs = collect_files_recursive(&plugin_src.join("src"))?;
    inputs.extend([
        plugin_src.join("CMakeLists.txt"),
        plugin_src.join("third_party/obs-browser/browser-panel.hpp"),
        layout.kit_root.join("apps/share-window/protocol/share_protocol.hpp"),
        layout.generated.join("share_window_values.hpp"),
        layout.generated.join("core/shared_values.hpp"),
        layout.generated.join("obs_audio_group.hpp"),
        layout.generated.join("replaykit_folder.hpp"),
        layout.obs_versions_manifest.clone(),
        layout.kit_root.join("xtask/src/plugins/replaykit.rs"),
    ]);

    let build_stamp_path = work_dir.join("plugin-build.json");
    let input_hash = fingerprint_files(&inputs)?;
    let output_hash = if out_path.is_file() {
        fingerprint_files(std::slice::from_ref(&out_path))?
    } else {
        String::new()
    };

    if build_stamp_path.is_file()
        && out_path.is_file()
        && let Ok(raw) = fs::read_to_string(&build_stamp_path)
        && let Ok(stamp) = serde_json::from_str::<BuildStamp>(&raw)
        && stamp.inputs == input_hash
        && stamp.outputs == output_hash
    {
        let len = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        let kb = len.div_ceil(1024);
        println!();
        println!("Current: {}  ({kb} KB)", out_path.display());
        if install_after_build {
            install_built_plugin(&out_path)?;
        }
        return Ok(());
    }

    let line = get_build_line(layout)?;
    let sdk = get_obs_sdk(layout, &line, &work_dir)?;
    println!("building against OBS {}", sdk.version);

    let build_dir = work_dir.join("build");
    let stamp_path = build_dir.join("configure-stamp.txt");
    let configure_stamp = format!(
        "obs={}\nqt={}\ngen={}\nhdr={}\nimp={}\nsrc={}\n",
        sdk.version,
        sdk.qt.display(),
        layout.generated.display(),
        sdk.headers.display(),
        sdk.implibs.display(),
        plugin_src.display(),
    );
    let existing_stamp = fs::read_to_string(&stamp_path).unwrap_or_default();
    let needs_configure = !build_dir.join("build.ninja").is_file()
        || !build_dir.join("CMakeCache.txt").is_file()
        || existing_stamp != configure_stamp;

    if needs_configure {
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
                &format!("-DCMAKE_PREFIX_PATH={}", sdk.qt.display()),
                &format!("-DREPLAYKIT_GENERATED_DIR={}", layout.generated.display()),
                &format!("-DOBS_HEADERS_DIR={}", sdk.headers.display()),
                &format!("-DOBS_IMPLIB_DIR={}", sdk.implibs.display()),
            ])
            .arg(&plugin_src);
        run_streaming(&mut cfg, "cmake configure failed")?;

        fs::write(&stamp_path, &configure_stamp)
            .map_err(|e| format!("Could not write {}: {e}", stamp_path.display()))?;
    }

    let mut build = Command::new("cmake");
    apply_vs_env(&mut build)?;
    build
        .current_dir(&build_dir)
        .args(["--build", ".", "--config", "Release"]);
    run_streaming(&mut build, "build failed")?;

    let built_dll = build_dir.join("replaykit.dll");
    println!("BUILD OK -> {}", built_dll.display());

    copy_file_creating_parents(&built_dll, &out_path)?;
    println!("bundled -> {}", out_path.display());

    let new_output_hash = fingerprint_files(std::slice::from_ref(&out_path))?;
    let stamp = BuildStamp {
        inputs: input_hash,
        outputs: new_output_hash,
    };
    if let Ok(json) = serde_json::to_string_pretty(&stamp) {
        let _ = fs::write(&build_stamp_path, json);
    }

    if install_after_build {
        install_built_plugin(&built_dll)?;
    }
    Ok(())
}
