// process-wide constants and shared mutable server state accessed by connection handlers and background workers
use crate::shared::windows_env;
use crate::shared_values::{
    HELPER_ENDPOINT_HOST, OBS_EXIT_PROCESS_NAMES, OBS_EXIT_ROLE_HOST_FOLDER,
    REPLAYKIT_FOLDER_LOCAL_NAME, STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE,
    STATE_LAYOUT_STREAMABLE_CREDENTIALS_FOLDER,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime};

pub mod constants {
    use super::*;

    pub const HOST_ADDR: &str = HELPER_ENDPOINT_HOST;
    pub const CLIPS_CACHE_MAX_AGE_MS: u64 = 60_000;
    pub const CLIPS_PAGE_LIMIT_MAX: usize = 500;
    pub const MAX_CLIPS: usize = 0; // 0 = unlimited
    pub const MAX_CONCURRENT_VIDEO_JOBS: usize = 2;
    pub const PREVIEW_CHUNK: u64 = 4 * 1024 * 1024;
    pub const MAX_PREVIEW_STREAM: usize = 2;
    pub const ANON_RETENTION_DAYS: i32 = 1;
    pub const SIGNED_IN_DEFAULT_RETENTION: i32 = 90;
    // Streamable free / anon tier caps a video at 10 minutes -- longer uploads fine then fails transcode with "Video too long"
    pub const STREAMABLE_FREE_MAX_DURATION_SEC: i32 = 600;
    pub const STREAMABLE_API: &str = "https://api-f.streamable.com";
    pub const DEFAULT_LOG_ENABLED: bool = false;
    // a scene file staged for after the exit-save of OBS, with an extension the scene scan of OBS ignores
    pub const PENDING_SCENE_SUFFIX: &str = ".replaykit-pending";
    // hard ceiling on any upload from the free / anon tier. 0 = unlimited only applies to a recognised paid plan.
    pub const HARD_UPLOAD_CAP: i64 = 1024 * 1024 * 1024;

