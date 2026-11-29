// What the plugin says is captured, turned into the game of each clip and screenshot -- the samples, the save boundaries, the tags kept in clips_db, the corrections made on the clips page and the tags of edited clips
use crate::clips::{library, screenshots, util};
use crate::config;
use crate::discord::discord_presence;
use crate::editor::layer_plan::LayerPlan;
use crate::editor::video_plan::VideoPlan;
use crate::games::capture_timeline as timeline;
use crate::games::game_catalog::{self, Game};
use crate::games::{launcher_games, roblox_experiences, steam_games};
use crate::locales;
use crate::log;
use crate::pipe_client;
use crate::settings::schema;
use crate::state::constants;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

const DESKTOP_APPS: &[&str] = &[
    "explorer.exe", "obs64.exe", "obs32.exe", "obsreplaykit.exe", "discord.exe", "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "code.exe", "notepad.exe",
    "taskmgr.exe", "systemsettings.exe", "applicationframehost.exe", "searchhost.exe", "steam.exe", "epicgameslauncher.exe", "vlc.exe", "codex.exe", "chatgpt.exe",
    "powershell.exe", "pwsh.exe", "windowsterminal.exe", "cmd.exe", "spotify.exe", "devenv.exe",
];
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub type Capture = Map<String, Value>;

struct SaveBounds {
    at: i64,
    pieces: Vec<Value>,
}

struct Live {
    last_path: String,
    resolved_at: i64,
    last_game: Option<Game>,
    accepted_at: i64,
    accepted_samples: i64,
    accepted_kind: String,
    saves: HashMap<i64, SaveBounds>,
}

fn live() -> &'static Mutex<Live> {
    static L: OnceLock<Mutex<Live>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(Live { last_path: String::new(), resolved_at: 0, last_game: None, accepted_at: 0, accepted_samples: 0, accepted_kind: "unknown".into(), saves: HashMap::new() }))
}

// the recognition switch of the settings, read from disk once and then kept in step by every settings write instead of read again for each sample; -1 until it is known
static RECOGNITION: AtomicI32 = AtomicI32::new(-1);
static PENDING: AtomicUsize = AtomicUsize::new(0);

pub fn tick_now() -> i64 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount64() as i64 }
}

pub fn set_recognition(on: bool) {
    RECOGNITION.store(i32::from(on), Ordering::SeqCst);
}

pub fn recognition_on() -> bool {
    let known = RECOGNITION.load(Ordering::SeqCst);
    if known >= 0 {
        return known == 1;
    }
    let on = match schema::read_settings_checked() {
        Ok(s) => s.get("gameRecognition").and_then(Value::as_bool).unwrap_or(true),
        Err(_) => return false,
    };
    let _ = RECOGNITION.compare_exchange(-1, i32::from(on), Ordering::SeqCst, Ordering::SeqCst);
    RECOGNITION.load(Ordering::SeqCst) == 1
}

