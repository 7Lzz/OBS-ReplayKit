// builds, verifies, and stages the OBS role host (replaykit-host\obs64.exe + patched obs-browser.dll + obs-browser-role.dll) for every supported OBS line

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use replaykit_shared::values as v;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::JobObjects::IsProcessInJob;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::layout::{
    BuildLayout, assert_build_path, copy_file_creating_parents, copy_file_to_dir, normalize_path,
    path_is_inside, remove_work_dir, sha256_file_lower, sha256_file_upper, to_wide_null,
};
use crate::obs_versions::{
    ObsLine, get_obs_binaries, host_component_paths, portable_zip_path, read_obs_versions,
};
use crate::sync_shared;
use crate::vs::{run_capture_stdout, run_streaming};
use crate::zip_util::{extract_zip_to_dir, hash_zip_entry_upper};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostFileEntry {
    #[serde(rename = "Path")]
    pub path: String,
    #[serde(rename = "Sha256")]
    pub sha256: String,
    #[serde(rename = "OriginalSha256")]
    pub original_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostManifest {
    #[serde(rename = "ObsVersion")]
    pub obs_version: String,
    #[serde(rename = "ObsRevision")]
    pub obs_revision: String,
    #[serde(rename = "BrowserRevision")]
    pub browser_revision: String,
    #[serde(rename = "Inputs")]
    pub inputs: String,
    #[serde(rename = "Files")]
    pub files: Vec<HostFileEntry>,
}

fn select_lines(layout: &BuildLayout, version: Option<&str>) -> Result<Vec<ObsLine>, String> {
    let lines = read_obs_versions(layout)?.lines;
    let Some(ver) = version else {
        return Ok(lines);
    };
    let filtered: Vec<ObsLine> = lines.into_iter().filter(|l| l.tested == ver).collect();
    if filtered.len() != 1 {
        return Err("The requested host version is not in obs-versions.json.".to_string());
    }
    Ok(filtered)
}

fn replace_source(source_root: &Path, relative: &str, before: &str, after: &str) -> Result<(), String> {
    let before = before.replace("\r\n", "\n");
    let after = after.replace("\r\n", "\n");
    let path = source_root.join(relative);
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?
        .replace("\r\n", "\n");
    if text.contains(&after) {
        return Ok(());
    }
    if !text.contains(&before) {
        return Err(format!("Unsupported source layout: {relative}"));
    }
    let updated = text.replace(&before, &after);
    fs::write(&path, updated.as_bytes())
        .map_err(|e| format!("Could not write {}: {e}", path.display()))
}

/// patches a checked-out obs-studio tree to build replaykit-host, obs-browser.dll, and obs-browser-role.dll (1:1 with apps/process-host/prepare.ps1)
fn prepare_obs_source(source: &Path) -> Result<(), String> {
    replace_source(
        source,
        "cmake/windows/architecture.cmake",
        "if(OBS_PARENT_ARCHITECTURE STREQUAL ARM64)",
        "if(FALSE) # Reuse installed capture plugins; no child architecture build.",
    )?;
    replace_source(
        source,
        "cmake/windows/architecture.cmake",
        "elseif(OBS_PARENT_ARCHITECTURE STREQUAL x64)",
        "elseif(FALSE) # Reuse installed capture plugins; no child architecture build.",
    )?;
    replace_source(
        source,
        "CMakeLists.txt",
        "add_subdirectory(plugins)",
        "add_subdirectory(plugins/obs-websocket)\nadd_subdirectory(plugins/obs-browser)",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/cmake/os-windows.cmake",
        "add_executable(obs-browser-helper WIN32 EXCLUDE_FROM_ALL)",
        "add_library(obs-browser-helper SHARED EXCLUDE_FROM_ALL)",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/cmake/os-windows.cmake",
        "add_executable(OBS::browser-helper ALIAS obs-browser-helper)",
        "add_library(OBS::browser-helper ALIAS obs-browser-helper)",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/cmake/os-windows.cmake",
        "OUTPUT_NAME obs-browser-page)",
        "OUTPUT_NAME obs-browser-role)",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/obs-browser-page/obs-browser-page-main.cpp",
        "int CALLBACK WinMain(HINSTANCE, HINSTANCE, LPSTR, int)",
        "extern \"C\" __declspec(dllexport) int RunBrowser(HINSTANCE)",
    )?;

    let browser_path = source.join("plugins/obs-browser/obs-browser-plugin.cpp");
    let browser = fs::read_to_string(&browser_path)
        .map_err(|e| format!("Could not read {}: {e}", browser_path.display()))?;
    if !browser.contains("role_path = role_path.substr") {
        replace_source(
            source,
            "plugins/obs-browser/obs-browser-plugin.cpp",
            "CefString(&settings.browser_subprocess_path) = abs_path;",
            r#"wchar_t host_path[32768];
    DWORD host_length = GetModuleFileNameW(nullptr, host_path, 32768);
    if (!host_length || host_length >= 32768) { bfree(abs_path); return; }
    CefString(&settings.browser_subprocess_path) = std::wstring(host_path, host_length);
    std::string resource_path = obs_get_module_binary_path(obs_current_module());
    resource_path = resource_path.substr(0, resource_path.find_last_of('/') + 1);
    CefString(&settings.resources_dir_path) = resource_path;
    CefString(&settings.locales_dir_path) = resource_path + "locales";"#,
        )?;
        replace_source(
            source,
            "plugins/obs-browser/obs-browser-plugin.cpp",
            "CefString(&settings.browser_subprocess_path) = std::wstring(host_path, host_length);",
            r#"std::wstring role_path(host_path, host_length);
    role_path = role_path.substr(0, role_path.find_last_of(L"\\/") + 1) + L"replaykit-host\\obs64.exe";
    wchar_t *page_path = nullptr;
    os_utf8_to_wcs_ptr(abs_path, 0, &page_path);
    std::filesystem::path role_dll = std::filesystem::path(page_path ? page_path : L"").replace_filename(L"obs-browser-role.dll");
    bfree(page_path);
    // antivirus can quarantine or block the role host or its browser role, or stop the host after it started, so the host is used only when no stop of these same files was saved and a check run of it succeeds; the stock obs-browser-page.exe beside this dll runs the pages otherwise
    bool role_ready = false;
    std::string role_stamp = ReplayKitRoleStamp(role_path, role_dll.wstring());
    if (role_stamp.empty()) {
        blog(LOG_WARNING, "[obs-browser]: The ReplayKit browser role host is missing.");
    } else if (ReplayKitReadStopped() == role_stamp) {
        blog(LOG_WARNING, "[obs-browser]: The ReplayKit browser role host was stopped in an earlier session.");
    } else {
        std::wstring check = L"\"" + role_path + L"\" --host-check";
        STARTUPINFOW startup = {sizeof(startup)};
        PROCESS_INFORMATION process = {};
        if (CreateProcessW(role_path.c_str(), check.data(), nullptr, nullptr, FALSE, CREATE_NO_WINDOW, nullptr, nullptr, &startup, &process)) {
            DWORD code = 1;
            if (WaitForSingleObject(process.hProcess, 10000) == WAIT_OBJECT_0) GetExitCodeProcess(process.hProcess, &code);
            else TerminateProcess(process.hProcess, 1);
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
            role_ready = code == 0;
            if (!role_ready) blog(LOG_WARNING, "[obs-browser]: The ReplayKit browser role host failed its check (exit code %lu).", code);
        } else {
            DWORD error = GetLastError();
            blog(LOG_WARNING, "[obs-browser]: The ReplayKit browser role host could not start (Windows error %lu).", error);
        }
    }
    if (role_ready) {
        replaykit_role_stamp = role_stamp;
        CefString(&settings.browser_subprocess_path) = role_path;
    } else {
        replaykit_role_stamp.clear();
        blog(LOG_WARNING, "[obs-browser]: Running the browser pages in obs-browser-page.exe instead of the ReplayKit browser role host.");
        CefString(&settings.browser_subprocess_path) = abs_path;
    }"#,
        )?;
    }

    replace_source(
        source,
        "plugins/obs-browser/obs-browser-plugin.cpp",
        "static void BrowserInit(void)\n{",
        r#"#include <replaykit_folder.hpp>
#include <filesystem>
#include <fstream>

// the sizes and write times of the role host exe and its browser role, so a stop saved for one build of them never holds back another
static std::string ReplayKitRoleStamp(const std::wstring &host, const std::wstring &role)
{
    std::string stamp;
    for (const std::wstring *path : {&host, &role}) {
        WIN32_FILE_ATTRIBUTE_DATA data;
        if (!GetFileAttributesExW(path->c_str(), GetFileExInfoStandard, &data) || (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY))
            return {};
        stamp += std::to_string((uint64_t(data.nFileSizeHigh) << 32) | data.nFileSizeLow) + ":" +
                 std::to_string((uint64_t(data.ftLastWriteTime.dwHighDateTime) << 32) | data.ftLastWriteTime.dwLowDateTime) + ";";
    }
    return stamp;
}

static std::filesystem::path ReplayKitStoppedPath()
{
    wchar_t appdata[32768];
    DWORD length = GetEnvironmentVariableW(L"APPDATA", appdata, 32768);
    if (!length || length >= 32768) return {};
    return std::filesystem::path(std::wstring(appdata, length)) / L"obs-studio" / kReplayKitFolder / kStateFolder / kRoleHostStoppedFile;
}

static std::string ReplayKitReadStopped()
{
    std::ifstream file(ReplayKitStoppedPath(), std::ios::binary);
    std::string stamp;
    std::getline(file, stamp);
    return stamp;
}

// the stamp of the role host the pages run in this session, empty while they run in obs-browser-page.exe; set and read on the cef thread only
static std::string replaykit_role_stamp;
static bool replaykit_role_stop_saved = false;
static int replaykit_role_ended = 0;

// cef takes the subprocess path once per obs session, so a host that antivirus stops after it started is saved here and the next start runs the pages in obs-browser-page.exe; chromium reports a process ended from outside with any code but 1 as crashed, so an ended page process only counts once a second one ends in the session (one page crashing by itself ends one), while a host windows refuses to start again counts at once, and running out of memory never does
void ReplayKitRoleHostStopped(cef_termination_status_t status)
{
    if (replaykit_role_stamp.empty() || replaykit_role_stop_saved) return;
    if (status == TS_PROCESS_CRASHED || status == TS_PROCESS_WAS_KILLED || status == TS_ABNORMAL_TERMINATION) {
        if (++replaykit_role_ended < 2) return;
    } else if (status != TS_LAUNCH_FAILED && status != TS_INTEGRITY_FAILURE) {
        return;
    }
    replaykit_role_stop_saved = true;
    std::ofstream file(ReplayKitStoppedPath(), std::ios::binary | std::ios::trunc);
    file << replaykit_role_stamp;
    file.close();
    if (file) blog(LOG_WARNING, "[obs-browser]: A page process of the ReplayKit browser role host was stopped (status %d), so the next start of OBS runs the pages in obs-browser-page.exe.", int(status));
    else blog(LOG_ERROR, "[obs-browser]: A page process of the ReplayKit browser role host was stopped (status %d) and the stop could not be saved.", int(status));
}

static void BrowserInit(void)
{"#,
    )?;

    // the browser sources and the docks have their own cef clients, and both report a page process that stopped
    replace_source(
        source,
        "plugins/obs-browser/browser-client.cpp",
        "void BrowserClient::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus\n#if CHROME_VERSION_BUILD >= 6367\n\t\t\t\t\t      ,\n\t\t\t\t\t      int, const CefString &error_string\n#endif\n)\n{\n",
        "void ReplayKitRoleHostStopped(cef_termination_status_t status);\n\nvoid BrowserClient::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus status\n#if CHROME_VERSION_BUILD >= 6367\n\t\t\t\t\t      ,\n\t\t\t\t\t      int, const CefString &error_string\n#endif\n)\n{\n\tReplayKitRoleHostStopped(status);\n",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/panel/browser-panel-client.hpp",
        "\tvirtual void OnAfterCreated(CefRefPtr<CefBrowser> browser) override;",
        "\tvirtual void OnRenderProcessTerminated(CefRefPtr<CefBrowser> browser, TerminationStatus status, int error_code, const CefString &error_string) override;\n\tvirtual void OnAfterCreated(CefRefPtr<CefBrowser> browser) override;",
    )?;
    replace_source(
        source,
        "plugins/obs-browser/panel/browser-panel-client.cpp",
        "#include \"browser-panel-client.hpp\"",
        "#include \"browser-panel-client.hpp\"\n\nvoid ReplayKitRoleHostStopped(cef_termination_status_t status);\n\nvoid QCefBrowserClient::OnRenderProcessTerminated(CefRefPtr<CefBrowser>, TerminationStatus status, int, const CefString &)\n{\n\tReplayKitRoleHostStopped(status);\n}",
    )?;

    let root = source.join("CMakeLists.txt");
    let hook = "include(\"${REPLAYKIT_HOST_DIR}/host.cmake\")";
    let root_text = fs::read_to_string(&root)
        .map_err(|e| format!("Could not read {}: {e}", root.display()))?;
    if !root_text.contains(hook) {
        fs::write(&root, format!("{root_text}\n{hook}\n").as_bytes())
            .map_err(|e| format!("Could not write {}: {e}", root.display()))?;
    }
    Ok(())
}

pub fn build(
    layout: &BuildLayout,
    version_filter: Option<&str>,
    work_dir_override: Option<&Path>,
    out_dir_override: Option<&Path>,
) -> Result<(), String> {
    let host_dir = layout.kit_root.join("apps/process-host");
    sync_shared::run(layout)?;

    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.native.join("process-host"));
    let out_dir = out_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.payload.join("process-host"));
    assert_build_path(&work_dir)?;
    assert_build_path(&out_dir)?;

    let lines = select_lines(layout, version_filter)?;
    let config = "Release";

    let mut host_inputs: Vec<PathBuf> = vec![
        host_dir.join("Cargo.toml"),
        layout.kit_root.join("Cargo.toml"),
        layout.kit_root.join("Cargo.lock"),
        host_dir.join("build.rs"),
        host_dir.join("src/main.rs"),
        host_dir.join("host.cmake"),
        host_dir.join("host.manifest"),
        layout.kit_root.join("shared/src/values.rs"),
        layout.kit_root.join("shared/src/win32_common.rs"),
        layout.generated.join("replaykit_folder.hpp"),
        layout.generated.join("obs_audio_group.hpp"),
        layout.obs_versions_manifest.clone(),
        layout.kit_root.join("xtask/src/process_host.rs"),
    ];
    host_inputs.sort();

    let mut fp_parts = Vec::with_capacity(host_inputs.len());
    for p in &host_inputs {
        let name = p
            .strip_prefix(&layout.kit_root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        let hash = sha256_file_upper(p)?;
        fp_parts.push(format!("{name}:{hash}"));
    }
    let fingerprint = fp_parts.join("|");

    for line in lines {
        let version = &line.tested;
        let output = out_dir.join(version);
        let manifest_path = output.join("manifest.json");
        let [host_path, browser_path, role_path] = host_component_paths(&line);
        let role_rel = if line.plugin_layout == "modern" {
            "../../../core/obs-browser/obs-browser-role.dll"
        } else {
            "../../../obs-plugins/64bit/obs-browser-role.dll"
        };
        let rust_host_exe = layout
            .cache
            .join("rust/target/x86_64-pc-windows-msvc/release/obs64.exe");
        let file_map: Vec<(String, PathBuf)> = vec![
            (host_path.clone(), rust_host_exe.clone()),
            (
                browser_path.clone(),
                work_dir
                    .join(format!("build-{version}"))
                    .join(format!("plugins/obs-browser/{config}/obs-browser.dll")),
            ),
            (
                role_path.clone(),
                work_dir
                    .join(format!("build-{version}"))
                    .join(format!("plugins/obs-browser/{config}/obs-browser-role.dll")),
            ),
        ];

        if manifest_path.is_file()
            && let Ok(raw) = fs::read_to_string(&manifest_path)
            && let Ok(cached) = serde_json::from_str::<HostManifest>(&raw)
        {
            let mut valid = cached.obs_version == *version
                && cached.inputs == fingerprint
                && cached.files.len() == file_map.len();
            if valid {
                for (relative, _) in &file_map {
                    let entries: Vec<&HostFileEntry> =
                        cached.files.iter().filter(|f| &f.path == relative).collect();
                    let leaf = relative.rsplit('/').next().unwrap();
                    let target = output.join(leaf);
                    if entries.len() != 1
                        || !target.is_file()
                        || sha256_file_upper(&target).ok().as_deref()
                            != Some(entries[0].sha256.as_str())
                    {
                        valid = false;
                        break;
                    }
                }
            }
            if valid {
                println!("OBS {version} process host is current.");
                continue;
            }
        }

        let source = work_dir.join(format!("obs-src-{version}"));
        fs::create_dir_all(&work_dir)
            .map_err(|e| format!("Could not create {}: {e}", work_dir.display()))?;
        if !source.join(".git").exists() {
            run_streaming(
                Command::new("git")
                    .args([
                        "clone",
                        "--depth",
                        "1",
                        "--branch",
                        version,
                        "--filter=blob:none",
                        "https://github.com/obsproject/obs-studio.git",
                    ])
                    .arg(&source),
                "OBS source checkout failed.",
            )?;
        }
        let revision = run_capture_stdout(
            Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(["rev-parse", "HEAD"]),
            "OBS source revision is unavailable.",
        )?
        .trim()
        .to_string();
        let expected = run_capture_stdout(
            Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(["rev-parse", &format!("refs/tags/{version}^{{}}")]),
            "The source checkout does not match the selected OBS release.",
        )?
        .trim()
        .to_string();
        if revision != expected {
            return Err(
                "The source checkout does not match the selected OBS release.".to_string(),
            );
        }
        run_streaming(
            Command::new("git").arg("-C").arg(&source).args([
                "submodule",
                "update",
                "--init",
                "--depth",
                "1",
                "plugins/obs-browser",
                "plugins/obs-websocket",
            ]),
            "OBS component checkout failed.",
        )?;
        // reset browser sources before patching so every build starts from release files
        run_streaming(
            Command::new("git")
                .arg("-C")
                .arg(source.join("plugins/obs-browser"))
                .args(["checkout", "--", "."]),
            "OBS browser source reset failed.",
        )?;
        prepare_obs_source(&source)?;

        let build_dir = work_dir.join(format!("build-{version}"));
        let modern = if line.plugin_layout == "modern" {
            "ON"
        } else {
            "OFF"
        };
        let vs_gen = crate::vs::detect_cmake_vs_generator()?;
        let cache_file = build_dir.join("CMakeCache.txt");
        if let Ok(cache) = fs::read_to_string(&cache_file) {
            let gen_ok = cache.lines().any(|l| l.trim() == format!("CMAKE_GENERATOR:INTERNAL={vs_gen}"));
            let plat_ok = cache.lines().any(|l| l.trim() == "CMAKE_GENERATOR_PLATFORM:INTERNAL=x64");
            if !gen_ok || !plat_ok {
                let _ = fs::remove_file(&cache_file);
                let _ = fs::remove_dir_all(build_dir.join("CMakeFiles"));
            }
        }
        run_streaming(
            Command::new("cmake").args([
                "-S",
                &source.to_string_lossy(),
                "-B",
                &build_dir.to_string_lossy(),
                "-G",
                vs_gen,
                "-A",
                "x64",
                "-DENABLE_BROWSER=ON",
                "-DENABLE_WEBSOCKET=OFF",
                "-DENABLE_SCRIPTING=ON",
                "-DCMAKE_COMPILE_WARNING_AS_ERROR=OFF",
                &format!("-DREPLAYKIT_MODERN_PLUGINS={modern}"),
                &format!(
                    "-DREPLAYKIT_HOST_DIR={}",
                    host_dir.to_string_lossy().replace('\\', "/")
                ),
                &format!(
                    "-DREPLAYKIT_GENERATED_DIR={}",
                    layout.generated.to_string_lossy().replace('\\', "/")
                ),
            ]),
            &format!("OBS {version} host configuration failed."),
        )?;
        run_streaming(
            Command::new("cmake").args([
                "--build",
                &build_dir.to_string_lossy(),
                "--config",
                config,
                "--target",
                "obs-browser",
                "obs-browser-helper",
                "--parallel",
                "8",
            ]),
            &format!("OBS {version} browser role build failed."),
        )?;

        let obs_icon = source.join("frontend/cmake/windows/obs-studio.ico");
        let mut cargo_cmd = Command::new("cargo");
        cargo_cmd
            .current_dir(&layout.kit_root)
            .args([
                "build",
                "--profile",
                "release",
                "--target",
                "x86_64-pc-windows-msvc",
                "-p",
                "replaykit-process-host",
            ])
            .env("RUSTFLAGS", "-C target-feature=+crt-static")
            .env("REPLAYKIT_OBS_HOST_VERSION", version)
            .env("REPLAYKIT_OBS_BROWSER_ROLE_PATH", role_rel);
        if obs_icon.is_file() {
            cargo_cmd.env("REPLAYKIT_OBS_ICON", &obs_icon);
        }
        run_streaming(
            &mut cargo_cmd,
            &format!("OBS {version} Rust process host build failed."),
        )?;

        let _ = get_obs_binaries(layout, &line)?;
        let archive_path = portable_zip_path(layout, &line)?;
        if sha256_file_lower(&archive_path)? != line.portable.sha256 {
            return Err("The cached official OBS archive changed.".to_string());
        }
        let browser_original_sha = hash_zip_entry_upper(&archive_path, &browser_path)?;

        fs::create_dir_all(&output)
            .map_err(|e| format!("Could not create {}: {e}", output.display()))?;
        let mut entries = Vec::with_capacity(file_map.len());
        for (relative, built_path) in &file_map {
            let leaf = relative.rsplit('/').next().unwrap();
            let target = output.join(leaf);
            copy_file_creating_parents(built_path, &target)?;
            entries.push(HostFileEntry {
                path: relative.clone(),
                sha256: sha256_file_upper(&target)?,
                original_sha256: if relative == &browser_path {
                    Some(browser_original_sha.clone())
                } else {
                    None
                },
            });
        }
        let browser_revision = run_capture_stdout(
            Command::new("git")
                .arg("-C")
                .arg(source.join("plugins/obs-browser"))
                .args(["rev-parse", "HEAD"]),
            "OBS browser revision is unavailable.",
        )?
        .trim()
        .to_string();

        let manifest = HostManifest {
            obs_version: version.clone(),
            obs_revision: revision,
            browser_revision,
            inputs: fingerprint.clone(),
            files: entries,
        };
        let manifest_json = serde_json::to_string_pretty(&manifest)
            .map_err(|e| format!("Could not serialize host manifest: {e}"))?;
        fs::write(&manifest_path, manifest_json.as_bytes())
            .map_err(|e| format!("Could not write {}: {e}", manifest_path.display()))?;
        println!("Built the OBS {version} shared host components: {}", output.display());
    }
    Ok(())
}

/// stages build/payload/process-host/<version>/ into the release bundle at the install paths their manifest names (1:1 with scripts/stage_process_host.ps1)
pub fn stage_into(layout: &BuildLayout, stage_dir: &Path) -> Result<(), String> {
    let source = layout.payload.join("process-host");
    let safe_rel_re = Regex::new(r"^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$").unwrap();
    let dot_seg_re = Regex::new(r"\.(?:/|$)").unwrap();

    for line in read_obs_versions(layout)?.lines {
        let version = &line.tested;
        let folder = source.join(version);
        assert_build_path(&folder)?;
        let manifest_path = folder.join("manifest.json");
        if !manifest_path.is_file() {
            return Err(format!(
                "Missing process host manifest: {}",
                manifest_path.display()
            ));
        }
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|e| format!("Could not read {}: {e}", manifest_path.display()))?;
        let manifest: HostManifest = serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid host manifest {}: {e}", manifest_path.display()))?;
        if manifest.obs_version != *version {
            return Err(format!(
                "The process host manifest in {version} is for OBS {}.",
                manifest.obs_version
            ));
        }
        let target_root = normalize_path(&stage_dir.join(version));
        let expected = host_component_paths(&line);
        if manifest.files.len() != expected.len() {
            return Err(format!(
                "The process host manifest for OBS {version} is incomplete."
            ));
        }
        let mut leaves = HashSet::new();
        for file in &manifest.files {
            let relative = &file.path;
            if !expected.iter().any(|e| e == relative) {
                return Err(format!("Unexpected process host path: {relative}"));
            }
            if !safe_rel_re.is_match(relative) || dot_seg_re.is_match(relative) {
                return Err(format!("Unsafe process host path: {relative}"));
            }
            let to = normalize_path(&target_root.join(relative.replace('/', "\\")));
            if !path_is_inside(&target_root, &to) {
                return Err(format!("Unsafe process host path: {relative}"));
            }
            let leaf = relative.rsplit('/').next().unwrap();
            if !leaves.insert(leaf.to_ascii_lowercase()) {
                return Err(format!("Two process host files share the name {leaf}"));
            }
            let from = folder.join(leaf);
            if !from.is_file() {
                return Err(format!("Missing process host file: {}", from.display()));
            }
            let digest = sha256_file_upper(&from)?;
            if digest != file.sha256 {
                return Err(format!(
                    "The process host file {leaf} does not match its manifest."
                ));
            }
            copy_file_creating_parents(&from, &to)?;
        }
        copy_file_creating_parents(&manifest_path, &target_root.join("manifest.json"))?;
    }
    Ok(())
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_role_process(
    image: &Path,
    args: &[&str],
    profile: &Path,
    roaming: &Path,
    redirect: bool,
) -> Result<Child, String> {
    let mut cmd = Command::new(image);
    cmd.args(args)
        .current_dir(image.parent().unwrap())
        .creation_flags(CREATE_NO_WINDOW)
        .env("APPDATA", roaming)
        .env("LOCALAPPDATA", profile.join("Local"))
        .env("ProgramData", profile.join("Local"))
        .env("USERPROFILE", profile)
        .env("TEMP", profile.join("Temp"))
        .env("TMP", profile.join("Temp"))
        .stdin(Stdio::null());
    if redirect {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    cmd.spawn()
        .map_err(|e| format!("Could not start {}: {e}", image.display()))
}

fn wait_with_timeout(
    mut child: Child,
    timeout: Duration,
    label: &str,
) -> Result<(i32, String, String), String> {
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(s) = child
            .try_wait()
            .map_err(|e| format!("Failed waiting for {label}: {e}"))?
        {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Verification did not finish: {label}"));
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), stdout, stderr))
}

