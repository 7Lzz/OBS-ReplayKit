// discord go-live log watcher holding share audio to avoid echo
use crate::discord::share_window;
use crate::log;
use crate::pipe_client;
use crate::shared_values::DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS;
use crate::state::state;
use crate::win32;
use chrono::{Local, NaiveDateTime, TimeZone};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

const POLL_MS: u64 = 2000;
const CURRENT_LOG: &str = "discord-webrtc_0";
const PREVIOUS_LOG: &str = "discord-webrtc_1";
const STREAM_MARKER: &str = "SetScreenshare: ";
const AUDIO_START_MARKER: &str = "Application loopback capture started for pid ";
const AUDIO_STOP_MARKER: &str = "Application loopback capture stopped for pid ";
const STATS_MARKER: &str = "[stream] Outbound screen share stats";
const QUIET_SECONDS: i64 = 30;
const TIME_FORMAT_LEN: usize = 23; // "yyyy-MM-dd HH:mm:ss.fff"

#[derive(Clone, Debug, Default)]
struct Tail {
    file: String,
    offset: u64,
    streaming: bool,
    audio_pid: i32,
    last_seen: Option<chrono::DateTime<Local>>,
}

#[derive(Default)]
struct StreamState {
    started: bool,
    held: bool,
    reason: String,
    tails: HashMap<String, Tail>,
    reported: HashSet<String>,
}

fn gate() -> &'static Mutex<StreamState> {
    static GATE: OnceLock<Mutex<StreamState>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(StreamState::default()))
}

pub fn start() {
    {
        let mut g = gate().lock().unwrap_or_else(|e| e.into_inner());
        if g.started {
            return;
        }
        g.started = true;
    }
    let _ = std::thread::Builder::new()
        .name("discord-stream".into())
        .spawn(run_loop);
}

pub fn held() -> bool {
    gate().lock().unwrap_or_else(|e| e.into_inner()).held
}

pub fn state_json() -> Value {
    let g = gate().lock().unwrap_or_else(|e| e.into_inner());
    let clients: Vec<Value> = g
        .tails
        .iter()
        .map(|(k, v)| {
            json!({
                "client": k,
                "streaming": v.streaming,
                "audioPid": v.audio_pid,
                "lastSeen": v.last_seen.map(|dt| dt.to_rfc3339()),
            })
        })
        .collect();
    json!({
        "ok": true,
        "held": g.held,
        "reason": g.reason,
        "shareWindowPid": share_window::known_pid(),
        "clients": clients,
    })
}