fn file_name_lower(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn desktop_app(path: &str) -> bool {
    DESKTOP_APPS.contains(&file_name_lower(path).as_str())
}

pub fn observe(text: &str) {
    if text.len() > 4000 || !recognition_on() {
        return;
    }
    let Ok(raw) = serde_json::from_str::<Value>(text) else {
        log::write("Capture identity unavailable: JsonReaderException");
        return;
    };
    if !raw.is_object() {
        log::write("Capture identity unavailable: JsonReaderException");
        return;
    }
    let at = raw.get("at").and_then(Value::as_i64).unwrap_or(0);
    let session = raw.get("session").and_then(Value::as_str).unwrap_or("").to_string();
    if at < 0 || (tick_now() - at).abs() > 5000 || session.is_empty() || session.chars().count() > 80 {
        return;
    }
    let kind = raw.get("kind").and_then(Value::as_str).unwrap_or("unknown").to_string();
    let path = raw.get("path").and_then(Value::as_str).unwrap_or("").to_string();
    // the plugin sends a window title and whether it was launched as minecraft only for java, where they tell minecraft from other java programs
    let mut title = raw.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    if title.chars().count() > 256 {
        title.clear();
    }
    let launched = raw.get("minecraft").and_then(Value::as_bool) == Some(true);
    let fullscreen = raw.get("fullscreen").and_then(Value::as_bool) == Some(true);
    let mut game: Option<Game> = None;
    if matches!(kind.as_str(), "game" | "window" | "display") && !path.is_empty() && path.chars().count() < 32768 {
        let mut l = live().lock().unwrap_or_else(|e| e.into_inner());
        // an app that is no game is looked up again only once a minute, as the steam library is read again; until that first read is done a fresh game may still turn up, so it is asked every two seconds
        let lookup = if !title.is_empty() || launched { format!("{path}|{title}{}", if launched { "|minecraft" } else { "" }) } else { path.clone() };
        let wait = if steam_games::settled() && launcher_games::settled() { 60000 } else { 2000 };
        if !lookup.eq_ignore_ascii_case(&l.last_path) || (l.last_game.is_none() && at - l.resolved_at >= wait) {
            l.last_game = None;
            l.last_path = lookup;
            l.resolved_at = at;
            let minecraft = game_catalog::minecraft_java(&path, &title, launched);
            let found = match minecraft.clone() {
                Some(m) => Some(m),
                None if desktop_app(&path) => None,
                None => match game_catalog::find(&path) {
                    Ok(g) => g,
                    Err(e) => {
                        drop(l);
                        timeline::observe(at, &session, "unknown", "", "", "", "");
                        let mut l = live().lock().unwrap_or_else(|e| e.into_inner());
                        l.last_game = None;
                        l.accepted_at = at;
                        l.accepted_samples += 1;
                        l.accepted_kind = "unknown".into();
                        log::write(&format!("Capture identity unavailable: {e}"));
                        return;
                    }
                },
            };
            if let Some(m) = &minecraft {
                if let Some(icon) = game_catalog::minecraft_icon() {
                    game_catalog::cache_icon(m, &icon);
                }
            } else if let Some(g) = &found {
                game_catalog::cache_icon(g, &path);
            }
            l.last_game = found;
        }
        game = l.last_game.clone();
    }
    // a display capture of a known desktop app or an ordinary window is desktop; an unidentified fullscreen app stays unassigned
    let state = if game.is_some() {
        "game"
    } else if kind == "display" && (path.is_empty() || desktop_app(&path) || !fullscreen) {
        "desktop"
    } else {
        "unknown"
    };
    // the plugin says why a sample shows no capture; a capture of a program this catalog does not know is not recognised
    let reason = raw.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
    discord_presence::seen(game.as_ref().map(|g| g.id.as_str()), game.as_ref().map(|g| g.name.as_str()), None, &path, reason != "inactive");
    let why = if state != "unknown" { String::new() } else if kind == "unknown" { reason } else { "not-recognised".into() };
    let app = if why == "not-recognised" { path.as_str() } else { "" };
    timeline::observe(at, &session, state, game.as_ref().map(|g| g.id.as_str()).unwrap_or(""), game.as_ref().map(|g| g.name.as_str()).unwrap_or(""), &why, app);
    let start = raw.get("start").and_then(Value::as_i64).unwrap_or(0);
    let buffer = raw.get("buffer").and_then(Value::as_i64).unwrap_or(0);
    let seconds = raw.get("seconds").and_then(Value::as_i64).unwrap_or(0) as i32;
    let name = if buffer > 0 && start >= buffer && start < at && seconds > 0 && seconds <= 3600 && at - start <= seconds as i64 * 1000 {
        timeline::game_name(Some(&timeline::between(start, at)))
    } else {
        String::new()
    };
    pipe_client::send_capture_name(at, &session, buffer, start, seconds, &name);
    let mut l = live().lock().unwrap_or_else(|e| e.into_inner());
    l.accepted_at = at;
    l.accepted_samples += 1;
    l.accepted_kind = state.into();
}

pub fn status() -> Value {
    let l = live().lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "ok": true, "peer": pipe_client::capture_peer(), "samples": l.accepted_samples, "kind": l.accepted_kind,
        "ageMs": if l.accepted_at > 0 { json!(tick_now() - l.accepted_at) } else { Value::Null },
        "historyEntries": timeline::count(), "pendingSaves": l.saves.len(), "steam": steam_games::status(), "launchers": launcher_games::status(),
    })
}

fn in_screenshots(file: &Path) -> bool {
    file.parent().and_then(|p| p.file_name()).is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(screenshots::FOLDER_NAME))
}

fn owner(file: &Path) -> PathBuf {
    if in_screenshots(file) {
        file.parent().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_default()
    } else {
        library::library_root(file.parent().unwrap_or(Path::new("")))
    }
}

fn key(file: &Path) -> String {
    let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if in_screenshots(file) { format!("{}{name}", screenshots::DB_KEY_PREFIX) } else { name }
}

struct FileStamp {
    bytes: i64,
    written: i64,
    created: i64,
}

fn file_stamp(file: &Path) -> Option<FileStamp> {
    let m = std::fs::metadata(file).ok().filter(|m| m.is_file())?;
    Some(FileStamp { bytes: m.len() as i64, written: util::meta_mtime_ticks(&m), created: util::meta_ctime_ticks(&m) })
}

pub fn read(file: &Path) -> Option<Capture> {
    let capture = crate::clips::clip_store::read_folder(&config::get_db_path(), &owner(file), |db| {
        Ok(db.get(&key(file)).and_then(|e| e.get("capture")).and_then(Value::as_object).cloned())
    })
    .ok()
    .flatten()?;
    current(Some(&capture), file).then_some(capture)
}

fn stamp_matches(stamp: Option<&Value>, bytes: i64, written: i64, created: i64) -> bool {
    let Some(stamp) = stamp.and_then(Value::as_object) else { return false };
    let int = |k: &str| stamp.get(k).filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64);
    int("bytes") == Some(bytes) && int("written") == Some(written) && int("created") == Some(created)
}

pub fn current(capture: Option<&Capture>, file: &Path) -> bool {
    let Some(stamp) = file_stamp(file) else { return false };
    stamp_matches(capture.and_then(|c| c.get("file")), stamp.bytes, stamp.written, stamp.created)
}

pub fn stamp(capture: &mut Capture, file: &Path) {
    if let Some(s) = file_stamp(file) {
        capture.insert("file".into(), json!({ "bytes": s.bytes, "written": s.written, "created": s.created }));
    }
}