    pub fn max_connection_threads() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get().max(6))
            .unwrap_or(6)
    }

    // directory containing replaykit_helper.dll / OBSReplayKit.exe
    pub fn helper_root() -> PathBuf {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        ROOT.get_or_init(|| {
            if let Some(p) = crate::process_host::module_dir() {
                return p;
            }
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("."))
        })
        .clone()
    }

    pub fn obs_icon_path() -> PathBuf {
        let primary = app_icons_dir().join("replaykit.ico");
        if primary.is_file() {
            return primary;
        }
        helper_root().join("obs-replaykit.ico")
    }

    pub fn replaykit_root_from_helper() -> PathBuf {
        // helper_root is ...\obs-replayKit\scripts\helper -> up two is ...\obs-replayKit
        let root = helper_root();
        let candidate = root
            .parent()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.clone());
        if candidate.join("icons").exists() || candidate.join("obs-custom-dock").exists() {
            return candidate;
        }
        // fallback for dev/test binaries running out of build/cache/helper-rs/target
        let appdata = std::env::var("APPDATA").unwrap_or_else(|_| {
            let prof = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into());
            format!(r"{prof}\AppData\Roaming")
        });
        PathBuf::from(appdata)
            .join("obs-studio")
            .join(crate::shared_values::REPLAYKIT_FOLDER_NAME)
    }

    pub fn app_icons_dir() -> PathBuf {
        replaykit_root_from_helper().join("icons")
    }

    pub fn app_fonts_dir() -> PathBuf {
        replaykit_root_from_helper().join("fonts")
    }

    pub fn app_locale_dir() -> PathBuf {
        replaykit_root_from_helper().join("locale")
    }

    pub fn user_icons_dir() -> PathBuf {
        app_icons_dir().join("user")
    }

    pub fn obs_config_dir() -> PathBuf {
        replaykit_root_from_helper()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let appdata = std::env::var("APPDATA").unwrap_or_default();
                PathBuf::from(appdata).join("obs-studio")
            })
    }

    pub fn obs_scenes_dir() -> PathBuf {
        obs_config_dir().join("basic").join("scenes")
    }

    pub fn obs_profiles_dir() -> PathBuf {
        obs_config_dir().join("basic").join("profiles")
    }

    pub fn user_themes_dir() -> PathBuf {
        replaykit_root_from_helper().join("themes-user")
    }

    pub fn temp_root() -> PathBuf {
        windows_env::temp_root()
    }

    pub fn thumb_dir() -> PathBuf {
        temp_root().join("thumbs")
    }

    pub fn log_dir() -> PathBuf {
        windows_env::temp_logs()
    }

    pub fn helper_log_path() -> PathBuf {
        log_dir().join("helper.log")
    }

    pub fn upload_log_path() -> PathBuf {
        log_dir().join("upload.log")
    }

    pub fn compress_log_path() -> PathBuf {
        log_dir().join("compress.log")
    }

    pub fn update_debug_log_path() -> PathBuf {
        log_dir().join("replaykit_update_debug.log")
    }

    pub fn compress_tmp_dir() -> PathBuf {
        temp_root().join("compressed")
    }

    pub fn scratch_dir() -> PathBuf {
        windows_env::temp_scratch()
    }

    pub fn cache_dir() -> PathBuf {
        temp_root().join("cache")
    }

    pub fn local_app_data() -> PathBuf {
        std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                let prof = std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\Users\Default".into());
                PathBuf::from(prof).join("AppData").join("Local")
            })
    }

    pub fn auth_dir() -> PathBuf {
        local_app_data().join(STATE_LAYOUT_STREAMABLE_CREDENTIALS_FOLDER)
    }

    pub fn auth_file() -> PathBuf {
        auth_dir().join(STATE_LAYOUT_STREAMABLE_CREDENTIALS_FILE)
    }

    pub fn user_state_dir() -> PathBuf {
        local_app_data().join(REPLAYKIT_FOLDER_LOCAL_NAME)
    }

    pub fn is_allowed_ext(ext: &str) -> bool {
        ext.eq_ignore_ascii_case(".mp4")
            || ext.eq_ignore_ascii_case(".mkv")
            || ext.eq_ignore_ascii_case(".mov")
    }

    pub fn content_type_for_ext(ext: &str) -> &'static str {
        if ext.eq_ignore_ascii_case(".mp4") {
            "video/mp4"
        } else if ext.eq_ignore_ascii_case(".mkv") {
            "video/x-matroska"
        } else if ext.eq_ignore_ascii_case(".mov") {
            "video/quicktime"
        } else {
            "application/octet-stream"
        }
    }

    // the obs64.exe copy in bin\64bit\replaykit-host runs this helper and the browser pages so they show as OBS, but it is never OBS itself
    pub fn is_role_host(path: &Path) -> bool {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(OBS_EXIT_ROLE_HOST_FOLDER))
    }

    // the role host shares obs64, so a caller that needs OBS itself checks is_role_host too
    pub fn is_obs_process_name(name: &str) -> bool {
        let stem = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name);
        OBS_EXIT_PROCESS_NAMES.iter().any(|n| n.eq_ignore_ascii_case(stem))
    }

    // env vars -> parent process -> running obs64/obs32/obs processes -> registry App Paths -> default Program Files locations
    pub fn resolve_obs_exe() -> Option<PathBuf> {
        if let Ok(env_path) = std::env::var("OBS_REPLAYKIT_OBS_EXE") {
            let p = PathBuf::from(&env_path);
            if !env_path.is_empty() && p.is_file() {
                return Some(p);
            }
        }
        let parent_pid = crate::parent_watchdog::get_parent_pid();
        if parent_pid > 0
            && let Some(path) = crate::win32::process_image_path(parent_pid)
            && let Some(fname) = path.file_name().and_then(|s| s.to_str())
            && is_obs_process_name(fname)
            && !is_role_host(&path)
        {
            return Some(path);
        }
        for (_, path) in crate::win32::find_obs_processes() {
            if !is_role_host(&path) {
                return Some(path);
            }
        }
        if let Some(p) = crate::win32::obs_app_path_from_registry()
            && p.is_file()
        {
            return Some(p);
        }
        for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(base) = std::env::var(env_key) {
                let cand = PathBuf::from(base)
                    .join("obs-studio")
                    .join("bin")
                    .join("64bit")
                    .join("obs64.exe");
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    }

    pub fn get_effective_retention_days() -> i32 {
        let d = state().auth.lock().unwrap().retention_days;
        if d <= 0 { ANON_RETENTION_DAYS } else { d }
    }

    pub fn get_entry_retention_sec(entry: Option<&Map<String, Value>>) -> i64 {
        let days = entry
            .and_then(|e| e.get("retention_days"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if days > 0 {
            days * 86_400
        } else {
            ANON_RETENTION_DAYS as i64 * 86_400
        }
    }

    pub fn get_masked_identity(value: &str) -> String {
        let v = value.trim();
        if v.is_empty() {
            return crate::locales::message("common.signedIn", &[]);
        }
        if let Some(at) = v.find('@')
            && at > 0
        {
            let local = &v[..at];
            let domain = &v[at + 1..];
            let first = local.chars().next().unwrap_or('*');
            let parts: Vec<&str> = domain.split('.').collect();
            let hint = if parts.len() > 1 { parts[parts.len() - 1] } else { "" };
            let suffix = if hint.is_empty() { String::new() } else { format!(".{hint}") };
            return format!("{first}***@***{suffix}");
        }
        let chars: Vec<char> = v.chars().collect();
        if chars.len() <= 2 {
            return "**".into();
        }
        let stars = "*".repeat((chars.len() - 1).min(6));
        format!("{}{stars}", chars[0])
    }
}

// one upload/compress/trim-overwrite job as the /status JSON shows it; started_at/updated_at are unix milliseconds
#[derive(Clone, Debug)]
pub struct UploadJobRecord {
    pub state: String,
    pub active: bool,
    pub clip_name: String,
    pub started_at: i64,
    pub updated_at: i64,
    pub url: String,
    pub error: String,
    pub message: String,
    pub phase: String,
    pub percent: i32,
    pub request_id: String,
    pub kind: String,
    pub cancel_requested: bool,
}

impl Default for UploadJobRecord {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            active: false,
            clip_name: String::new(),
            started_at: 0,
            updated_at: 0,
            url: String::new(),
            error: String::new(),
            message: String::new(),
            phase: String::new(),
            percent: 0,
            request_id: String::new(),
            kind: String::new(),
            cancel_requested: false,
        }
    }
}

