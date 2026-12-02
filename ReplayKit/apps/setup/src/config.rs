// constants + resolved paths derived from env vars and the local obs install
use crate::asset_bundle;
use crate::win32;
use replaykit_shared::values::{
    BUNDLE_BANGO_CAT_ZIP, BUNDLE_INPUT_OVERLAY_ZIP, BUNDLE_INSTALLERS_ZIP, BUNDLE_PRESETS_ZIP,
    BUNDLE_SHADERFILTER_ZIP, BUNDLE_VB_CABLE_PACK, BUNDLE_WIN_CAPTURE_AUDIO_DLL,
    BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR, BUNDLE_WIN_CAPTURE_AUDIO_ZIP, OBS_EXIT_PROCESS_NAMES,
    OBS_EXIT_ROLE_HOST_FOLDER, REPLAYKIT_FOLDER_HELPER_EXE, REPLAYKIT_FOLDER_LOCAL_NAME,
    REPLAYKIT_FOLDER_NAME, REPLAYKIT_FOLDER_SETUP_EXE,
};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
};

// vc++ is the one real prerequisite still downloaded (from microsoft only when missing, signature-checked before running).
pub const VCPP_REDIST_DOWNLOAD_URL: &str = "https://aka.ms/vc14/vc_redist.x64.exe";
pub const VCPP_REDIST_DOWNLOAD_MAX_BYTES: i64 = 64 * 1024 * 1024;

// bundled virtual audio driver -- creates the obs stream audio render endpoint and matching loopback capture endpoint used by discord. still shipped via installers.zips VBCABLE_Driver_Pack45.zip and its own setup exe.
pub const VBCABLE_DRIVER_PACK_NAME: &str = BUNDLE_VB_CABLE_PACK;
pub const VBCABLE_SETUP_EXE_NAME: &str = "VBCABLE_Setup_x64.exe";

// obs shaderfilter plugin -- replaykit uses its bundled motion_blur.shader when the optional motion blur setting is enabled. the archive is the upstream 2.6.1 windows release cut down to the 64-bit plugin, its locale and internal effect and motion_blur.shader, since replaykit uses nothing else of it.
pub const SHADERFILTER_ZIP_SHA256: &str =
    "9ef94f7656c4dc1d5fa7f076a2d96b5c25fa1d0d4c172a09837309665ba4858f";

pub struct ConfigPaths {
    pub username: String,
    #[allow(dead_code)]
    pub userprofile: PathBuf,
    pub appdata: PathBuf,
    pub localappdata: PathBuf,
    pub programdata: PathBuf,
    pub obs_config: PathBuf,
    // consolidated runtime root for everything obs replaykit installs (scripts, dock html, input-overlay presets). keeps the obs-studio tree easy to reason about and lets cleanup remove replaykit-owned config without touching obs scenes/profiles.
    pub replaykit_config: PathBuf,
    pub replaykit_setup_cache: PathBuf,
    pub replaykit_setup_exe: PathBuf,
    pub replaykit_user_state_cache: PathBuf,
    // dock html the local helper serves (HelperEndpoint).
    pub dock_target: PathBuf,
    pub obs_processes: Vec<String>,
    pub obs_exe_candidates: Vec<PathBuf>,
    // bundled assets root. bundle_root is the folder of the exe; assets_dir is the copy unpacked from the embedded bundle, or a sibling assets\ folder for a build without one.
    pub bundle_root: PathBuf,
    #[allow(dead_code)]
    pub obs_install_dir: PathBuf,
    pub programfiles_obs_dir: PathBuf,
    // input-overlay preset pack -- extracted under replaykit_config so all replaykit-managed assets live under one umbrella.
    pub input_overlay_target: PathBuf,
    // replaykits own obs plugin (window chrome, tray menu, notifications, hotkeys) -- compiled from source at release time and bundled straight into assets/, installed under %programdata%\obs-studio\plugins\ (obss no-admin plugin search path).
    pub replaykit_plugin_dir: PathBuf,
    // pre-unification plugin locations. obs loads every dll it finds under plugins\<name>\bin\64bit\, so an old replaykit-tray left sitting beside the current replaykit\ is loaded alongside it and injects a second copy of every tray menu item.
    pub replaykit_tray_legacy_plugin_dir: PathBuf,
    pub replaykit_tray_legacy_dll_in_current_dir: PathBuf,
}