fn verify_job_membership_for_image(expected_exe: &Path) -> Result<usize, String> {
    let want = normalize_path(expected_exe)
        .to_string_lossy()
        .to_ascii_lowercase();
    let snap = unsafe {
        CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("CreateToolhelp32Snapshot failed: {e}"))?
    };
    let mut found = 0usize;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let res = (|| -> Result<usize, String> {
        if unsafe { Process32FirstW(snap, &mut entry) }.is_err() {
            return Ok(0);
        }
        loop {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            if name.eq_ignore_ascii_case("obs64.exe")
                && let Ok(proc_handle) =
                    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, entry.th32ProcessID) }
            {
                let mut buf = vec![0u16; 32768];
                let mut len = buf.len() as u32;
                let ok = unsafe {
                    QueryFullProcessImageNameW(
                        proc_handle,
                        PROCESS_NAME_WIN32,
                        PWSTR(buf.as_mut_ptr()),
                        &mut len,
                    )
                };
                if ok.is_ok() {
                    let img = String::from_utf16_lossy(&buf[..len as usize]);
                    if normalize_path(Path::new(&img))
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        == want
                    {
                        let mut grouped = BOOL(0);
                        let job_ok =
                            unsafe { IsProcessInJob(proc_handle, Some(HANDLE::default()), &mut grouped) };
                        unsafe {
                            let _ = CloseHandle(proc_handle);
                        }
                        if job_ok.is_err() || !grouped.as_bool() {
                            return Err(
                                "An OBS browser process did not join a process group.".to_string(),
                            );
                        }
                        found += 1;
                        if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                            break;
                        }
                        continue;
                    }
                }
                unsafe {
                    let _ = CloseHandle(proc_handle);
                }
            }
            if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                break;
            }
        }
        Ok(found)
    })();
    unsafe {
        let _ = CloseHandle(snap);
    }
    res
}