impl UploadJobRecord {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "active": self.active,
            "clipName": self.clip_name,
            "startedAt": self.started_at,
            "updatedAt": self.updated_at,
            "url": self.url,
            "error": self.error,
            "message": self.message,
            "phase": self.phase,
            "percent": self.percent,
            "requestId": self.request_id,
            "kind": self.kind,
            "cancelRequested": self.cancel_requested,
        })
    }
}

#[derive(Clone, Debug)]
pub struct AuthState {
    pub signed_in: bool,
    pub username: String,
    pub plan: String,
    pub size_cap: i64,
    pub retention_days: i32,
}

impl Default for AuthState {
    fn default() -> Self {
        Self {
            signed_in: false,
            username: String::new(),
            plan: String::new(),
            size_cap: 0,
            retention_days: constants::ANON_RETENTION_DAYS,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ConfigState {
    pub config: Map<String, Value>,
    pub config_mtime: Option<SystemTime>,
    pub config_path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct ClipsMetaState {
    pub clips_db_cache: Option<Map<String, Value>>,
    pub clips_db_cache_sig: String,
    pub clip_index_cache: Option<Map<String, Value>>,
    pub clip_index_cache_sig: String,
    pub clip_index_repair_running: bool,
    pub clip_index_repair_queued: bool,
    pub clip_watcher_path: String,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateCheckState {
    pub startup_update_checked: bool,
    // set by the startup check when a newer release is waiting. the first-run wizard defers to it -- setting OBS up against a build that is about to be replaced wastes the user's time, and the install restarts OBS out from under the wizard anyway.
    pub startup_update_pending: bool,
    // set the moment anything opens the first-run wizard. the helper opens it on its first pipe connect (which covers a launch straight to the tray) and the dock asks again once OBS is on screen -- without this the second ask re-raises the window and reads as the wizard popping up a second time.
    pub setup_wizard_opened: bool,
    pub update_apply_in_progress: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UploadStateData {
    pub upload: UploadJobRecord,
    pub jobs: HashMap<String, UploadJobRecord>,
}

pub struct ServerState {
    pub started_at: Instant,
    pub config: Mutex<ConfigState>,
    pub log_lock: Mutex<()>,
    pub log_enabled: AtomicBool,
    pub clips_meta: Mutex<ClipsMetaState>,
    pub active_previews: AtomicUsize,
    pub preview_lock: Mutex<()>,
    pub upload_state: Mutex<UploadStateData>,
    pub thumb_queue_lock: Mutex<()>,
    pub shutdown: AtomicBool,
    pub auth: Mutex<AuthState>,
    pub capabilities: Mutex<Option<(Value, Instant)>>,
    pub hotkey_capture_lock: Mutex<()>,
    pub projector_lock: Mutex<()>,
    pub projector_inspect_mode: AtomicBool,
    // serializes the stop-outputs / SetVideoSettings (obs_reset_video) / restart-outputs cycle; concurrent obs_reset_video calls deadlock OBS's video graph
    pub video_apply_lock: Mutex<()>,
    pub last_video_apply_done: Mutex<Option<Instant>>,
    // streamed in from the native plugin (core/ipc_pipe.cpp) over the OBSReplayKitIpc named pipe
    pub ipc_connected: AtomicBool,
    pub obs_main_window_hwnd: AtomicI64, // 0 until the plugin sends MAINWIN
    pub update_check: Mutex<UpdateCheckState>,
}

impl ServerState {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            config: Mutex::new(ConfigState::default()),
            log_lock: Mutex::new(()),
            log_enabled: AtomicBool::new(constants::DEFAULT_LOG_ENABLED),
            clips_meta: Mutex::new(ClipsMetaState::default()),
            active_previews: AtomicUsize::new(0),
            preview_lock: Mutex::new(()),
            upload_state: Mutex::new(UploadStateData::default()),
            thumb_queue_lock: Mutex::new(()),
            shutdown: AtomicBool::new(false),
            auth: Mutex::new(AuthState::default()),
            capabilities: Mutex::new(None),
            hotkey_capture_lock: Mutex::new(()),
            projector_lock: Mutex::new(()),
            projector_inspect_mode: AtomicBool::new(false),
            video_apply_lock: Mutex::new(()),
            last_video_apply_done: Mutex::new(None),
            ipc_connected: AtomicBool::new(false),
            obs_main_window_hwnd: AtomicI64::new(0),
            update_check: Mutex::new(UpdateCheckState::default()),
        }
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }
}

pub fn state() -> &'static ServerState {
    static STATE: OnceLock<ServerState> = OnceLock::new();
    STATE.get_or_init(ServerState::new)
}