static CONFIG: OnceLock<ConfigPaths> = OnceLock::new();
static ASSETS_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();

pub fn get() -> &'static ConfigPaths {
    CONFIG.get_or_init(init_config)
}

fn init_config() -> ConfigPaths {
    let username = env::var("USERNAME")
        .or_else(|_| env::var("USER"))
        .unwrap_or_else(|_| "User".into());
    let userprofile = PathBuf::from(env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into()));
    let appdata = env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| userprofile.join("AppData").join("Roaming"));
    let localappdata = env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| userprofile.join("AppData").join("Local"));
    let programdata = PathBuf::from(env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into()));

    let obs_config = appdata.join("obs-studio");
    let replaykit_config = obs_config.join(REPLAYKIT_FOLDER_NAME);
    let replaykit_setup_cache = localappdata.join(REPLAYKIT_FOLDER_LOCAL_NAME);
    let replaykit_setup_exe = replaykit_setup_cache.join(REPLAYKIT_FOLDER_SETUP_EXE);
    let replaykit_user_state_cache = replaykit_setup_cache.join("state");
    let dock_target = replaykit_config.join("obs-custom-dock");

    let default_obs_dir = PathBuf::from(env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into()))
        .join("obs-studio");

    let obs_processes: Vec<String> = OBS_EXIT_PROCESS_NAMES.iter().map(|n| format!("{n}.exe")).collect();

    let mut raw_candidates = Vec::new();
    raw_candidates.extend(env_obs_candidates());
    raw_candidates.extend(running_obs_candidates(&obs_processes));
    raw_candidates.extend(registry_obs_candidates());
    raw_candidates.extend(path_obs_candidates(&obs_processes));
    raw_candidates.extend(default_obs_candidates());
    let obs_exe_candidates = unique_paths(raw_candidates);

    let bundle_root = win32::current_exe_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| env::current_dir().unwrap_or_default());

    let obs_install_dir = obs_exe_candidates
        .iter()
        .find(|p| is_valid_obs_exe(p, &obs_processes))
        .and_then(|exe| obs_root_from_exe(exe))
        .unwrap_or_else(|| default_obs_dir.clone());
    let programfiles_obs_dir = obs_install_dir.clone();

    let input_overlay_target = replaykit_config.join("input-overlay-presets");
    let replaykit_plugin_dir = programdata.join("obs-studio").join("plugins").join("replaykit");
    let replaykit_tray_legacy_plugin_dir =
        programdata.join("obs-studio").join("plugins").join("replaykit-tray");
    let replaykit_tray_legacy_dll_in_current_dir = replaykit_plugin_dir
        .join("bin")
        .join("64bit")
        .join("replaykit-tray.dll");

    ConfigPaths {
        username,
        userprofile,
        appdata,
        localappdata,
        programdata,
        obs_config,
        replaykit_config,
        replaykit_setup_cache,
        replaykit_setup_exe,
        replaykit_user_state_cache,
        dock_target,
        obs_processes,
        obs_exe_candidates,
        bundle_root,
        obs_install_dir,
        programfiles_obs_dir,
        input_overlay_target,
        replaykit_plugin_dir,
        replaykit_tray_legacy_plugin_dir,
        replaykit_tray_legacy_dll_in_current_dir,
    }
}

pub fn appdata() -> &'static Path {
    &get().appdata
}

pub fn programdata() -> &'static Path {
    &get().programdata
}

pub fn input_overlay_target() -> &'static Path {
    &get().input_overlay_target
}

pub fn obs_config() -> &'static Path {
    &get().obs_config
}

pub fn replaykit_config() -> &'static Path {
    &get().replaykit_config
}

pub fn dock_target() -> &'static Path {
    &get().dock_target
}

// the helper exe of the live install
pub fn helper_exe() -> PathBuf {
    get().replaykit_config.join(REPLAYKIT_FOLDER_HELPER_EXE)
}

pub fn programfiles_obs_dir() -> &'static Path {
    &get().programfiles_obs_dir
}

pub fn obs_exe_from_root(root: &Path) -> PathBuf {
    root.join("bin").join("64bit").join("obs64.exe")
}

