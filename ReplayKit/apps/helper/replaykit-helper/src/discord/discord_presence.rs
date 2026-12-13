// discord rich presence over local rpc named pipe \\.\pipe\discord-ipc-0..9
use crate::locales;
use crate::log;
use crate::shared_values::{REPLAYKIT_REPO_NAME, REPLAYKIT_REPO_OWNER};
use crate::state::state;
use crate::win32;
use chrono::Utc;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{PeekNamedPipe, WaitNamedPipeW};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::PCWSTR;

const CLIENT_ID: &str = "1571337149347790899";
const LOGO_ASSET: &str = "replaykit";
const NO_ART_ASSET: &str = "unknown-game";
const ROBLOX_ID: &str = "363445589247131668";
const TICK_MS: u64 = 2000;
const MIN_SEND_MS: u128 = 4000;
const RETRY_SECONDS: u64 = 15;
const REPLY_MS: u32 = 3000;
pub const MAX_FRAME_BYTES: usize = 64 * 1024;
const ROBLOX_CHECK_SECONDS: u64 = 15;
const CAPTURE_EXPIRY_SECONDS: i64 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Sighting {
    game_id: String,
    game_name: String,
    art_url: Option<String>,
    process: String,
    start_unix: i64,
}

#[derive(Clone, Debug)]
struct RobloxInfo {
    name: String,
    image_url: Option<String>,
}

struct PresenceShared {
    started: AtomicBool,
    // -1 unknown, 0 off, 1 on
    enabled: AtomicI32,
    game_recognition: AtomicI32,
    last_capture_unix_ms: AtomicI64,
    connected: AtomicBool,
    wake: (Mutex<bool>, Condvar),
    seen: Mutex<Option<Sighting>>,
    sent_key: Mutex<String>,
    last_error: Mutex<String>,
}

fn shared() -> &'static PresenceShared {
    static SHARED: OnceLock<PresenceShared> = OnceLock::new();
    SHARED.get_or_init(|| PresenceShared {
        started: AtomicBool::new(false),
        enabled: AtomicI32::new(-1),
        game_recognition: AtomicI32::new(-1),
        last_capture_unix_ms: AtomicI64::new(0),
        connected: AtomicBool::new(false),
        wake: (Mutex::new(false), Condvar::new()),
        seen: Mutex::new(None),
        sent_key: Mutex::new(String::new()),
        last_error: Mutex::new(String::new()),
    })
}

fn wake_worker() {
    let (lock, cv) = &shared().wake;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    cv.notify_all();
}

fn wait_wake(timeout_ms: u64) {
    let (lock, cv) = &shared().wake;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !*guard {
        let (g, _) = cv
            .wait_timeout_while(guard, Duration::from_millis(timeout_ms), |w| !*w)
            .unwrap();
        guard = g;
    }
    *guard = false;
}

pub fn start() {
    if shared().started.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("discord-presence".into())
        .spawn(run);
}

pub fn set_enabled(on: bool) {
    shared().enabled.store(if on { 1 } else { 0 }, Ordering::SeqCst);
    wake_worker();
}

pub fn set_game_recognition(on: bool) {
    shared()
        .game_recognition
        .store(if on { 1 } else { 0 }, Ordering::SeqCst);
    wake_worker();
}

pub fn seen(
    game_id: Option<&str>,
    game_name: Option<&str>,
    art_url: Option<&str>,
    path: &str,
    capturing: bool,
) {
    if !capturing {
        let mut g = shared().seen.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_some() {
            *g = None;
            drop(g);
            wake_worker();
        }
        return;
    }
    shared()
        .last_capture_unix_ms
        .store(Utc::now().timestamp_millis(), Ordering::SeqCst);
    let (Some(gid), Some(gname)) = (game_id, game_name) else {
        return;
    };
    if gid.is_empty() || gname.is_empty() {
        return;
    }
    let process = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if process.is_empty() {
        return;
    }
    let mut g = shared().seen.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|s| s.game_id == gid) {
        return;
    }
    *g = Some(Sighting {
        game_id: gid.to_string(),
        game_name: gname.to_string(),
        art_url: art_url.map(ToOwned::to_owned),
        process,
        start_unix: Utc::now().timestamp(),
    });
    drop(g);
    wake_worker();
}