pub fn prior_identity(capture: Option<&Capture>, bytes: u64, written: i64, created: i64) -> bool {
    stamp_matches(capture.and_then(|c| c.get("file")), bytes as i64, written, created)
}

fn is_reparse(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0).unwrap_or(true)
}

fn ext_lower(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

pub fn refreshed_retag(file: &Path, bytes: u64, written: i64, created: i64) {
    let bytes = bytes as i64;
    let Ok(file) = std::path::absolute(file) else { return };
    if !constants::is_allowed_ext(&ext_lower(&file)) || !file.is_file() || is_reparse(&file) {
        return;
    }
    let Some(now) = file_stamp(&file) else { return };
    if now.written != written || now.created != created {
        return;
    }
    let _ = library::update_db(
        |db| {
            let Some(capture) = db.get_mut(&key(&file)).and_then(|e| e.get_mut("capture")).and_then(Value::as_object_mut) else { return false };
            if !prior_identity(Some(capture), bytes as u64, written, created) {
                return false;
            }
            stamp(capture, &file);
            true
        },
        Some(&owner(&file)),
    );
}

pub fn public(capture: Option<&Capture>, file: &Path) -> Value {
    let current_capture = capture.filter(|c| current(Some(c), file));
    let mut summary = timeline::describe(current_capture);
    summary.insert("canReset".into(), json!(current_capture.and_then(|c| c.get("original")).is_some_and(Value::is_object)));
    // the name and icon of a roblox experience may have to be fetched, which waits while recognition is off
    if recognition_on()
        && let Some(experience) = roblox_experiences::describe(current_capture, &summary)
    {
        summary.insert("experience".into(), experience);
    }
    // the icon version this clip was made with, when it is of the game the clip goes by
    let pinned = current_capture.and_then(|c| c.get("gameIcon")).and_then(Value::as_object);
    let game = timeline::main_game_id(Some(&summary));
    let version = pinned.and_then(|p| p.get("version")).and_then(Value::as_str);
    if let (Some(game), Some(version)) = (game, version) {
        let pinned_id = pinned.and_then(|p| p.get("id")).map(|v| v.as_str().map(ToOwned::to_owned).unwrap_or_else(|| v.to_string()));
        let icon = format!("{game}-{version}");
        if pinned_id.as_deref() == Some(game.as_str()) && game_catalog::valid_icon_id(&icon) {
            summary.insert("icon".into(), json!(icon));
        }
    }
    Value::Object(summary)
}

// what the clips code calls with a capture it already holds and the path of the file
pub fn public_summary(capture: Option<&Capture>, file: &Path) -> Value {
    public(capture, file)
}

pub fn is_current(capture: Option<&Capture>, file: &Path) -> bool {
    current(capture, file)
}

pub fn forget(file: &Path) {
    let _ = library::update_db(|db| db.remove(&key(file)).is_some(), Some(&owner(file)));
}

fn summary_games(summary: &Map<String, Value>) -> Vec<Game> {
    summary
        .get("games")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|g| Game::simple(g.get("id").and_then(Value::as_str).unwrap_or(""), g.get("name").and_then(Value::as_str).unwrap_or("")))
        .collect()
}

pub fn write(file: &Path, capture: Option<&Capture>, automatic: bool) {
    let Some(capture) = capture else { return };
    if !file.is_file() {
        return;
    }
    let summary = timeline::describe(Some(capture));
    // the clip keeps the icon its game has now, unless it already carries the icon of that same game from the clip it was made from
    let game = timeline::main_game_id(Some(&summary));
    let carried = capture.get("gameIcon").and_then(|g| g.get("id")).map(|v| v.as_str().map(ToOwned::to_owned).unwrap_or_else(|| v.to_string()));
    let version = game.as_ref().filter(|g| carried.as_deref() != Some(g.as_str())).and_then(|g| game_catalog::current_icon(g));
    let result = library::update_db(
        |db| {
            let k = key(file);
            let mut entry = db.get(&k).and_then(Value::as_object).cloned().unwrap_or_default();
            let mut saved = capture.clone();
            if let (Some(g), Some(v)) = (&game, &version) {
                saved.insert("gameIcon".into(), json!({ "id": g, "version": v }));
            }
            stamp(&mut saved, file);
            if let Some(existing) = entry.get_mut("capture").and_then(Value::as_object_mut)
                && current(Some(existing), file)
            {
                let was_corrected = existing.get("manual").and_then(Value::as_bool) == Some(true);
                if automatic && was_corrected {
                    if existing.get("original").is_some_and(Value::is_object) {
                        return false;
                    }
                    existing.insert("original".into(), Value::Object(saved));
                    db.insert(k, Value::Object(entry));
                    return true;
                }
                if saved.get("manual").and_then(Value::as_bool) == Some(true) && !saved.contains_key("original") {
                    let original = if was_corrected { existing.get("original").cloned().unwrap_or(Value::Null) } else { Value::Object(existing.clone()) };
                    saved.insert("original".into(), original);
                }
            }
            entry.insert("capture".into(), Value::Object(saved));
            db.insert(k, Value::Object(entry));
            true
        },
        Some(&owner(file)),
    );
    if let Err(e) = result {
        log::write(&format!("Capture tag was not saved: {e}"));
    }
    if let Err(e) = game_catalog::played(&summary_games(&summary), false) {
        log::write(&format!("Played games not updated: {e}"));
    }
}