// release builds use their embedded payload. Debug builds can use sibling assets.
pub fn assets_dir() -> Result<PathBuf, std::io::Error> {
    let res = ASSETS_DIR.get_or_init(|| {
        let sibling = get().bundle_root.join("assets");
        if let Some(extracted) = asset_bundle::try_extract() {
            return Ok(extracted);
        }
        if let Some(err) = asset_bundle::last_error() {
            return Err(err);
        }
        Ok(sibling)
    });
    match res {
        Ok(p) => Ok(p.clone()),
        Err(msg) => Err(std::io::Error::other(msg.clone())),
    }
}

pub fn obs_assets_dir() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join("obs-studio"))
}

// input-overlay ships as its own raw plugin files (dll + data), extracted once and checked into input-overlay-plugin.zip (built from source by plugins/input-overlay so one build loads in every obs line) -- not an embedded, silently-executed third-party installer. an embedded-and-executed installer is exactly the shape av "application bundler" heuristics exist to catch, and bongo_cat already proved the raw-files-plus-safe-extract approach works.
pub fn input_overlay_plugin_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_INPUT_OVERLAY_ZIP))
}

pub fn installers_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_INSTALLERS_ZIP))
}

pub fn input_overlay_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_PRESETS_ZIP))
}

// win-capture-audio plugin powers the "desktop audio (excl. discord)" source via windows 10+ per-process loopback. the bundled zip is the replaykit build of the maintained fork https://github.com/Ayrton09/win-capture-audio, see plugins/win-capture-audio/PROVENANCE.md
pub fn win_capture_audio_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_WIN_CAPTURE_AUDIO_ZIP))
}

pub fn win_capture_audio_dll_rel() -> String {
    format!("{BUNDLE_WIN_CAPTURE_AUDIO_DLL_DIR}{BUNDLE_WIN_CAPTURE_AUDIO_DLL}")
}

// the Bango Cat folder (modes, pictures, live2d models) from the bongobs-cat project, laid out as an obs-root extract, so installer code strips the top-level folder and writes only safe relative paths into programfiles_obs_dir.
pub fn bongo_cat_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_BANGO_CAT_ZIP))
}

pub fn shaderfilter_zip() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?.join(BUNDLE_SHADERFILTER_ZIP))
}

pub fn replaykit_plugin_dll_bundled() -> Result<PathBuf, std::io::Error> {
    Ok(assets_dir()?
        .join("obs-plugins")
        .join("replaykit")
        .join("bin")
        .join("64bit")
        .join("replaykit.dll"))
}

// file extensions the installer treats as text (path_rewrite + transform::apply_preferences).
pub fn is_text_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "ini" | "json" | "bak" | "lua" | "ps1" | "txt"
    )
}

fn is_valid_obs_exe(path: &Path, obs_processes: &[String]) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    // the obs64.exe copy in bin\64bit\replaykit-host runs the browser pages and the helper so they show as obs, but it is never obs itself
    if let Some(parent_name) = path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str())
        && parent_name.eq_ignore_ascii_case(OBS_EXIT_ROLE_HOST_FOLDER)
    {
        return false;
    }
    obs_processes.iter().any(|p| p.eq_ignore_ascii_case(name)) && path.is_file()
}

fn obs_root_from_exe(path: &Path) -> Option<PathBuf> {
    let full = win32::full_path(path);
    let bit_dir = full.parent()?;
    let bin_dir = bit_dir.parent()?;
    if bit_dir.file_name()?.to_str()?.eq_ignore_ascii_case("64bit")
        && bin_dir.file_name()?.to_str()?.eq_ignore_ascii_case("bin")
    {
        return bin_dir.parent().map(Path::to_path_buf);
    }
    None
}

fn env_obs_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(raw) = env::var("OBS_REPLAYKIT_OBS_EXE") {
        let exe = raw.trim().trim_matches('"');
        if !exe.is_empty() {
            out.push(PathBuf::from(exe));
        }
    }
    if let Ok(raw) = env::var("OBS_REPLAYKIT_OBS_DIR") {
        let root = raw.trim().trim_matches('"');
        if !root.is_empty() {
            out.push(obs_exe_from_root(Path::new(root)));
        }
    }
    out
}