fn run_loop() {
    while !state().is_shutdown() {
        let why = poll();
        publish(&why);
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

fn report_once(where_tag: &str, message: &str) {
    let key = format!("{where_tag}:{message}");
    let inserted = gate().lock().unwrap_or_else(|e| e.into_inner()).reported.insert(key);
    if inserted {
        log::write(&format!("Discord stream check, {where_tag}: {message}"));
    }
}

fn poll() -> String {
    let flags = crate::discord::get_share_preview_flags_compat();
    let enabled = flags.get("enabled").and_then(Value::as_bool) == Some(true);
    if !enabled {
        gate().lock().unwrap_or_else(|e| e.into_inner()).tails.clear();
        return String::new();
    }
    let app_data = match std::env::var("APPDATA") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => return String::new(),
    };
    let share_pid = share_window::known_pid();
    let now = Local::now();
    let mut why = String::new();

    for program in DESKTOP_EXCLUSIONS_DISCORD_PROGRAMS {
        let process = Path::new(program)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(program);
        let client = process.to_ascii_lowercase();
        let folder = app_data.join(&client).join("logs");
        let tail = match read_client_log(&folder, &client) {
            Ok(t) => {
                let prefix = format!("{client}:");
                gate().lock().unwrap_or_else(|e| e.into_inner()).reported.retain(|r| !r.starts_with(&prefix));
                t
            }
            Err(e) => {
                report_once(&client, &e);
                gate().lock().unwrap_or_else(|e| e.into_inner()).tails.remove(&client);
                continue;
            }
        };
        let Some(tail) = tail else {
            continue;
        };
        if !why.is_empty() || !tail.streaming || tail.audio_pid == 0 || tail.audio_pid == share_pid {
            continue;
        }
        let quiet = tail
            .last_seen
            .map(|ls| now.signed_duration_since(ls).num_seconds() > QUIET_SECONDS)
            .unwrap_or(true);
        if quiet {
            continue;
        }
        if !is_process_running(process) {
            continue;
        }
        let target = if tail.audio_pid == 1 {
            "the whole screen".to_string()
        } else {
            format!("pid {}", tail.audio_pid)
        };
        why = format!("{client} streams the sound of {target}");
    }
    why
}

fn publish(why: &str) {
    let now = !why.is_empty();
    let changed = {
        let mut g = gate().lock().unwrap_or_else(|e| e.into_inner());
        let ch = now != g.held;
        g.held = now;
        g.reason = why.to_string();
        ch
    };
    if changed {
        if now {
            log::write(&format!(
                "Discord {why}, so the share audio is held and Desktop Audio is not monitored"
            ));
        } else {
            log::write("Discord no longer streams another window with sound, so the share audio is back");
        }
    }
    pipe_client::send_share_audio_hold(now);
}

fn open_shared(path: &Path) -> std::io::Result<File> {
    // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
    OpenOptions::new().read(true).share_mode(7).open(path)
}

fn file_identity(file: &File) -> std::io::Result<String> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle() as _), &mut info).is_ok()
    };
    if !ok {
        return Err(std::io::Error::other(format!("could not identify {CURRENT_LOG}")));
    }
    Ok(format!(
        "{:08x}:{:08x}{:08x}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    ))
}

fn read_client_log(folder: &Path, client: &str) -> Result<Option<Tail>, String> {
    let current = folder.join(CURRENT_LOG);
    if !current.is_file() {
        gate().lock().unwrap_or_else(|e| e.into_inner()).tails.remove(client);
        return Ok(None);
    }
    let mut stream = open_shared(&current).map_err(|e| e.to_string())?;
    let identity = file_identity(&stream).map_err(|e| e.to_string())?;
    let len = stream.metadata().map_err(|e| e.to_string())?.len();
    let existing = gate().lock().unwrap_or_else(|e| e.into_inner()).tails.get(client).cloned();

    let mut tail = match existing {
        Some(t) if t.file == identity && len >= t.offset => t,
        _ => {
            let mut fresh = Tail {
                file: identity,
                offset: 0,
                streaming: false,
                audio_pid: 0,
                last_seen: None,
            };
            let prev = folder.join(PREVIOUS_LOG);
            if prev.is_file()
                && let Ok(mut older) = open_shared(&prev)
            {
                let _ = read_lines(&mut older, 0, &mut fresh);
            }
            fresh
        }
    };
    tail.offset = read_lines(&mut stream, tail.offset, &mut tail).map_err(|e| e.to_string())?;
    gate().lock().unwrap_or_else(|e| e.into_inner()).tails.insert(client.to_string(), tail.clone());
    Ok(Some(tail))
}

fn read_lines(stream: &mut File, offset: u64, tail: &mut Tail) -> std::io::Result<u64> {
    stream.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut line: Vec<u8> = Vec::with_capacity(512);
    let mut pos = offset;
    let mut line_end = offset;
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            pos += 1;
            if b != b'\n' {
                if line.len() < 2048 {
                    line.push(b);
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            apply_line(&text, tail);
            line.clear();
            line_end = pos;
        }
    }
    Ok(line_end)
}

fn apply_line(line: &str, tail: &mut Tail) {
    if let Some(at) = line.find(STREAM_MARKER) {
        let value = line[at + STREAM_MARKER.len()..].trim();
        tail.streaming = !value.is_empty() && !value.trim_start_matches('0').is_empty();
        if tail.streaming {
            parse_seen(line, tail);
        } else {
            tail.audio_pid = 0;
        }
        return;
    }
    if line.contains(STATS_MARKER) {
        parse_seen(line, tail);
        return;
    }
    if let Some(started) = try_pid(line, AUDIO_START_MARKER) {
        tail.audio_pid = started;
        return;
    }
    if let Some(stopped) = try_pid(line, AUDIO_STOP_MARKER)
        && stopped == tail.audio_pid
    {
        tail.audio_pid = 0;
    }
}

fn parse_seen(line: &str, tail: &mut Tail) {
    if line.len() > TIME_FORMAT_LEN + 1
        && line.as_bytes()[0] == b'['
        && let Ok(naive) = NaiveDateTime::parse_from_str(&line[1..1 + TIME_FORMAT_LEN], "%Y-%m-%d %H:%M:%S%.3f")
        && let Some(local) = Local.from_local_datetime(&naive).earliest()
    {
        tail.last_seen = Some(local);
    }
}

fn try_pid(line: &str, marker: &str) -> Option<i32> {
    let at = line.find(marker)?;
    let rest = &line[at + marker.len()..];
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let pid = rest[..digits_len].parse::<i32>().ok()?;
    if pid > 0 { Some(pid) } else { None }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_discord_webrtc_stream_and_audio_lines() {
        let mut tail = Tail::default();
        apply_line("[2026-11-19 19:54:08.647] [info] SetScreenshare: 000001A2B3C4", &mut tail);
        assert!(tail.streaming);
        assert!(tail.last_seen.is_some());

        apply_line("[2026-11-19 19:54:09.100] Application loopback capture started for pid 4242", &mut tail);
        assert_eq!(tail.audio_pid, 4242);

        apply_line("[2026-11-19 19:54:19.100] [stream] Outbound screen share stats: ...", &mut tail);
        assert!(tail.streaming);

        apply_line("[2026-11-19 19:54:25.000] Application loopback capture stopped for pid 4242", &mut tail);
        assert_eq!(tail.audio_pid, 0);

        apply_line("[2026-11-19 19:54:26.000] SetScreenshare: 0000000000000000", &mut tail);
        assert!(!tail.streaming);
    }
}
