// Streamable session DPAPI storage and account state management
use crate::log;
use crate::shared_values::STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE;
use crate::state::{AuthState, constants, state};
use crate::upload::curl;
use crate::win32;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::Utc;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

struct SessionMem {
    cookies: String,
    session_version: i32,
}

fn session_mem() -> &'static Mutex<SessionMem> {
    static MEM: OnceLock<Mutex<SessionMem>> = OnceLock::new();
    MEM.get_or_init(|| {
        Mutex::new(SessionMem {
            cookies: String::new(),
            session_version: 0,
        })
    })
}

fn legacy_cookie_jar() -> PathBuf {
    constants::auth_dir().join(STATE_LAYOUT_STREAMABLE_LEGACY_COOKIE_FILE)
}

pub fn capture_cookies() -> String {
    let _auth_guard = state().auth.lock().unwrap_or_else(|e| e.into_inner());
    session_mem().lock().unwrap_or_else(|e| e.into_inner()).cookies.clone()
}

fn delete_auth_file(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            log::write(&format!("Could not remove sign-in file {fname}: {e}"));
            false
        }
    }
}

pub fn serialize_auth_blob(cookie_file_content: &str, user: &Value) -> Value {
    json!({
        "cookies": cookie_file_content,
        "user": user,
        "savedAt": Utc::now().timestamp(),
    })
}

pub fn protect_auth_blob_bytes(cookie_file_content: &str, user: &Value) -> std::io::Result<Vec<u8>> {
    let payload = serialize_auth_blob(cookie_file_content, user);
    let json_text = serde_json::to_string(&payload).map_err(std::io::Error::other)?;
    win32::dpapi_protect(json_text.as_bytes())
}

pub fn unprotect_auth_blob_bytes(raw: &[u8]) -> Option<Value> {
    let dec = win32::dpapi_unprotect(raw).or_else(|_| {
        let trimmed = std::str::from_utf8(raw).ok().map(str::trim).unwrap_or("");
        let decoded = BASE64_STD
            .decode(trimmed)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        win32::dpapi_unprotect(&decoded)
    });
    match dec {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).ok()?;
            serde_json::from_str::<Value>(&text).ok().filter(Value::is_object)
        }
        Err(e) => {
            log::write(&format!("Load-AuthBlob: {e}"));
            None
        }
    }
}

pub fn save_auth_blob(cookie_file_content: &str, user: &Value) -> std::io::Result<()> {
    fs::create_dir_all(constants::auth_dir())?;
    let encrypted = protect_auth_blob_bytes(cookie_file_content, user)?;
    replaykit_shared::win32_common::write_file_atomic(&constants::auth_file(), &encrypted)
}

pub fn load_auth_blob() -> Option<Value> {
    let path = constants::auth_file();
    if !path.is_file() {
        return None;
    }
    match fs::read(&path) {
        Ok(enc) => unprotect_auth_blob_bytes(&enc),
        Err(e) => {
            log::write(&format!("Load-AuthBlob: {e}"));
            None
        }
    }
}

pub fn clear_auth_blob() -> bool {
    let encrypted_cleared = delete_auth_file(&constants::auth_file());
    delete_auth_file(&legacy_cookie_jar()) && encrypted_cleared
}

pub fn streamable_background_logout() {
    let cookies = capture_cookies();
    if cookies.is_empty() {
        return;
    }
    let _ = fs::create_dir_all(constants::scratch_dir());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let jar = constants::scratch_dir().join(format!("streamable_logout_{id}.cookies.txt"));
    let resp_path = constants::scratch_dir().join(format!("streamable_logout_{id}.txt"));
    let url = format!("https://streamable.com/logout?_cb={}", Utc::now().timestamp_millis());
    if fs::write(&jar, cookies.as_bytes()).is_ok() {
        let jar_s = jar.to_string_lossy().into_owned();
        let resp_s = resp_path.to_string_lossy().into_owned();
        match curl::run(&[
            "-s",
            "-S",
            "--max-time",
            "10",
            "-L",
            "-b",
            &jar_s,
            "-o",
            &resp_s,
            "-w",
            "%{http_code}",
            &url,
        ]) {
            Ok(r) => log::write(&format!(
                "Background Streamable logout http={} curlExit={}",
                r.stdout.trim(),
                r.exit_code
            )),
            Err(e) => log::write(&format!("Background Streamable logout failed: {e}")),
        }
    }
    delete_auth_file(&jar);
    let _ = fs::remove_file(&resp_path);
}

pub fn resolve_plan_limits(user: Option<&Map<String, Value>>) -> (i64, i32, String) {
    let mut plan = String::new();
    if let Some(u) = user {
        for key in ["plan", "plan_name", "plan_slug", "user_type", "subscription_status"] {
            if let Some(v) = u.get(key).and_then(Value::as_str)
                && !v.is_empty()
            {
                plan = v.to_ascii_lowercase();
                break;
            }
        }
    }
    static PRO_RE: OnceLock<Regex> = OnceLock::new();
    static PLUS_RE: OnceLock<Regex> = OnceLock::new();
    static BASIC_RE: OnceLock<Regex> = OnceLock::new();
    let pro_re = PRO_RE.get_or_init(|| Regex::new(r"^(premium|pro|enterprise|business)").unwrap());
    let plus_re = PLUS_RE.get_or_init(|| Regex::new(r"^(plus)").unwrap());
    let basic_re = BASIC_RE.get_or_init(|| Regex::new(r"^(basic|paid)").unwrap());

    let (size, ret) = if pro_re.is_match(&plan) {
        (0, 365)
    } else if plus_re.is_match(&plan) {
        (5i64 * 1024 * 1024 * 1024, 365)
    } else if basic_re.is_match(&plan) {
        (2i64 * 1024 * 1024 * 1024, 365)
    } else {
        (constants::HARD_UPLOAD_CAP, constants::SIGNED_IN_DEFAULT_RETENTION)
    };
    (size, ret, plan)
}