// full exe path of any running obs process, from the process list. this setup exe runs elevated (app.manifest), so image path is readable even for an elevated obs.
fn running_obs_candidates(obs_processes: &[String]) -> Vec<PathBuf> {
    let names: Vec<&str> = obs_processes.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for p in win32::list_processes_by_names(&names) {
        if let Some(img) = p.image_path {
            out.push(img);
        }
    }
    out
}

fn registry_obs_candidates() -> Vec<PathBuf> {
    let mut result = Vec::new();
    let add_root = |value: Option<String>, out: &mut Vec<PathBuf>| {
        if let Some(v) = value {
            let clean = v.trim().trim_matches('"');
            if !clean.is_empty() {
                out.push(obs_exe_from_root(Path::new(clean)));
            }
        }
    };
    let add_exe = |value: Option<String>, out: &mut Vec<PathBuf>| {
        if let Some(v) = value {
            let mut raw = v.trim().trim_matches('"');
            if let Some(comma) = raw.find(',') {
                raw = raw[..comma].trim().trim_matches('"');
            }
            if !raw.is_empty() {
                out.push(PathBuf::from(raw));
            }
        }
    };

    let hives = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE];
    let views = [0u32, KEY_WOW64_64KEY.0, KEY_WOW64_32KEY.0];
    for hive in hives {
        for view in views {
            if let Some(h) = win32::reg_open_read(
                hive,
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\obs64.exe",
                view,
            ) {
                let _g = win32::RegKeyGuard(h);
                add_exe(win32::reg_query_sz(h, ""), &mut result);
            }
            for root_path in [
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
                r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            ] {
                let Some(root) = win32::reg_open_read(hive, root_path, view) else {
                    continue;
                };
                let _rg = win32::RegKeyGuard(root);
                for sub_name in win32::reg_enum_subkeys(root) {
                    let Some(sub) = win32::reg_open_read(root, &sub_name, view) else {
                        continue;
                    };
                    let _sg = win32::RegKeyGuard(sub);
                    let Some(display) = win32::reg_query_sz(sub, "DisplayName") else {
                        continue;
                    };
                    if !display.to_ascii_lowercase().starts_with("obs studio") {
                        continue;
                    }
                    add_root(win32::reg_query_sz(sub, "InstallLocation"), &mut result);
                    add_exe(win32::reg_query_sz(sub, "DisplayIcon"), &mut result);
                }
            }
        }
    }
    result
}

fn path_obs_candidates(obs_processes: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let path_env = env::var("PATH").unwrap_or_default();
    for name in obs_processes {
        for dir in path_env.split(';') {
            let trimmed = dir.trim();
            if trimmed.is_empty() {
                continue;
            }
            let candidate = Path::new(trimmed).join(name);
            if candidate.is_file() {
                out.push(candidate);
                break;
            }
        }
    }
    out
}

fn default_obs_candidates() -> Vec<PathBuf> {
    let pf = env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    let pf64 = env::var("ProgramW6432").unwrap_or_else(|_| r"C:\Program Files".into());
    let pfx86 = env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    [pf, pf64, pfx86]
        .into_iter()
        .map(|base| obs_exe_from_root(&Path::new(&base).join("obs-studio")))
        .collect()
}

fn unique_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for p in paths {
        let key = win32::full_path_str(&p).to_ascii_lowercase();
        if seen.insert(key) {
            result.push(p);
        }
    }
    result
}

pub fn find_obs_exe_candidate() -> Option<PathBuf> {
    let cfg = get();
    cfg.obs_exe_candidates
        .iter()
        .find(|c| is_valid_obs_exe(c, &cfg.obs_processes))
        .cloned()
}

#[allow(dead_code)]
pub fn find_obs_install_dir() -> Option<PathBuf> {
    find_obs_exe_candidate().and_then(|exe| obs_root_from_exe(&exe))
}

// strict utf-8 first and latin-1 as the fallback, which can never fail since every byte is valid latin-1
pub fn read_text_file_flexible(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    match String::from_utf8(bytes) {
        Ok(s) => Ok(s),
        Err(e) => {
            let raw = e.into_bytes();
            Ok(raw.into_iter().map(char::from).collect())
        }
    }
}