fn read_file_version_string(path: &Path) -> Result<String, String> {
    let path_w = to_wide_null(&path.to_string_lossy());
    let mut dummy = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path_w.as_ptr()), Some(&mut dummy)) };
    if size == 0 {
        return Err(format!("Could not read version info of {}", path.display()));
    }
    let mut buf = vec![0u8; size as usize];
    unsafe {
        GetFileVersionInfoW(
            PCWSTR(path_w.as_ptr()),
            None,
            size,
            buf.as_mut_ptr().cast(),
        )
        .map_err(|e| format!("GetFileVersionInfoW failed for {}: {e}", path.display()))?;
    }

    // try StringFileInfo\FileVersion first (matches .NET FileVersionInfo.FileVersion)
    let trans_q = to_wide_null(r"\VarFileInfo\Translation");
    let mut trans_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut trans_len = 0u32;
    let has_trans = unsafe {
        VerQueryValueW(
            buf.as_ptr().cast(),
            PCWSTR(trans_q.as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        )
        .as_bool()
    };
    if has_trans && !trans_ptr.is_null() && trans_len >= 4 {
        let pair = unsafe { std::slice::from_raw_parts(trans_ptr as *const u16, 2) };
        let query = to_wide_null(&format!(
            "\\StringFileInfo\\{:04x}{:04x}\\FileVersion",
            pair[0], pair[1]
        ));
        let mut str_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut str_len = 0u32;
        if unsafe {
            VerQueryValueW(
                buf.as_ptr().cast(),
                PCWSTR(query.as_ptr()),
                &mut str_ptr,
                &mut str_len,
            )
            .as_bool()
        } && !str_ptr.is_null()
            && str_len > 0
        {
            let slice =
                unsafe { std::slice::from_raw_parts(str_ptr as *const u16, str_len as usize) };
            let trimmed = slice
                .iter()
                .position(|&c| c == 0)
                .map(|i| &slice[..i])
                .unwrap_or(slice);
            let s = String::from_utf16_lossy(trimmed).trim().to_string();
            if !s.is_empty() {
                return Ok(s);
            }
        }
    }

    // fall back to VS_FIXEDFILEINFO
    let root_q = to_wide_null("\\");
    let mut info_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut info_len = 0u32;
    if unsafe {
        VerQueryValueW(
            buf.as_ptr().cast(),
            PCWSTR(root_q.as_ptr()),
            &mut info_ptr,
            &mut info_len,
        )
        .as_bool()
    } && !info_ptr.is_null()
    {
        let fixed = unsafe { &*(info_ptr as *const VS_FIXEDFILEINFO) };
        let major = (fixed.dwFileVersionMS >> 16) & 0xffff;
        let minor = fixed.dwFileVersionMS & 0xffff;
        let build = (fixed.dwFileVersionLS >> 16) & 0xffff;
        let rev = fixed.dwFileVersionLS & 0xffff;
        return Ok(format!("{major}.{minor}.{build}.{rev}"));
    }
    Err(format!("No FileVersion resource in {}", path.display()))
}