pub fn apply_auth(user: Option<&Value>, cookie_file: &str) {
    let user_obj = user.and_then(Value::as_object);
    let (size_cap, retention_days, plan) = resolve_plan_limits(user_obj);
    let mut username = String::new();
    if let Some(u) = user_obj {
        for key in ["user_name", "username", "email", "name"] {
            if let Some(v) = u.get(key).and_then(Value::as_str)
                && !v.is_empty()
            {
                username = v.to_string();
                break;
            }
        }
    }
    let mut auth = state().auth.lock().unwrap_or_else(|e| e.into_inner());
    let mut mem = session_mem().lock().unwrap_or_else(|e| e.into_inner());
    mem.cookies = cookie_file.to_string();
    mem.session_version += 1;
    *auth = AuthState {
        signed_in: user_obj.is_some(),
        username,
        plan,
        size_cap,
        retention_days,
    };
}

pub fn clear_auth() -> bool {
    let mut auth = state().auth.lock().unwrap_or_else(|e| e.into_inner());
    let mut mem = session_mem().lock().unwrap_or_else(|e| e.into_inner());
    mem.cookies.clear();
    mem.session_version += 1;
    *auth = AuthState {
        signed_in: false,
        username: String::new(),
        plan: String::new(),
        size_cap: 0,
        retention_days: constants::ANON_RETENTION_DAYS,
    };
    clear_auth_blob()
}

pub fn subject_to_streamable_duration_limit() -> bool {
    let a = state().auth.lock().unwrap_or_else(|e| e.into_inner());
    !a.signed_in || a.plan.is_empty() || a.plan.eq_ignore_ascii_case("free")
}

pub fn get_effective_upload_cap() -> i64 {
    let a = state().auth.lock().unwrap_or_else(|e| e.into_inner());
    if a.size_cap > 0 {
        return a.size_cap;
    }
    let limited = !a.signed_in || a.plan.is_empty() || a.plan.eq_ignore_ascii_case("free");
    if limited { constants::HARD_UPLOAD_CAP } else { 0 }
}

pub fn invoke_streamable_me(cookie_file_content: &str) -> (Option<Value>, bool) {
    let _ = fs::create_dir_all(constants::scratch_dir());
    let id = uuid::Uuid::new_v4().simple().to_string();
    let jar = constants::scratch_dir().join(format!("streamable_me_{id}.cookies.txt"));
    let resp_path = constants::scratch_dir().join(format!("streamable_me_resp_{id}.txt"));

    let result = (|| -> (Option<Value>, bool) {
        if fs::write(&jar, cookie_file_content.as_bytes()).is_err() {
            return (None, false);
        }
        let url = format!("{}/api/v1/me", constants::STREAMABLE_API);
        let jar_s = jar.to_string_lossy().into_owned();
        let resp_s = resp_path.to_string_lossy().into_owned();
        let Ok(r) = curl::run(&[
            "-s",
            "-S",
            "--max-time",
            "10",
            "-b",
            &jar_s,
            "-H",
            "Origin: https://streamable.com",
            "-H",
            "Referer: https://streamable.com/",
            "-H",
            "Accept: application/json",
            "-A",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
            "-o",
            &resp_s,
            "-w",
            "%{http_code}",
            &url,
        ]) else {
            return (None, false);
        };
        let Ok(code) = r.stdout.trim().parse::<i32>() else {
            return (None, false);
        };
        if r.exit_code != 0 {
            return (None, false);
        }
        if code == 401 || code == 403 {
            return (None, true);
        }
        if !(200..300).contains(&code) || !resp_path.is_file() {
            return (None, false);
        }
        let Ok(body) = fs::read_to_string(&resp_path) else {
            return (None, false);
        };
        match serde_json::from_str::<Value>(&body) {
            Ok(v) if v.is_object() => {
                log::write("Streamable session validated.");
                (Some(v), false)
            }
            _ => {
                log::write("Streamable /me: invalid JSON response.");
                (None, false)
            }
        }
    })();

    let _ = fs::remove_file(&jar);
    let _ = fs::remove_file(&resp_path);
    result
}

pub fn restore_auth_at_startup() {
    let (cookies, version) = {
        let _auth_guard = state().auth.lock().unwrap_or_else(|e| e.into_inner());
        let mem = session_mem().lock().unwrap_or_else(|e| e.into_inner());
        delete_auth_file(&legacy_cookie_jar());
        if mem.session_version != 0 {
            return;
        }
        let c = load_auth_blob()
            .and_then(|v| v.get("cookies").and_then(Value::as_str).map(ToOwned::to_owned))
            .unwrap_or_default();
        (c, mem.session_version)
    };
    if cookies.is_empty() {
        return;
    }
    let (user_opt, rejected) = invoke_streamable_me(&cookies);
    let still_same = {
        let _auth_guard = state().auth.lock().unwrap_or_else(|e| e.into_inner());
        session_mem().lock().unwrap_or_else(|e| e.into_inner()).session_version == version
    };
    if !still_same {
        return;
    }
    if let Some(ref user) = user_opt {
        apply_auth(Some(user), &cookies);
        log::write("Restored signed-in session.");
    } else if rejected {
        log::write("Streamable rejected the saved session; clearing it.");
        let _auth_guard = state().auth.lock().unwrap_or_else(|e| e.into_inner());
        clear_auth_blob();
    } else {
        log::write("Streamable session could not be verified; keeping the encrypted sign-in.");
    }
}