// what the clips code calls to tag a file with a capture it holds
pub fn write_capture(file: &Path, capture: &Capture, automatic: bool) {
    write(file, Some(capture), automatic);
}

pub fn read_capture(file: &Path) -> Option<Capture> {
    read(file)
}

pub fn forget_capture(file: &Path) {
    forget(file);
}

pub fn copy(source: &Path, target: &Path) {
    write(target, read(source).as_ref(), false);
}

pub fn matches(row: &Value, game: &str) -> bool {
    if game.is_empty() || game == "all" {
        return true;
    }
    let capture = row.get("capture");
    if matches!(game, "desktop" | "unknown" | "mixed") {
        return capture.and_then(|c| c.get("kind")).and_then(Value::as_str).unwrap_or("unknown") == game;
    }
    capture.and_then(|c| c.get("games")).and_then(Value::as_array).is_some_and(|g| g.iter().any(|x| x.get("id").and_then(Value::as_str) == Some(game)))
}

pub fn library() -> Result<Value, String> {
    let clips = library::get_clips_list(None);
    let shots = screenshots::list().map_err(|e| e.to_string())?;
    let mut games: Vec<(String, Map<String, Value>)> = Vec::new();
    let total = clips.len() + shots.len();
    for file in clips.iter().chain(shots.iter()) {
        let capture = file.get("capture");
        let kind = capture.and_then(|c| c.get("kind")).and_then(Value::as_str).unwrap_or("unknown").to_string();
        let screenshot = file.get("name").and_then(Value::as_str).is_some_and(|n| n.to_lowercase().ends_with(".png"));
        let mut choices: Vec<Value> = capture.and_then(|c| c.get("games")).and_then(Value::as_array).map(|a| a.iter().filter(|g| g.is_object()).cloned().collect()).unwrap_or_default();
        if kind != "game" {
            let name = match kind.as_str() {
                "desktop" => locales::message("clips.desktop", &[]),
                "mixed" => locales::message("clips.mixed", &[]),
                _ => locales::message("clips.unassigned", &[]),
            };
            choices.push(json!({ "id": kind, "name": name }));
        }
        for choice in choices {
            let id = choice.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let index = match games.iter().position(|g| g.0 == id) {
                Some(i) => i,
                None => {
                    let mut entry = Map::new();
                    entry.insert("id".into(), json!(id));
                    entry.insert("name".into(), choice.get("name").cloned().unwrap_or(Value::Null));
                    entry.insert("count".into(), json!(0));
                    entry.insert("clips".into(), json!(0));
                    entry.insert("screenshots".into(), json!(0));
                    games.push((id.clone(), entry));
                    games.len() - 1
                }
            };
            let entry = &mut games[index].1;
            let bump = |entry: &mut Map<String, Value>, k: &str| {
                let n = entry.get(k).and_then(Value::as_i64).unwrap_or(0);
                entry.insert(k.into(), json!(n + 1));
            };
            bump(entry, "count");
            bump(entry, if screenshot { "screenshots" } else { "clips" });
        }
    }
    // the games of the clips there are now join the played ones, which the game picker keeps offering after their clips are gone
    for (id, entry) in games.iter_mut() {
        entry.insert("steamAppId".into(), json!(game_catalog::steam_app_id_for(id)));
    }
    let seen: Vec<Game> = games
        .iter()
        .filter(|(id, _)| game_catalog::valid_id(id))
        .map(|(id, e)| Game::simple(id, e.get("name").and_then(Value::as_str).unwrap_or("")))
        .collect();
    let mut played = game_catalog::played(&seen, false)?;
    played.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let mut listed: Vec<Map<String, Value>> = games.into_iter().map(|(_, e)| e).collect();
    listed.sort_by(|a, b| a.get("name").and_then(Value::as_str).unwrap_or("").cmp(b.get("name").and_then(Value::as_str).unwrap_or("")));
    let hidden: Vec<String> = game_catalog::hidden()?.into_iter().collect();
    Ok(json!({
        "ok": true, "total": total, "clips": clips.len(), "screenshots": shots.len(), "games": listed,
        "played": played.iter().map(Game::json).collect::<Vec<_>>(),
        "roblox": { "id": roblox_experiences::ROBLOX_ID, "name": "Roblox", "experiences": roblox_experiences::library() },
        "hidden": hidden,
    }))
}

fn probe_duration(file: &Path) -> f64 {
    util::probe_video_duration_secs(file).unwrap_or(0.0)
}

pub fn saved(file: &Path, end: i64, duration: f64) {
    if !file.is_file() || end <= 0 {
        return;
    }
    let duration = if duration <= 0.0 { probe_duration(file) } else { duration };
    if !timeline::number(duration) || duration <= 0.0 {
        return;
    }
    let mut capture = timeline::between(end - (duration * 1000.0).round() as i64, end);
    roblox_experiences::attach(&mut capture, end);
    write(file, Some(&capture), true);
}