fn is_enabled() -> bool {
    let known = shared().enabled.load(Ordering::SeqCst);
    if known >= 0 {
        return known == 1;
    }
    let Ok(settings) = crate::discord::read_settings_compat() else {
        return false;
    };
    let on = settings
        .get("discordRichPresence")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let _ = shared()
        .enabled
        .compare_exchange(-1, if on { 1 } else { 0 }, Ordering::SeqCst, Ordering::SeqCst);
    shared().enabled.load(Ordering::SeqCst) == 1
}

fn is_recognition_on() -> bool {
    let known = shared().game_recognition.load(Ordering::SeqCst);
    if known >= 0 {
        return known == 1;
    }
    let Ok(settings) = crate::discord::read_settings_compat() else {
        return false;
    };
    let on = settings
        .get("gameRecognition")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let _ = shared().game_recognition.compare_exchange(
        -1,
        if on { 1 } else { 0 },
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    shared().game_recognition.load(Ordering::SeqCst) == 1
}

pub fn state_json() -> Value {
    let sent = shared().sent_key.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let activity = if sent.is_empty() {
        Value::Null
    } else {
        serde_json::from_str::<Value>(&sent).unwrap_or(Value::Null)
    };
    let game = shared().seen.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.game_name.clone());
    let last_err = shared().last_error.lock().unwrap_or_else(|e| e.into_inner()).clone();
    json!({
        "ok": true,
        "applicationSet": !CLIENT_ID.is_empty(),
        "enabled": is_enabled(),
        "gameRecognition": is_recognition_on(),
        "game": game,
        "connected": shared().connected.load(Ordering::SeqCst),
        "activity": activity,
        "lastError": last_err,
    })
}

