// builds input-overlay from its pinned upstream source release against the oldest obs line of config/obs-versions.json

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::http;
use crate::layout::{
    BuildLayout, assert_build_path, collect_files_recursive, copy_file_creating_parents,
    is_output_current, normalize_path, path_is_inside, remove_work_dir, sha256_file_lower,
};
use crate::obs_versions::{get_build_line, get_obs_sdk};
use crate::vs::{apply_vs_env, run_streaming};

const VERSION: &str = "5.1.3";
const SOURCE_SHA256: &str = "944151409f22b9cf2c3ea9b85514000d6c5c6d237f3dd4ab2bbf8781951adb99";

pub fn run(
    layout: &BuildLayout,
    work_dir_override: Option<&Path>,
    out_dir_override: Option<&Path>,
) -> Result<(), String> {
    let io_root = layout.kit_root.join("plugins/input-overlay");
    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.native.join("plugins"));
    assert_build_path(&work_dir)?;

    let out_dir = normalize_path(
        &out_dir_override
            .map(PathBuf::from)
            .unwrap_or_else(|| layout.plugins.join("input-overlay")),
    );
    assert_build_path(&out_dir)?;
    let out_dll = out_dir.join("input-overlay.dll");

    let required = ["input-overlay.dll", "SDL3.dll", "uiohook.dll", "data\\LICENSE"];
    let inputs = [
        io_root.join("CMakeLists.txt"),
        layout.obs_versions_manifest.clone(),
    ];
    if required.iter().all(|f| out_dir.join(f).is_file()) && is_output_current(&out_dll, &inputs) {
        println!("Current: {}", out_dir.display());
        return Ok(());
    }

    fs::create_dir_all(&work_dir)
        .map_err(|e| format!("Could not create {}: {e}", work_dir.display()))?;
    let tarball = work_dir.join(format!("input-overlay-{VERSION}-source.tar.xz"));
    let mut hash = if tarball.is_file() {
        sha256_file_lower(&tarball)?
    } else {
        String::new()
    };
    if hash != SOURCE_SHA256 {
        let source_url = format!(
            "https://github.com/univrsal/input-overlay/releases/download/{VERSION}/input-overlay-{VERSION}-source.tar.xz"
        );
        println!("downloading input-overlay {VERSION} source...");
        http::download_to_file(&source_url, &tarball)?;
        hash = sha256_file_lower(&tarball)?;
        if hash != SOURCE_SHA256 {
            let _ = fs::remove_file(&tarball);
            return Err(format!(
                "The input-overlay {VERSION} source does not match its published checksum (sha256 {hash})."
            ));
        }
    }

    // a fresh tree every build, so the build always starts from the published source and nothing else
    let src_root = work_dir.join("input-overlay-src");
    remove_work_dir(&work_dir, &src_root)?;
    fs::create_dir_all(&src_root)
        .map_err(|e| format!("Could not create {}: {e}", src_root.display()))?;
    let tar_exe = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string()))
        .join(r"System32\tar.exe");
    for attempt in 1..=2 {
        let out = Command::new(&tar_exe)
            .arg("-xf")
            .arg(&tarball)
            .arg("-C")
            .arg(&src_root)
            .arg("--exclude")
            .arg(format!("input-overlay-{VERSION}-source/build-aux"))
            .output()
            .map_err(|e| format!("Could not run tar.exe: {e}"))?;
        if out.status.success() {
            break;
        }
        if attempt == 2 {
            return Err(format!(
                "The input-overlay source could not be unpacked: {}",
                String::from_utf8_lossy(&out.stderr).trim_end()
            ));
        }
        thread::sleep(Duration::from_secs(3));
        remove_work_dir(&work_dir, &src_root)?;
        fs::create_dir_all(&src_root)
            .map_err(|e| format!("Could not create {}: {e}", src_root.display()))?;
    }

    let src = src_root.join(format!("input-overlay-{VERSION}-source"));
    if !src.join("src/util/overlay.cpp").is_file() {
        return Err("The input-overlay source is not laid out as expected.".to_string());
    }

    let line = get_build_line(layout)?;
    let sdk = get_obs_sdk(layout, &line, &work_dir)?;
    println!("building input-overlay {VERSION} against OBS {}", sdk.version);

    let build_dir = work_dir.join("input-overlay-build");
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
            &format!("-DIO_SRC={}", src.to_string_lossy().replace('\\', "/")),
            &format!("-DIO_VERSION={VERSION}"),
            &format!("-DOBS_HEADERS_DIR={}", sdk.headers.display()),
            &format!("-DOBS_IMPLIB_DIR={}", sdk.implibs.display()),
        ])
        .arg(&io_root);
    run_streaming(&mut cfg, "cmake configure failed")?;

    let mut build = Command::new("cmake");
    apply_vs_env(&mut build)?;
    build
        .current_dir(&build_dir)
        .args(["--build", ".", "--config", "Release"]);
    run_streaming(&mut build, "build failed")?;

    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    files.insert("uiohook.dll".to_string(), build_dir.join("uiohook.dll"));
    files.insert(
        "SDL3.dll".to_string(),
        src.join("deps/sdl3/bin/x64/SDL3.dll"),
    );
    files.insert("data/LICENSE".to_string(), src.join("LICENSE"));
    let data_dir = normalize_path(&src.join("data"));
    for file in collect_files_recursive(&data_dir)? {
        let rel = normalize_path(&file)
            .strip_prefix(&data_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        files.insert(format!("data/{rel}"), file);
    }
    files.insert(
        "input-overlay.dll".to_string(),
        build_dir.join("input-overlay.dll"),
    );

    for path in files.values() {
        if !path.is_file() {
            return Err(format!("The input-overlay build is missing {}", path.display()));
        }
    }

    if !path_is_inside(&layout.plugins, &out_dir) {
        return Err(format!(
            "Refusing to write input-overlay outside the plugin payload: {}",
            out_dir.display()
        ));
    }
    let temporary = PathBuf::from(format!("{}.tmp", out_dir.display()));
    remove_work_dir(&layout.plugins, &temporary)?;
    for (name, src_path) in &files {
        let target = temporary.join(name.replace('/', "\\"));
        copy_file_creating_parents(src_path, &target)?;
    }
    remove_work_dir(&layout.plugins, &out_dir)?;
    fs::rename(&temporary, &out_dir)
        .map_err(|e| format!("Could not move staged input-overlay into {}: {e}", out_dir.display()))?;

    // touch input-overlay.dll last so its mtime reflects the completed staging
    if let Ok(f) = OpenOptions::new().write(true).open(&out_dll) {
        let _ = f.set_modified(SystemTime::now());
    }
    println!("bundled -> {} ({} files)", out_dir.display(), files.len());
    Ok(())
}