pub fn bind_save(text: &str) {
    if text.len() > 400_000 || !recognition_on() {
        return;
    }
    let Ok(raw) = serde_json::from_str::<Value>(text) else {
        log::write("Invalid capture save boundary rejected.");
        return;
    };
    let Some(id) = raw.get("id").filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64) else { return };
    let Some(pieces) = raw.get("pieces").and_then(Value::as_array).filter(|p| !p.is_empty() && p.len() <= 500) else { return };
    let now = tick_now();
    let int = |v: Option<&Value>| v.is_some_and(|x| x.is_i64() || x.is_u64());
    if id <= 0 || pieces.iter().any(|p| !p.is_object() || !p.get("path").is_some_and(Value::is_string) || !int(p.get("s")) || !int(p.get("e"))) {
        return;
    }
    let mut l = live().lock().unwrap_or_else(|e| e.into_inner());
    l.saves.retain(|_, v| now - v.at <= 600_000);
    if l.saves.len() >= 32 {
        return;
    }
    l.saves.insert(id, SaveBounds { at: now, pieces: pieces.clone() });
}

pub fn saved_disk(file: &Path, id: i64, files: &[PathBuf], lengths: &[f64], duration: f64) {
    if !recognition_on() {
        return;
    }
    let mut saved: Option<SaveBounds> = None;
    for _ in 0..10 {
        if let Some(s) = live().lock().unwrap_or_else(|e| e.into_inner()).saves.remove(&id) {
            saved = Some(s);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let Some(saved) = saved.filter(|s| tick_now() - s.at <= 600_000 && s.pieces.len() == files.len()) else {
        log::write("Clip saved without capture evidence: no matching native boundary.");
        return;
    };
    for (piece, f) in saved.pieces.iter().zip(files) {
        let a = piece.get("path").and_then(Value::as_str).and_then(|p| std::path::absolute(p).ok());
        let b = std::path::absolute(f).ok();
        let same = matches!((&a, &b), (Some(a), Some(b)) if a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()));
        if !same {
            log::write("Clip saved without capture evidence: native piece list differs.");
            return;
        }
    }
    let mut capture = timeline::pieces(&saved.pieces, lengths, duration);
    let last_end = saved.pieces.last().and_then(|p| p.get("e")).and_then(Value::as_i64).unwrap_or(0);
    roblox_experiences::attach(&mut capture, last_end);
    write(file, Some(&capture), true);
}

pub fn native_file(text: &str) {
    // with recognition off a new file gets no tag, so it is neither probed nor written to the db
    if text.len() > 400_000 || !recognition_on() {
        return;
    }
    if PENDING.fetch_add(1, Ordering::SeqCst) >= 16 {
        PENDING.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    let text = text.to_string();
    std::thread::spawn(move || {
        if let Err(e) = tag_native_file(&text) {
            log::write(&format!("Capture tag was not saved: {e}"));
        }
        PENDING.fetch_sub(1, Ordering::SeqCst);
    });
}

fn tag_native_file(text: &str) -> Result<(), String> {
    let raw: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let path = raw.get("path").and_then(Value::as_str).unwrap_or("");
    let mut end = raw.get("end").and_then(Value::as_i64).unwrap_or(0);
    let root_dir = std::path::absolute(config::get_clip_dir()).map_err(|e| e.to_string())?;
    let root = format!("{}\\", root_dir.to_string_lossy().trim_end_matches('\\'));
    let full = std::path::absolute(path).map_err(|e| e.to_string())?;
    let full_s = full.to_string_lossy().to_string();
    if !full_s.to_lowercase().starts_with(&root.to_lowercase()) || !full.is_file() || is_reparse(&full) {
        return Ok(());
    }
    let extension = ext_lower(&full);
    let parent = full.parent().unwrap_or(Path::new(""));
    let same_dir = |a: &Path, b: &Path| a.to_string_lossy().trim_end_matches('\\').eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'));
    let shots_dir = screenshots::folder(None, false).ok();
    if extension == ".png" && shots_dir.as_deref().is_some_and(|d| same_dir(parent, d)) {
        saved(&full, end, 0.001);
        return Ok(());
    }
    if !constants::is_allowed_ext(&extension) {
        return Ok(());
    }
    library::register_game_folder(&full);
    if !same_dir(parent, Path::new(root.trim_end_matches('\\'))) && !library::is_game_folder(parent) {
        return Ok(());
    }
    // a memory replay whose press the plugin did not see ends where obs started writing it, which is when the file was created; a file older than two minutes is not that save
    if end <= 0 && raw.get("replay").and_then(Value::as_bool) == Some(true)
        && let Some(created) = std::fs::metadata(&full).ok().and_then(|m| m.created().ok())
    {
        let age = SystemTime::now().duration_since(created).map(|d| d.as_millis() as i64).unwrap_or(-1);
        if (0..120_000).contains(&age) {
            end = tick_now() - age;
        }
    }
    let Some(ranges) = raw.get("ranges").and_then(Value::as_array) else {
        saved(&full, end, 0.0);
        return Ok(());
    };
    if ranges.len() > 4096 {
        return Ok(());
    }
    let duration = probe_duration(&full);
    if !timeline::number(duration) || duration <= 0.0 {
        return Ok(());
    }
    let mut position = 0.0;
    let mut intervals: Vec<Value> = Vec::new();
    for range in ranges {
        let start = range.get("s").and_then(Value::as_i64).unwrap_or(0);
        let stop = range.get("e").and_then(Value::as_i64).unwrap_or(0);
        if start < 0 || stop <= start || stop > end || position >= duration {
            continue;
        }
        let capture = timeline::between(start, stop.min(start + ((duration - position) * 1000.0) as i64));
        for interval in capture.get("intervals").and_then(Value::as_array).into_iter().flatten() {
            let s = timeline::read_number(interval.get("s"));
            let e = timeline::read_number(interval.get("e"));
            timeline::add_row(&mut intervals, position + s, position + e, interval);
        }
        position += capture.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    }
    let mut recorded = timeline::pack(duration, intervals, false);
    roblox_experiences::attach(&mut recorded, end);
    write(&full, Some(&recorded), true);
    Ok(())
}

pub fn correct(file: &Path, id: &str, custom_name: &str, duration: f64, universe: &str) -> Result<(), String> {
    if !file.is_file() {
        return Err(locales::message("common.clipNotFound2", &[]));
    }
    let game = if !custom_name.trim().is_empty() {
        Some(game_catalog::custom(custom_name)?)
    } else if id != "desktop" && id != "unknown" {
        Some(game_catalog::get(id)?.ok_or_else(|| locales::message("clips.unknownGame2", &[]))?)
    } else {
        None
    };
    if !universe.is_empty() && game.as_ref().map(|g| g.id.as_str()) != Some(roblox_experiences::ROBLOX_ID) {
        return Err(locales::message("clips.anExperienceMustBelongToRoblox", &[]));
    }
    let experience = if universe.is_empty() { None } else { Some(roblox_experiences::select(universe)?) };
    let duration = correction_duration(file, duration)?;
    let mut rows = Vec::new();
    let kind = if game.is_some() { "game" } else { id };
    timeline::add(&mut rows, 0.0, duration, kind, game.as_ref().map(|g| g.id.as_str()).unwrap_or(""), game.as_ref().map(|g| g.name.as_str()).unwrap_or(""), "", "");
    let mut corrected = correction(duration, rows, read(file).as_ref());
    if let Some(e) = experience {
        corrected.insert("experience".into(), Value::Object(e));
    }
    write(file, Some(&corrected), false);
    if let Some(g) = game {
        game_catalog::played(&[g], true)?;
    }
    Ok(())
}

fn correction_duration(file: &Path, duration: f64) -> Result<f64, String> {
    let duration = if duration <= 0.0 {
        if ext_lower(file) == ".png" { 0.001 } else { probe_duration(file) }
    } else {
        duration
    };
    if !timeline::number(duration) || duration <= 0.0 {
        return Err(locales::message("clips.theClipLengthIsUnavailable", &[]));
    }
    Ok(duration)
}

fn correction(duration: f64, rows: Vec<Value>, previous: Option<&Capture>) -> Capture {
    let mut result = timeline::pack(duration, rows, true);
    let original = previous.and_then(|p| p.get("original")).filter(|o| o.is_object()).cloned().or_else(|| {
        previous.filter(|p| p.get("manual").and_then(Value::as_bool) != Some(true)).map(|p| Value::Object(p.clone()))
    });
    if let Some(o) = original {
        result.insert("original".into(), o);
    }
    result
}

pub fn edit_mix(file: &Path, version: &str, action: &str, id: &str, name: &str) -> Result<Value, String> {
    let add = action == "add";
    let bad = || locales::message("clips.gameDetailsCouldNotBeRead", &[]);
    if !add && (action != "remove" || !game_catalog::valid_id(id)) {
        return Err(bad());
    }
    // the file stays open with read-only sharing while the tag is changed, so it cannot be swapped underneath
    const FILE_SHARE_READ: u32 = 1;
    let _pin = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(file).map_err(|e| e.to_string())?;
    if is_reparse(file) || (!version.is_empty() && crate::clips::clip_renames::version(file).as_deref() != Some(version)) {
        return Err(locales::message("common.clipNotFound2", &[]));
    }
    let game = if add {
        Some(if id.is_empty() { game_catalog::custom(name)? } else { game_catalog::get(id)?.ok_or_else(|| locales::message("clips.unknownGame2", &[]))? })
    } else {
        None
    };
    let mut duration = read(file).and_then(|c| c.get("duration").and_then(Value::as_f64)).unwrap_or(0.0);
    if add {
        duration = correction_duration(file, duration)?;
    }
    let mut result: Option<Capture> = None;
    let mut failure: Option<String> = None;
    let changed = library::update_db(
        |db| {
            let k = key(file);
            let mut entry = db.get(&k).and_then(Value::as_object).cloned().unwrap_or_default();
            let saved = entry.get("capture").and_then(Value::as_object).cloned();
            let previous = saved.filter(|s| current(Some(s), file));
            let length = previous.as_ref().and_then(|p| p.get("duration")).and_then(Value::as_f64).unwrap_or(duration);
            match change_membership(previous.as_ref(), length, game.as_ref(), id) {
                Err(e) => {
                    failure = Some(e);
                    false
                }
                Ok(None) => {
                    result = previous;
                    false
                }
                Ok(Some(mut next)) => {
                    stamp(&mut next, file);
                    entry.insert("capture".into(), Value::Object(next.clone()));
                    db.insert(k, Value::Object(entry));
                    result = Some(next);
                    true
                }
            }
        },
        Some(&owner(file)),
    )
    .map_err(|e| e.to_string())?;
    if let Some(e) = failure {
        return Err(e);
    }
    if changed
        && let Some(g) = &game
        && let Err(e) = game_catalog::played(std::slice::from_ref(g), true)
    {
        log::write(&format!("Played games not updated: {e}"));
    }
    Ok(public(result.as_ref(), file))
}

// none when nothing changes, so the caller keeps the capture it had
fn change_membership(previous: Option<&Capture>, duration: f64, added: Option<&Game>, removed: &str) -> Result<Option<Capture>, String> {
    let summary = timeline::describe(previous);
    let primary = timeline::main_game_id(Some(&summary));
    let mixed = summary.get("kind").and_then(Value::as_str) == Some("mixed");
    let mut members: Vec<Game> = summary_games(&summary).into_iter().filter(|g| mixed || Some(&g.id) == primary.as_ref()).collect();
    match added {
        Some(a) => {
            if members.iter().any(|g| g.id == a.id) {
                return Ok(None);
            }
            if members.len() >= 128 {
                return Err(locales::message("clips.gameDetailsCouldNotBeRead", &[]));
            }
            members.push(a.clone());
        }
        None => {
            let before = members.len();
            members.retain(|g| g.id != removed);
            if members.len() == before {
                return Ok(None);
            }
        }
    }
    let mut rows = Vec::new();
    let single = if members.len() == 1 { Some(members[0].clone()) } else { None };
    if members.len() < 2 {
        let kind = if single.is_some() { "game" } else { "unknown" };
        timeline::add(&mut rows, 0.0, duration, kind, single.as_ref().map(|g| g.id.as_str()).unwrap_or(""), single.as_ref().map(|g| g.name.as_str()).unwrap_or(""), "", "");
    }
    let mut result = correction(duration, rows, previous);
    if members.len() > 1 {
        let mut kept = Vec::new();
        if let Some(p) = previous {
            timeline::place_video_games(&mut kept, &timeline::cut(Some(p), 0.0, duration, 1.0), &summary, 0.0);
        }
        let mut evidence = Vec::new();
        for member in &members {
            let held: Vec<&Value> = kept.iter().filter(|r| r.get("id").and_then(Value::as_str) == Some(member.id.as_str())).collect();
            if held.is_empty() {
                timeline::add(&mut evidence, 0.0, duration, "game", &member.id, &member.name, "", "");
            } else {
                for row in held {
                    timeline::add_row(&mut evidence, timeline::read_number(row.get("s")), timeline::read_number(row.get("e")), row);
                }
            }
        }
        timeline::set_video_games(&mut result, evidence, true);
    } else if let Some(single) = single {
        let earlier = result.get("original").and_then(Value::as_object).cloned();
        let details = if primary.as_deref() == Some(single.id.as_str()) {
            previous.cloned()
        } else if timeline::main_game_id(Some(&timeline::describe(earlier.as_ref()))).as_deref() == Some(single.id.as_str()) {
            earlier
        } else {
            None
        };
        for k in timeline::GAME_DETAIL_KEYS {
            if let Some(detail) = details.as_ref().and_then(|d| d.get(*k)).filter(|d| d.is_object()) {
                result.insert((*k).into(), detail.clone());
            }
        }
    }
    Ok(Some(result))
}

pub fn reset(file: &Path) -> Result<(), String> {
    let capture = read(file);
    let Some(original) = capture.as_ref().and_then(|c| c.get("original")).and_then(Value::as_object).cloned() else {
        return Err(locales::message("clips.theOriginalGameAssignmentIsUnavailable", &[]));
    };
    write(file, Some(&original), false);
    Ok(())
}

struct Details {
    id: Option<String>,
    experience: Option<Value>,
    game_icon: Option<Value>,
}

fn piece_details(summary: &Map<String, Value>, source: Option<&Capture>) -> Details {
    let game = timeline::main_game_id(Some(summary));
    let matches = game.is_some() && game == timeline::main_game_id(Some(&timeline::describe(source)));
    Details {
        id: game,
        experience: if matches { source.and_then(|s| s.get("experience")).cloned() } else { None },
        game_icon: if matches { source.and_then(|s| s.get("gameIcon")).cloned() } else { None },
    }
}

fn carry_details(target: &mut Capture, pieces: &[Details]) {
    let Some(game) = timeline::main_game_id(Some(&timeline::describe(Some(target)))) else { return };
    let matching: Vec<&Details> = pieces.iter().filter(|p| p.id.as_deref() == Some(game.as_str())).collect();
    let Some(first) = matching.first() else { return };
    let universe_of = |e: Option<&Value>| e.filter(|x| x.is_object()).and_then(|x| x.get("universe")).and_then(Value::as_str).map(ToOwned::to_owned);
    if let Some(experience) = first.experience.as_ref().filter(|e| e.is_object())
        && let Some(universe) = universe_of(Some(experience))
        && matching.iter().all(|p| universe_of(p.experience.as_ref()).as_deref() == Some(universe.as_str()))
    {
        target.insert("experience".into(), experience.clone());
    }
    if let Some(icon) = first.game_icon.as_ref().filter(|i| i.is_object())
        && matching.iter().all(|p| p.game_icon.as_ref() == Some(icon))
    {
        target.insert("gameIcon".into(), icon.clone());
    }
}

#[allow(clippy::too_many_arguments)]
pub fn rendered(source: &Path, target: &Path, plan: Option<&VideoPlan>, start: f64, end: f64, speed: f64, screenshot: bool, frame: f64, source_capture: Option<&Capture>, layers: Option<&LayerPlan>) {
    let result = match plan {
        None => {
            let from = if screenshot { frame * speed } else { start };
            let to = if screenshot { frame * speed + 0.001 } else { end };
            let mut result = timeline::cut(source_capture, from, to, if screenshot { 1.0 } else { speed });
            let details = piece_details(&timeline::describe(Some(&result)), source_capture);
            carry_details(&mut result, &[details]);
            result
        }
        Some(plan) => {
            let mut rows = Vec::new();
            let mut original_rows = Vec::new();
            let mut games = Vec::new();
            let mut original_games = Vec::new();
            let mut rendered_details = Vec::new();
            let mut original_details = Vec::new();
            let mut captures: Vec<(PathBuf, Option<Capture>)> = vec![(source.to_path_buf(), source_capture.cloned())];
            let mut corrected = false;
            let mut library = false;
            let (left, right) = if screenshot { (frame, frame + 0.001) } else { (plan.start, plan.end) };

            let mut add_footage = |path: Option<&Path>, at: f64, from: f64, to: f64, rate: f64, main_row: bool| {
                let file = path.unwrap_or(source).to_path_buf();
                let idx = match captures.iter().position(|(p, _)| p.to_string_lossy().eq_ignore_ascii_case(&file.to_string_lossy())) {
                    Some(i) => i,
                    None => {
                        captures.push((file.clone(), read(&file)));
                        captures.len() - 1
                    }
                };
                let original = captures[idx].1.clone();
                let cut = timeline::cut(original.as_ref(), from, to, rate);
                let baseline = cut.get("original").and_then(Value::as_object).cloned();
                corrected |= baseline.is_some();
                let baseline = baseline.unwrap_or_else(|| cut.clone());
                let recorded = original.as_ref().and_then(|o| o.get("original")).and_then(Value::as_object).cloned().or_else(|| original.clone());
                let summary = timeline::describe(Some(&cut));
                let baseline_summary = timeline::describe(Some(&baseline));
                library |= !main_row
                    || !file.to_string_lossy().eq_ignore_ascii_case(&source.to_string_lossy())
                    || timeline::has_video_games(Some(&cut))
                    || timeline::has_video_games(Some(&baseline));
                timeline::place_video_games(&mut games, &cut, &summary, at);
                timeline::place_video_games(&mut original_games, &baseline, &baseline_summary, at);
                rendered_details.push(piece_details(&summary, original.as_ref()));
                original_details.push(piece_details(&baseline_summary, recorded.as_ref()));
                if main_row {
                    for row in cut.get("intervals").and_then(Value::as_array).into_iter().flatten() {
                        timeline::add_row(&mut rows, at + timeline::read_number(row.get("s")), at + timeline::read_number(row.get("e")), row);
                    }
                    for row in baseline.get("intervals").and_then(Value::as_array).into_iter().flatten() {
                        timeline::add_row(&mut original_rows, at + timeline::read_number(row.get("s")), at + timeline::read_number(row.get("e")), row);
                    }
                }
            };

            if screenshot {
                if let Some(piece) = plan.piece_at(frame, speed) {
                    let rate = piece.rate(speed);
                    let from = piece.src_start + (frame - piece.at).max(0.0) * rate;
                    add_footage(piece.path.as_deref(), 0.0, from, piece.src_end.min(from + (right - left) * rate), rate, true);
                }
            } else {
                for part in plan.parts(speed) {
                    let piece = &plan.pieces[part.piece_idx];
                    add_footage(piece.path.as_deref(), part.a - left, part.src_a, part.src_b, piece.rate(speed), true);
                }
            }
            if let Some(layers) = layers {
                for layer in layers.clip_spans(left - plan.start, right - plan.start, screenshot) {
                    add_footage(Some(&layer.path), layer.at + plan.start - left, layer.src, layer.src + (layer.end - layer.at) * layer.speed, layer.speed, false);
                }
            }
            drop(add_footage);
            let mut result = timeline::pack(right - left, rows, false);
            if library {
                timeline::set_video_games(&mut result, games, false);
            }
            carry_details(&mut result, &rendered_details);
            if corrected {
                result.insert("manual".into(), json!(true));
                let mut baseline = timeline::pack(right - left, original_rows, false);
                if library {
                    timeline::set_video_games(&mut baseline, original_games, false);
                }
                carry_details(&mut baseline, &original_details);
                result.insert("original".into(), Value::Object(baseline));
            }
            result
        }
    };
    write(target, Some(&result), false);
}

// the clips code asks whether a filter value names a game a tag can carry
pub fn valid_game_id(id: &str) -> bool {
    game_catalog::valid_id(id)
}

pub fn matches_game(row: &Value, game: &str) -> bool {
    matches(row, game)
}