// discord rpc binary frame: [op: u32 LE][len: u32 LE][utf8 json]
pub fn encode_frame(op: u32, payload: &Value) -> Vec<u8> {
    let body = payload.to_string();
    let body_bytes = body.as_bytes();
    let mut frame = Vec::with_capacity(8 + body_bytes.len());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(&(body_bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(body_bytes);
    frame
}

pub fn decode_frame_header(header: &[u8; 8]) -> Result<(u32, usize), String> {
    let op = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let raw_len = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if raw_len < 0 || raw_len as usize > MAX_FRAME_BYTES {
        return Err(format!("Discord sent a frame of {raw_len} bytes."));
    }
    Ok((op, raw_len as usize))
}

// discord refuses activity text shorter than 2 chars or longer than its limit
pub fn fit_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    let mut s = if count > max_chars && max_chars > 0 {
        let mut out: String = trimmed.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    } else {
        trimmed.to_string()
    };
    while s.chars().count() < 2 {
        s.push(' ');
    }
    s
}

struct RpcPipe {
    handle: HANDLE,
    event: HANDLE,
}

impl Drop for RpcPipe {
    fn drop(&mut self) {
        unsafe {
            if !self.event.is_invalid() && !self.event.0.is_null() {
                let _ = CloseHandle(self.event);
            }
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

impl RpcPipe {
    fn open(pipe_name: &str) -> Option<Self> {
        let path = format!(r"\\.\pipe\{pipe_name}");
        let wide = win32::to_wide(&path);
        unsafe {
            let _ = WaitNamedPipeW(PCWSTR(wide.as_ptr()), 50);
            let handle = CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
            .ok()?;
            if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
                return None;
            }
            let Ok(event) = CreateEventW(None, true, false, PCWSTR::null()) else {
                let _ = CloseHandle(handle);
                return None;
            };
            Some(Self { handle, event })
        }
    }

    fn write_frame(&self, op: u32, payload: &Value) -> Result<(), String> {
        let frame = encode_frame(op, payload);
        let mut written = 0usize;
        let deadline = Instant::now() + Duration::from_millis(REPLY_MS as u64);
        while written < frame.len() {
            let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            if rem == 0 {
                return Err("Discord did not take the update.".into());
            }
            unsafe {
                let _ = ResetEvent(self.event);
                let mut ov = OVERLAPPED {
                    hEvent: self.event,
                    ..Default::default()
                };
                let mut n = 0u32;
                if let Err(err) = WriteFile(self.handle, Some(&frame[written..]), Some(&mut n), Some(&mut ov)) {
                    if GetLastError() == ERROR_IO_PENDING {
                        if WaitForSingleObject(self.event, rem) != WAIT_OBJECT_0 {
                            let _ = CancelIo(self.handle);
                            return Err("Discord did not take the update.".into());
                        }
                        GetOverlappedResult(self.handle, &ov, &mut n, false).map_err(|e| e.to_string())?;
                    } else {
                        return Err(err.to_string());
                    }
                }
                if n == 0 {
                    return Err("Discord closed the pipe.".into());
                }
                written += n as usize;
            }
        }
        Ok(())
    }

    fn read_exact(&self, count: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; count];
        let mut read = 0usize;
        let deadline = Instant::now() + Duration::from_millis(REPLY_MS as u64);
        while read < count {
            let rem = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            if rem == 0 {
                return Err("Discord did not answer.".into());
            }
            unsafe {
                let _ = ResetEvent(self.event);
                let mut ov = OVERLAPPED {
                    hEvent: self.event,
                    ..Default::default()
                };
                let mut n = 0u32;
                if let Err(err) = ReadFile(self.handle, Some(&mut buf[read..count]), Some(&mut n), Some(&mut ov)) {
                    if GetLastError() == ERROR_IO_PENDING {
                        if WaitForSingleObject(self.event, rem) != WAIT_OBJECT_0 {
                            let _ = CancelIo(self.handle);
                            return Err("Discord did not answer.".into());
                        }
                        GetOverlappedResult(self.handle, &ov, &mut n, false).map_err(|e| e.to_string())?;
                    } else {
                        return Err(err.to_string());
                    }
                }
                if n == 0 {
                    return Err("Discord closed the pipe.".into());
                }
                read += n as usize;
            }
        }
        Ok(buf)
    }

    fn read_frame(&self) -> Result<(u32, Value), String> {
        let hdr_vec = self.read_exact(8)?;
        let hdr: [u8; 8] = hdr_vec.try_into().map_err(|_| "short header".to_string())?;
        let (op, len) = decode_frame_header(&hdr)?;
        let body = self.read_exact(len)?;
        let text = String::from_utf8(body).map_err(|e| e.to_string())?;
        let json = serde_json::from_str::<Value>(&text).map_err(|e| e.to_string())?;
        Ok((op, json))
    }

    fn peek_available(&self) -> Option<u32> {
        let mut avail = 0u32;
        let ok = unsafe {
            PeekNamedPipe(self.handle, None, 0, None, Some(&mut avail), None).is_ok()
        };
        if ok { Some(avail) } else { None }
    }
}

struct WorkerCtx {
    pipe: Option<RpcPipe>,
    sent_at: Option<Instant>,
    retry_at: Option<Instant>,
    roblox_checked_at: Option<Instant>,
    roblox_sighting_id: Option<String>,
    roblox: Option<RobloxInfo>,
}

impl WorkerCtx {
    fn new() -> Self {
        Self {
            pipe: None,
            sent_at: None,
            retry_at: None,
            roblox_checked_at: None,
            roblox_sighting_id: None,
            roblox: None,
        }
    }

    fn close(&mut self) {
        self.pipe = None;
        shared().connected.store(false, Ordering::SeqCst);
        shared().sent_key.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn set_error(&self, msg: &str) {
        *shared().last_error.lock().unwrap_or_else(|e| e.into_inner()) = msg.to_string();
    }

    fn drain(&mut self) -> Result<(), String> {
        loop {
            let Some(ref pipe) = self.pipe else {
                return Ok(());
            };
            let Some(avail) = pipe.peek_available() else {
                self.close();
                return Ok(());
            };
            if avail < 8 {
                return Ok(());
            }
            let (op, frame) = pipe.read_frame()?;
            if !self.answer(op, &frame)? {
                self.close();
                return Ok(());
            }
        }
    }

    fn answer(&self, op: u32, frame: &Value) -> Result<bool, String> {
        if op == 3
            && let Some(ref pipe) = self.pipe
        {
            pipe.write_frame(4, frame)?;
        }
        if op != 2 {
            return Ok(true);
        }
        let msg = frame.get("message").and_then(Value::as_str).unwrap_or("");
        self.set_error(&format!("Discord closed the connection: {msg}"));
        Ok(false)
    }

    fn connect(&mut self) -> Result<bool, String> {
        for i in 0..10 {
            let name = format!("discord-ipc-{i}");
            let Some(candidate) = RpcPipe::open(&name) else {
                continue;
            };
            self.pipe = Some(candidate);
            shared().connected.store(true, Ordering::SeqCst);
            let pipe = self.pipe.as_ref().unwrap();
            pipe.write_frame(0, &json!({ "v": 1, "client_id": CLIENT_ID }))?;
            let (op, answer) = pipe.read_frame()?;
            if op == 1 && answer.get("evt").and_then(Value::as_str) == Some("READY") {
                log::write(&format!("Discord presence connected on {name}"));
                return Ok(true);
            }
            let err = if op == 2 {
                format!(
                    "Discord refused the connection: {}",
                    answer.get("message").and_then(Value::as_str).unwrap_or("")
                )
            } else {
                "Discord did not answer the handshake.".to_string()
            };
            self.set_error(&err);
            log::write(&format!("Discord presence: {err}"));
            self.close();
            return Ok(false);
        }
        self.set_error("Discord is not running.");
        Ok(false)
    }

    fn set_activity(&mut self, activity: &Value) -> Result<bool, String> {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let own_pid = std::process::id();
        let Some(ref pipe) = self.pipe else {
            return Ok(false);
        };
        pipe.write_frame(
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": own_pid, "activity": activity },
                "nonce": nonce,
            }),
        )?;
        for _ in 0..16 {
            let (op, answer) = self.pipe.as_ref().unwrap().read_frame()?;
            if !self.answer(op, &answer)? {
                return Ok(false);
            }
            if op != 1 || answer.get("nonce").and_then(Value::as_str) != Some(nonce.as_str()) {
                continue;
            }
            if answer.get("evt").and_then(Value::as_str) != Some("ERROR") {
                return Ok(true);
            }
            let err = format!(
                "Discord rejected the activity: {}",
                answer
                    .get("data")
                    .and_then(|d| d.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            );
            self.set_error(&err);
            log::write(&format!("Discord presence: {err}"));
            return Ok(false);
        }
        self.set_error("Discord did not answer the activity.");
        Ok(false)
    }

    fn query_roblox_info(&mut self, sighting: &Sighting) {
        let now = Instant::now();
        let refresh = self.roblox_sighting_id.as_deref() != Some(sighting.game_id.as_str())
            || self
                .roblox_checked_at
                .map(|t| now.duration_since(t).as_secs() >= ROBLOX_CHECK_SECONDS)
                .unwrap_or(true);
        if !refresh {
            return;
        }
        self.roblox_sighting_id = Some(sighting.game_id.clone());
        self.roblox_checked_at = Some(now);
        self.roblox = None;
        if let Some(experience) = crate::games::roblox_experiences::playing(&sighting.process) {
            let name = experience.name.unwrap_or_default().trim().to_string();
            if !name.is_empty() {
                let image_url = experience.image_url.filter(|u| u.to_ascii_lowercase().starts_with("https://"));
                self.roblox = Some(RobloxInfo { name, image_url });
            }
        }
    }

    fn desired(&mut self) -> Option<Value> {
        if CLIENT_ID.is_empty() || !is_enabled() || !is_recognition_on() {
            return None;
        }
        let sighting = shared().seen.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        let now_ms = Utc::now().timestamp_millis();
        let last_cap = shared().last_capture_unix_ms.load(Ordering::SeqCst);
        let expired = now_ms - last_cap > CAPTURE_EXPIRY_SECONDS * 1000;
        if expired || !is_process_running(&sighting.process) {
            let mut g = shared().seen.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref() == Some(&sighting) {
                *g = None;
            }
            return None;
        }

        let name = sighting.game_name.clone();
        let mut details = name.clone();
        // the art address may wait on the network, so it is looked up here on the presence thread and never where the capture samples arrive
        let game = crate::games::game_catalog::get(&sighting.game_id).ok().flatten().unwrap_or_else(|| crate::games::game_catalog::Game::simple(&sighting.game_id, &sighting.game_name));
        let mut art = sighting.art_url.clone().or_else(|| crate::games::catalog_artwork::public_url(Some(&game)));
        if sighting.game_id == ROBLOX_ID {
            self.query_roblox_info(&sighting);
            if let Some(ref rb) = self.roblox
                && !rb.name.is_empty()
            {
                details = rb.name.clone();
                if let Some(ref url) = rb.image_url {
                    art = Some(url.clone());
                }
            }
        }

        let release_page = format!(
            "https://github.com/{REPLAYKIT_REPO_OWNER}/{REPLAYKIT_REPO_NAME}/releases/latest"
        );
        let title_str = locales::message("presence.title", &[("game", name.clone())]);
        let clipping_str = locales::message("presence.clipping", &[]);
        let btn_str = locales::message("presence.getReplayKit", &[]);

        Some(json!({
            "type": 0,
            "name": fit_text(&title_str, 128),
            "details": fit_text(&details, 128),
            "state": fit_text(&clipping_str, 128),
            "timestamps": { "start": sighting.start_unix },
            "assets": {
                "large_image": art.as_deref().unwrap_or(NO_ART_ASSET),
                "large_text": fit_text(&name, 128),
                "small_image": LOGO_ASSET,
                "small_text": "ReplayKit",
            },
            "buttons": [
                { "label": fit_text(&btn_str, 32), "url": release_page }
            ],
            "instance": false,
        }))
    }

    fn tick(&mut self) -> Result<(), String> {
        self.drain()?;
        let Some(want) = self.desired() else {
            if self.pipe.is_some() {
                self.close();
                log::write("Discord presence cleared");
            }
            return Ok(());
        };
        let key = want.to_string();
        if self.pipe.is_some() && *shared().sent_key.lock().unwrap_or_else(|e| e.into_inner()) == key {
            return Ok(());
        }
        let now = Instant::now();
        if let Some(sent_at) = self.sent_at
            && now.duration_since(sent_at).as_millis() < MIN_SEND_MS
        {
            return Ok(());
        }
        if self.pipe.is_none() {
            if let Some(retry_at) = self.retry_at
                && now < retry_at
            {
                return Ok(());
            }
            if !self.connect()? {
                self.retry_at = Some(now + Duration::from_secs(RETRY_SECONDS));
                return Ok(());
            }
        }
        self.sent_at = Some(now);
        if self.set_activity(&want)? {
            *shared().sent_key.lock().unwrap_or_else(|e| e.into_inner()) = key;
            self.set_error("");
            let det = want.get("details").and_then(Value::as_str).unwrap_or("");
            log::write(&format!("Discord presence shows {det}"));
        } else {
            self.close();
            self.retry_at = Some(now + Duration::from_secs(RETRY_SECONDS));
        }
        Ok(())
    }
}

fn is_process_running(process_stem: &str) -> bool {
    for entry in win32::list_processes() {
        let stem = Path::new(&entry.exe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&entry.exe_name);
        if stem.eq_ignore_ascii_case(process_stem) {
            return true;
        }
    }
    false
}

fn run() {
    let mut ctx = WorkerCtx::new();
    while !state().is_shutdown() {
        if let Err(err) = ctx.tick() {
            ctx.set_error(&err);
            log::write(&format!("Discord presence: {err}"));
            ctx.close();
            ctx.retry_at = Some(Instant::now() + Duration::from_secs(RETRY_SECONDS));
        }
        wait_wake(TICK_MS);
    }
    ctx.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_discord_ipc_frames() {
        let handshake = json!({ "v": 1, "client_id": CLIENT_ID });
        let bytes = encode_frame(0, &handshake);
        assert!(bytes.len() > 8);
        let hdr: [u8; 8] = bytes[0..8].try_into().unwrap();
        let (op, len) = decode_frame_header(&hdr).unwrap();
        assert_eq!(op, 0);
        assert_eq!(len, bytes.len() - 8);
        let parsed: Value = serde_json::from_slice(&bytes[8..]).unwrap();
        assert_eq!(parsed, handshake);

        // ping frame
        let ping = encode_frame(3, &json!({}));
        let (pop, plen) = decode_frame_header(&ping[0..8].try_into().unwrap()).unwrap();
        assert_eq!(pop, 3);
        assert_eq!(plen, 2);
    }

    #[test]
    fn rejects_invalid_frame_lengths() {
        let mut neg = [0u8; 8];
        neg[4..8].copy_from_slice(&(-1i32).to_le_bytes());
        assert!(decode_frame_header(&neg).is_err());

        let mut big = [0u8; 8];
        big[4..8].copy_from_slice(&((MAX_FRAME_BYTES as i32) + 1).to_le_bytes());
        assert!(decode_frame_header(&big).is_err());
    }

    #[test]
    fn fit_text_pads_short_and_truncates_long_strings() {
        assert_eq!(fit_text("", 128), "  ");
        assert_eq!(fit_text("A", 128), "A ");
        assert_eq!(fit_text("  Hi  ", 128), "Hi");
        let long = "a".repeat(40);
        let fitted = fit_text(&long, 32);
        assert_eq!(fitted.chars().count(), 32);
        assert!(fitted.ends_with('…'));
    }
}