/// 1:1 port of apps/process-host/verify.ps1
fn verify_prototype(layout: &BuildLayout, prototype: &Path) -> Result<(), String> {
    let helper_assembly = layout.payload.join("helper/OBSReplayKit.exe");
    let root = normalize_path(prototype);
    if !root.join(".replaykit-portable").is_file() {
        return Err("Role verification requires a dedicated portable OBS fixture.".to_string());
    }
    let exe = root.join("bin/64bit/replaykit-host/obs64.exe");
    let profile = root.join("verification-profile");
    let roaming = profile.join("Roaming");
    let helper_path = roaming
        .join("obs-studio")
        .join(v::REPLAYKIT_FOLDER_NAME)
        .join(v::REPLAYKIT_FOLDER_HELPER_EXE);
    let helper_dir = helper_path.parent().unwrap().to_path_buf();
    fs::create_dir_all(&helper_dir)
        .map_err(|e| format!("Could not create {}: {e}", helper_dir.display()))?;
    fs::create_dir_all(profile.join("Local"))
        .map_err(|e| format!("Could not create Local profile dir: {e}"))?;
    fs::create_dir_all(profile.join("Temp"))
        .map_err(|e| format!("Could not create Temp profile dir: {e}"))?;

    copy_file_creating_parents(&helper_assembly, &helper_path)?;
    let helper_src_dir = helper_assembly.parent().unwrap();
    let helper_dll = helper_src_dir.join("replaykit_helper.dll");
    if helper_dll.is_file() {
        copy_file_to_dir(&helper_dll, &helper_dir)?;
    }

    let checks: &[(&str, &[&str])] = &[
        ("--host-check", &["--host-check"]),
        ("--version", &["--version"]),
        (
            "--replaykit-helper --host-info",
            &["--replaykit-helper", "--host-info"],
        ),
    ];
    for (label, args) in checks {
        let child = spawn_role_process(&exe, args, &profile, &roaming, true)?;
        let (code, stdout, stderr) = wait_with_timeout(child, Duration::from_secs(20), label)?;
        if code != 0 {
            return Err(format!("Verification failed ({label}): {stderr}"));
        }
        if label.contains("--host-info") {
            let info: serde_json::Value = serde_json::from_str(&stdout)
                .map_err(|e| format!("Invalid --host-info JSON: {e}"))?;
            let hosted = info.get("hosted").and_then(|v| v.as_bool()).unwrap_or(false);
            let grouped = info.get("grouped").and_then(|v| v.as_bool()).unwrap_or(false);
            let root_str = info
                .get("helperRoot")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let cmd_str = info.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let got_root = normalize_path(Path::new(root_str))
                .to_string_lossy()
                .to_ascii_lowercase();
            let want_root = normalize_path(&helper_dir)
                .to_string_lossy()
                .to_ascii_lowercase();
            if !hosted || !grouped || got_root != want_root || !cmd_str.contains("--replaykit-helper")
            {
                return Err(
                    "The hosted helper did not preserve its assembly path, role or process group."
                        .to_string(),
                );
            }
        }
        println!("PASS: {label}");
        if !stdout.trim().is_empty() {
            println!("{}", stdout.trim());
        }
    }

    let config = root.join("config/obs-studio");
    let scenes = config.join("basic/scenes");
    fs::create_dir_all(&scenes)
        .map_err(|e| format!("Could not create {}: {e}", scenes.display()))?;
    let page = profile.join("renderer.html");
    let ready_message = format!("ReplayKit renderer verification {}", Uuid::new_v4().simple());
    fs::write(
        &page,
        format!("<script>console.error('{ready_message}')</script>\r\n").as_bytes(),
    )
    .map_err(|e| format!("Could not write renderer.html: {e}"))?;

    let browser_id = Uuid::new_v4().to_string();
    let scene_id = Uuid::new_v4().to_string();
    let scene = json!({
        "name": "Role Verification",
        "version": 2,
        "current_scene": "Scene",
        "current_program_scene": "Scene",
        "scene_order": [{ "name": "Scene" }],
        "sources": [
            {
                "name": "Verification Browser",
                "uuid": browser_id,
                "id": "browser_source",
                "versioned_id": "browser_source",
                "enabled": true,
                "settings": {
                    "is_local_file": true,
                    "local_file": page.to_string_lossy(),
                    "width": 64,
                    "height": 64
                }
            },
            {
                "name": "Scene",
                "uuid": scene_id,
                "id": "scene",
                "versioned_id": "scene",
                "enabled": true,
                "settings": {
                    "items": [{
                        "name": "Verification Browser",
                        "source_uuid": browser_id,
                        "visible": true,
                        "id": 1
                    }]
                }
            }
        ]
    });
    fs::write(
        scenes.join("Role_Verification.json"),
        serde_json::to_string_pretty(&scene).unwrap().as_bytes(),
    )
    .map_err(|e| format!("Could not write Role_Verification.json: {e}"))?;

    // obs opens its auto-configuration wizard when FirstRun is missing and global.ini has no LastVersion
    fs::write(
        config.join("user.ini"),
        "[General]\r\nFirstRun=true\r\n[Basic]\r\nConfigOnNewProfile=false\r\nSceneCollection=Role Verification\r\nSceneCollectionFile=Role_Verification.json\r\n",
    )
    .map_err(|e| format!("Could not write user.ini: {e}"))?;

    let stock = root.join("bin/64bit/obs64.exe");
    let obs_child = spawn_role_process(
        &stock,
        &[
            "--portable",
            "--multi",
            "--disable-updater",
            "--minimize-to-tray",
            "--disable-missing-files-check",
        ],
        &profile,
        &roaming,
        false,
    )?;
    let mut obs_guard = ChildGuard(Some(obs_child));

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut renderer_ready = false;
    while Instant::now() < deadline {
        if let Some(status) = obs_guard
            .0
            .as_mut()
            .unwrap()
            .try_wait()
            .map_err(|e| format!("Failed checking portable OBS state: {e}"))?
        {
            return Err(format!(
                "Portable OBS exited before starting a browser renderer ({}).",
                status.code().unwrap_or(-1)
            ));
        }
        let log_dir = config.join("logs");
        if log_dir.is_dir() {
            let newest = fs::read_dir(&log_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
                .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
            if let Some(entry) = newest
                && let Ok(text) = read_lossy_file(&entry.path())
                && text.contains(&ready_message)
            {
                renderer_ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    if !renderer_ready {
        return Err(
            "Portable OBS did not run the verification page in its browser renderer.".to_string(),
        );
    }

    let found = verify_job_membership_for_image(&exe)?;
    if found == 0 {
        return Err("The OBS browser did not use the installed role host.".to_string());
    }
    println!("PASS: portable OBS started a renderer through the browser role host with job membership");
    drop(obs_guard);
    Ok(())
}

fn read_lossy_file(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 1:1 port of apps/process-host/verify_versions.ps1
pub fn verify_versions(
    layout: &BuildLayout,
    version_filter: Option<&str>,
    work_dir_override: Option<&Path>,
) -> Result<(), String> {
    let work_dir = work_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(|| layout.cache.join("verification/roles"));
    assert_build_path(&work_dir)?;

    let lines = select_lines(layout, version_filter)?;
    for line in lines {
        let _ = get_obs_binaries(layout, &line)?;
        let version = &line.tested;
        let archive = portable_zip_path(layout, &line)?;
        if sha256_file_lower(&archive)? != line.portable.sha256 {
            return Err("The cached official OBS archive changed.".to_string());
        }
        let root = work_dir.join(version);
        let marker = root.join(".replaykit-portable");
        let extracted_ok = marker.is_file()
            && fs::read_to_string(&marker)
                .map(|s| s.trim() == line.portable.sha256)
                .unwrap_or(false);
        if !extracted_ok {
            remove_work_dir(&work_dir, &root)?;
            extract_zip_to_dir(&archive, &root)?;
            fs::write(&marker, format!("{}\r\n", line.portable.sha256).as_bytes())
                .map_err(|e| format!("Could not write {}: {e}", marker.display()))?;
        }

        let components = layout.payload.join("process-host").join(version);
        let mut stock: BTreeMap<&str, String> = BTreeMap::new();
        for relative in ["bin/64bit/obs64.exe", "bin/64bit/obs-frontend-api.dll"] {
            let expected_hash = hash_zip_entry_upper(&archive, relative)?;
            let actual_hash = sha256_file_upper(&root.join(relative.replace('/', "\\")))?;
            if actual_hash != expected_hash {
                return Err(format!(
                    "The verification copy is not the official stock OBS file: {relative}"
                ));
            }
            stock.insert(relative, expected_hash);
        }

        let manifest_raw = fs::read_to_string(components.join("manifest.json"))
            .map_err(|e| format!("Could not read host manifest for OBS {version}: {e}"))?;
        let manifest: HostManifest = serde_json::from_str(&manifest_raw)
            .map_err(|e| format!("Invalid host manifest for OBS {version}: {e}"))?;
        if manifest.obs_version != *version {
            return Err("The host manifest has the wrong OBS version.".to_string());
        }
        let expected = host_component_paths(&line);
        if manifest.files.len() != expected.len() {
            return Err("The host manifest has an unexpected file count.".to_string());
        }
        for relative in &expected {
            let entries: Vec<&HostFileEntry> =
                manifest.files.iter().filter(|f| &f.path == relative).collect();
            let leaf = relative.rsplit('/').next().unwrap();
            let src = components.join(leaf);
            if entries.len() != 1 || sha256_file_upper(&src)? != entries[0].sha256 {
                return Err(format!("Invalid host component: {relative}"));
            }
            copy_file_creating_parents(&src, &root.join(relative.replace('/', "\\")))?;
        }

        println!("Verifying OBS {version} process host against its official portable installation...");
        verify_prototype(layout, &root)?;

        for (relative, want) in &stock {
            let actual = sha256_file_upper(&root.join(relative.replace('/', "\\")))?;
            if &actual != want {
                return Err("The stock OBS executable or frontend API changed.".to_string());
            }
        }

        let role_ver = read_file_version_string(&root.join("bin/64bit/replaykit-host/obs64.exe"))?;
        let ver_re = Regex::new(&format!(r"^{}(?:\.\d+)?$", regex::escape(version))).unwrap();
        if !ver_re.is_match(&role_ver) {
            return Err(format!(
                "The role host has the wrong version metadata (got '{role_ver}', expected '{version}')."
            ));
        }
        println!("PASS: exact-version role metadata and official stock OBS/frontend hashes");
    }
    Ok(())
}
