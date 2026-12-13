// The roblox experience a roblox clip was made in: the roblox player logs every join with its universe and every return to the app or shutdown; the name and icon of an experience come from the public roblox web api, kept in game_mappings.json and game-icons, and each clip keeps the icon and name it was made with
use crate::clips::{self, clip_store, util};
use crate::games::capture_timeline;
use crate::games::clip_games;
use crate::games::game_catalog;
use crate::locales;
use crate::log;
use crate::winhttp;
use chrono::{DateTime, NaiveDateTime, SecondsFormat, TimeDelta, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

pub const ROBLOX_ID: &str = "363445589247131668";
const CACHE_KEY: &str = "@roblox";
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;
// a new clip is given the icon the experience has now when roblox was asked within this time, so an experience is asked about at most once an hour however much it is clipped
const REFRESH_SECS: i64 = 3600;
// every request to roblox, across all experiences, stays under this many a minute; the limits roblox publishes for its thumbnail service are a hundred and more a minute
const REQUESTS_PER_MINUTE: usize = 30;
// how many experiences one request asks about, the batch size the roblox games and thumbnails apis take
const BATCH: usize = 50;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn join_line() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,7})?Z),[^\[]*\[FLog::GameJoinLoadTime\] Report game_join_loadtime: placeid:(\d{1,20}),.*?universeid:(\d{1,20})", &R)
}

fn leave_line() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d{1,7})?Z),[^\[]*\[FLog::SessionTransitionFSM\] (?:Entered app session|Tearing down)\.", &R)
}

fn log_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"(?i)_(\d{8}T\d{6}Z)_Player_[0-9A-Fa-f]{1,16}(?:_last)?\.log$", &R)
}

pub fn valid_universe(id: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\A[0-9]{1,20}\z", &R).is_match(id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Visit {
    at: DateTime<Utc>,
    universe: Option<String>,
    place: Option<String>,
}

const VISIT_LOG_CACHE_MAX: usize = 16;

struct CachedLogVisits {
    len: u64,
    mtime_ns: u128,
    last_used: u64,
    visits: Vec<Visit>,
}

#[derive(Default)]
struct VisitLogCache {
    entries: HashMap<PathBuf, CachedLogVisits>,
    clock: u64,
}

fn visit_log_cache() -> &'static Mutex<VisitLogCache> {
    static C: OnceLock<Mutex<VisitLogCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(VisitLogCache::default()))
}

fn meta_mtime_ns(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn parse_log_visits(started: DateTime<Utc>, file: &Path) -> Option<Vec<Visit>> {
    let meta = std::fs::metadata(file).ok()?;
    let len = meta.len();
    let mtime_ns = meta_mtime_ns(&meta);
    {
        let mut cache = visit_log_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.clock = cache.clock.wrapping_add(1);
        let tick = cache.clock;
        if let Some(entry) = cache.entries.get_mut(file)
            && entry.len == len
            && entry.mtime_ns == mtime_ns
        {
            entry.last_used = tick;
            return Some(entry.visits.clone());
        }
    }

    let f = std::fs::File::open(file).ok()?;
    let mut parsed = vec![Visit { at: started, universe: None, place: None }];
    if len <= MAX_LOG_BYTES {
        let mut reader = BufReader::new(f);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf);
            let line = line.trim_end_matches(['\r', '\n']);
            if !line.contains("game_join_loadtime") && !line.contains("SessionTransitionFSM") {
                continue;
            }
            if let Some(j) = join_line().captures(line) {
                if let Some(at) = parse_time(&j[1]) {
                    parsed.push(Visit {
                        at,
                        universe: Some(j[3].to_string()),
                        place: Some(j[2].to_string()),
                    });
                }
            } else if let Some(l) = leave_line().captures(line)
                && let Some(at) = parse_time(&l[1])
            {
                parsed.push(Visit { at, universe: None, place: None });
            }
        }
    }

    let mut cache = visit_log_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.clock = cache.clock.wrapping_add(1);
    let tick = cache.clock;
    if !cache.entries.contains_key(file)
        && cache.entries.len() >= VISIT_LOG_CACHE_MAX
        && let Some(oldest_key) = cache
            .entries
            .iter()
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone())
    {
        cache.entries.remove(&oldest_key);
    }
    cache.entries.insert(
        file.to_path_buf(),
        CachedLogVisits {
            len,
            mtime_ns,
            last_used: tick,
            visits: parsed.clone(),
        },
    );
    Some(parsed)
}

fn local_app_data() -> PathBuf {
    crate::games::sys::known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_default()
}

fn is_reparse(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0).unwrap_or(false)
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text).ok().map(|d| d.with_timezone(&Utc))
}

// the joins and leaves of the newest player logs, oldest first; roblox keeps its log open, so the times in the file names are read instead of the write times the files show
fn visits(until: DateTime<Utc>, launch: Option<DateTime<Utc>>) -> Vec<Visit> {
    let local = local_app_data();
    // the roblox installer and launchers like bloxstrap log under Roblox\logs; the microsoft store app logs inside its package
    let mut dirs = vec![local.join("Roblox").join("logs")];
    if let Ok(rd) = std::fs::read_dir(local.join("Packages")) {
        dirs.extend(
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name().to_string_lossy().to_uppercase().starts_with("ROBLOXCORPORATION.ROBLOX_"))
                .take(4)
                .map(|e| e.path().join("LocalState").join("logs")),
        );
    }
    visits_in_dirs(&dirs, until, launch)
}

fn visits_in_dirs(dirs: &[PathBuf], until: DateTime<Utc>, launch: Option<DateTime<Utc>>) -> Vec<Visit> {
    let mut visits = Vec::new();
    let mut logs: Vec<(DateTime<Utc>, PathBuf)> = Vec::new();
    for dir in dirs {
        if !dir.is_dir() || is_reparse(dir) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for entry in rd
            .flatten()
            .filter(|e| {
                if !e.file_type().is_ok_and(|t| !t.is_dir()) {
                    return false;
                }
                let n = e.file_name().to_string_lossy().to_lowercase();
                n.contains("_player_") && n.ends_with(".log")
            })
            .take(2000)
        {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(c) = log_name().captures(&name) else { continue };
            let Ok(naive) = NaiveDateTime::parse_from_str(&c[1], "%Y%m%dT%H%M%SZ") else { continue };
            let started = naive.and_utc();
            if started <= until && launch.is_none_or(|l| started >= l) {
                logs.push((started, entry.path()));
            }
        }
    }
    logs.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    logs.truncate(4);
    logs.sort_by_key(|a| a.0);
    for (started, file) in logs {
        if let Some(parsed) = parse_log_visits(started, &file) {
            visits.extend(parsed);
        }
    }
    visits.sort_by_key(|a| a.at);
    visits
}

// the experience joined last before the clip ended that the clip still overlaps; none when the player was in the app menu or roblox was closed the whole time
fn during(start: DateTime<Utc>, end: DateTime<Utc>, launch: Option<DateTime<Utc>>) -> Option<Visit> {
    let mut current: Option<Visit> = None;
    let mut left: Option<DateTime<Utc>> = None;
    for visit in visits(end, launch) {
        if visit.at > end {
            break;
        }
        if visit.universe.is_some() {
            current = Some(visit);
            left = None;
        } else if current.is_some() && left.is_none() {
            left = Some(visit.at);
        }
    }
    current.filter(|_| left.is_none_or(|l| l > start))
}

#[derive(Clone, Default)]
struct Entry {
    name: Option<String>,
    icon: Option<String>,
    url: Option<String>,
    checked: Option<DateTime<Utc>>,
    retry_at: Option<DateTime<Utc>>,
    misses: u32,
}

#[derive(Default)]
struct Store {
    cache: HashMap<String, Entry>,
    due: Vec<String>,
    unpinned: Vec<String>,
    sent: VecDeque<DateTime<Utc>>,
    loaded: bool,
    started: bool,
    blocked_until: Option<DateTime<Utc>>,
    failures: u32,
    woken: bool,
}

fn gate() -> &'static (Mutex<Store>, Condvar) {
    static G: OnceLock<(Mutex<Store>, Condvar)> = OnceLock::new();
    G.get_or_init(|| (Mutex::new(Store::default()), Condvar::new()))
}

fn lock() -> std::sync::MutexGuard<'static, Store> {
    gate().0.lock().unwrap_or_else(|e| e.into_inner())
}

fn fresh(entry: &Entry, now: DateTime<Utc>) -> bool {
    entry.checked.is_some_and(|c| now - c < TimeDelta::seconds(REFRESH_SECS))
}

// a roblox clip just tagged from the live timeline gets the experience it was made in, with the icon and name the experience has now when they were looked up within the hour; otherwise the worker looks them up and pins them to the clip afterwards
pub fn attach(capture: &mut Map<String, Value>, end_tick: i64) {
    let summary = capture_timeline::describe(Some(capture));
    if capture_timeline::main_game_id(Some(&summary)).as_deref() != Some(ROBLOX_ID) || end_tick <= 0 {
        return;
    }
    let duration = capture.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let dur_ms = if duration.is_finite() { (duration.clamp(0.0, 604_800.0) * 1000.0) as i64 } else { 0 };
    let ago = (clip_games::tick_now() - end_tick).max(0);
    let end = Utc::now() - TimeDelta::milliseconds(ago);
    let start = end - TimeDelta::milliseconds(dur_ms);
    let Some(visit) = during(start, end, None) else { return };
    let universe = visit.universe.unwrap_or_default();
    let mut experience = Map::new();
    experience.insert("universe".into(), json!(universe));
    experience.insert("place".into(), json!(visit.place));
    load();
    {
        let mut s = lock();
        let now = Utc::now();
        match s.cache.get(&universe).filter(|k| k.icon.is_some() && fresh(k, now)).cloned() {
            Some(known) => {
                experience.insert("icon".into(), json!(known.icon));
                experience.insert("name".into(), json!(known.name));
            }
            None => want(&mut s, &universe, true),
        }
    }
    capture.insert("experience".into(), Value::Object(experience));
}

// what the clips page shows of a roblox clip: the icon and name pinned to it, or while those are being looked up the newest known ones
pub fn describe(capture: Option<&Map<String, Value>>, summary: &Map<String, Value>) -> Option<Value> {
    let experience = capture.and_then(|c| c.get("experience")).and_then(Value::as_object)?;
    let universe = experience.get("universe").and_then(Value::as_str)?.to_string();
    if capture_timeline::main_game_id(Some(summary)).as_deref() != Some(ROBLOX_ID) || !valid_universe(&universe) {
        return None;
    }
    let mut icon = experience.get("icon").and_then(Value::as_str).filter(|i| game_catalog::valid_icon_version(i)).map(ToOwned::to_owned);
    let mut name = experience.get("name").and_then(Value::as_str).map(ToOwned::to_owned);
    if icon.is_none() || name.is_none() {
        load();
        let mut s = lock();
        if let Some(known) = s.cache.get(&universe) {
            icon = icon.or_else(|| known.icon.clone());
            name = name.or_else(|| known.name.clone());
        }
        want(&mut s, &universe, false);
    }
    Some(json!({ "id": icon.map(|i| icon_id(&universe, &i)).unwrap_or_default(), "universe": universe, "name": name.unwrap_or_default() }))
}

pub fn library() -> Vec<Value> {
    load();
    let s = lock();
    let mut rows: Vec<(&String, &Entry)> = s.cache.iter().filter(|(_, e)| e.name.as_deref().is_some_and(|n| !n.trim().is_empty())).collect();
    rows.sort_by_key(|a| a.1.name.as_deref().unwrap_or("").to_lowercase());
    rows.into_iter()
        .map(|(u, e)| json!({ "universe": u, "name": e.name, "id": e.icon.as_deref().map(|i| icon_id(u, i)).unwrap_or_default() }))
        .collect()
}

pub fn select(universe: &str) -> Result<Map<String, Value>, String> {
    if !valid_universe(universe) {
        return Err(locales::message("clips.invalidRobloxExperience", &[]));
    }
    load();
    let s = lock();
    let known = s.cache.get(universe).filter(|k| k.name.as_deref().is_some_and(|n| !n.trim().is_empty())).ok_or_else(|| locales::message("clips.unknownRobloxExperience", &[]))?;
    let mut experience = Map::new();
    experience.insert("universe".into(), json!(universe));
    experience.insert("name".into(), json!(known.name));
    if let Some(icon) = &known.icon {
        experience.insert("icon".into(), json!(icon));
    }
    Ok(experience)
}

pub fn icon_id(universe: &str, version: &str) -> String {
    format!("roblox-{universe}-{version}")
}

// the file is read before the gate is taken, since writes of the same file take the gate inside its file lock
fn load() {
    if lock().loaded {
        return;
    }
    let stored = match clip_store::read(&game_catalog::custom_file(), |db| Ok(db.get(CACHE_KEY).and_then(Value::as_object).cloned()), 1024 * 1024) {
        Ok(s) => s,
        Err(e) => {
            log::write(&format!("Roblox experiences unreadable: {e}"));
            None
        }
    };
    let mut s = lock();
    if s.loaded {
        return;
    }
    s.loaded = true;
    for (universe, value) in stored.into_iter().flatten() {
        if !valid_universe(&universe) || !value.is_object() {
            continue;
        }
        let text = |k: &str| value.get(k).and_then(Value::as_str).map(ToOwned::to_owned);
        let entry = Entry {
            name: text("name"),
            icon: text("icon").filter(|i| game_catalog::valid_icon_version(i)),
            url: text("url"),
            checked: text("checked").and_then(|c| parse_time(&c)),
            ..Default::default()
        };
        s.cache.insert(universe, entry);
    }
}

fn start_worker(s: &mut Store) {
    if !s.started {
        s.started = true;
        std::thread::Builder::new().name("roblox-experiences".into()).spawn(work).ok();
    }
    s.woken = true;
    gate().1.notify_all();
}

// asks the worker about an experience: a new clip wants the current icon, so it is due once the last answer is older than the refresh; a clip still waiting for its icon only when nothing is known yet
fn want(s: &mut Store, universe: &str, new_clip: bool) {
    let now = Utc::now();
    let entry = s.cache.get(universe).cloned();
    let known = entry.as_ref().is_some_and(|e| e.icon.is_some());
    if known && !(new_clip && !entry.as_ref().is_some_and(|e| fresh(e, now))) {
        if !new_clip {
            pin_later(s, universe);
        }
        return;
    }
    if s.due.len() >= 1000 || s.due.iter().any(|d| d == universe) {
        return;
    }
    s.due.push(universe.to_string());
    start_worker(s);
}

// a clip tagged before its icon was known gets the known one pinned by the next pass of the worker
fn pin_later(s: &mut Store, universe: &str) {
    if s.unpinned.len() < 1000 && !s.unpinned.iter().any(|u| u == universe) {
        s.unpinned.push(universe.to_string());
        start_worker(s);
    }
}

enum Failure {
    RateLimited(Duration),
    Other(String),
}

fn rate_limit_wait(blocked_until: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Duration {
    match blocked_until {
        Some(until) if until > now => (until - now)
            .to_std()
            .unwrap_or(Duration::from_secs(1))
            .clamp(Duration::from_secs(1), Duration::from_secs(60)),
        _ => Duration::from_secs(60),
    }
}

fn work() {
    while !crate::state::state().shutdown.load(Ordering::Relaxed) {
        {
            let (m, cv) = gate();
            let guard = m.lock().unwrap_or_else(|e| e.into_inner());
            let wait_for = rate_limit_wait(guard.blocked_until, Utc::now());
            let (mut guard, _) = cv.wait_timeout_while(guard, wait_for, |s| !s.woken).unwrap_or_else(|e| e.into_inner());
            guard.woken = false;
        }
        let pins: Vec<String> = std::mem::take(&mut lock().unpinned);
        if !pins.is_empty() {
            pin(&pins);
        }
        if !clip_games::recognition_on() {
            continue;
        }
        let batch: Vec<String> = {
            let mut s = lock();
            let now = Utc::now();
            if s.blocked_until.is_some_and(|b| now < b) || s.due.is_empty() {
                continue;
            }
            let mut batch: Vec<String> = s
                .due
                .iter()
                .filter(|u| s.cache.get(*u).is_none_or(|e| e.retry_at.is_none_or(|r| r <= now)))
                .take(BATCH)
                .cloned()
                .collect();
            while s.sent.front().is_some_and(|t| now - *t > TimeDelta::seconds(60)) {
                s.sent.pop_front();
            }
            // a pass sends two api requests and at most one image per experience, so it waits until the minute has room for that
            if batch.is_empty() || s.sent.len() + 2 + batch.len() > REQUESTS_PER_MINUTE {
                batch.truncate(REQUESTS_PER_MINUTE.saturating_sub(s.sent.len() + 2));
                if batch.is_empty() {
                    continue;
                }
            }
            batch
        };
        match fetch(&batch) {
            Ok(()) => {
                // an experience whose icon is still in moderation stays queued for its retry
                {
                    let mut s = lock();
                    s.failures = 0;
                    let now = Utc::now();
                    let keep: HashSet<String> = batch.iter().filter(|u| s.cache.get(*u).is_some_and(|e| e.retry_at.is_some_and(|r| r > now))).cloned().collect();
                    let done: HashSet<&String> = batch.iter().filter(|u| !keep.contains(*u)).collect();
                    s.due.retain(|u| !done.contains(u));
                }
                pin(&batch);
                clips::invalidate_clips_cache();
            }
            Err(Failure::RateLimited(wait)) => {
                lock().blocked_until = Some(Utc::now() + TimeDelta::from_std(wait).unwrap_or(TimeDelta::seconds(60)));
                log::write(&format!("Roblox asked to wait {} s before more experience lookups", wait.as_secs()));
            }
            Err(Failure::Other(e)) => {
                // anything else, a block in front of the api or roblox being down, waits a minute and twice as long after every failure in a row, up to an hour
                let minutes = {
                    let mut s = lock();
                    s.failures = (s.failures + 1).min(7);
                    let minutes = 60i64.min(1 << (s.failures - 1));
                    s.blocked_until = Some(Utc::now() + TimeDelta::minutes(minutes));
                    minutes
                };
                log::write(&format!("Roblox experience lookup failed ({e}), next try in {minutes} min"));
            }
        }
    }
}

struct SendResponse {
    status: u16,
    content_length: Option<u64>,
    body: Vec<u8>,
}

fn send(url: &str) -> Result<SendResponse, Failure> {
    lock().sent.push_back(Utc::now());
    let mut body = Vec::new();
    let head = winhttp::request_with_head(
        "GET",
        url,
        &[("User-Agent", "OBSReplayKit")],
        None,
        15_000,
        false,
        |h| h.status != 429 && h.content_length.is_none_or(|l| l <= 1024 * 1024),
        |chunk| {
            let room = (1024usize * 1024 + 1).saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            Ok(body.len() <= 1024 * 1024)
        },
    )
    .map_err(Failure::Other)?;
    if head.status == 429 {
        // roblox says how long to wait in retry-after, or in x-ratelimit-reset as seconds; without either a minute, and never more than an hour
        let wait = head
            .retry_after
            .as_deref()
            .and_then(crate::games::catalog_artwork::parse_retry_after)
            .or_else(|| head.ratelimit_reset.as_deref().and_then(|r| r.trim().parse::<f64>().ok()).filter(|s| s.is_finite()).map(|s| Duration::from_secs_f64(s.max(0.0))))
            .unwrap_or(Duration::from_secs(60));
        return Err(Failure::RateLimited(wait.clamp(Duration::from_secs(10), Duration::from_secs(3600))));
    }
    Ok(SendResponse { status: head.status, content_length: head.content_length, body })
}

fn get_json(url: &str) -> Result<Value, Failure> {
    let response = send(url)?;
    if !(200..300).contains(&response.status) {
        return Err(Failure::Other(format!("HTTP {}", response.status)));
    }
    if response.content_length.is_some_and(|l| l > 1024 * 1024) || response.body.len() > 1024 * 1024 {
        return Err(Failure::Other(locales::message("clips.answerTooLarge", &[])));
    }
    serde_json::from_slice(&response.body).map_err(|e| Failure::Other(e.to_string()))
}

fn data_rows(v: &Value) -> Vec<Value> {
    v.get("data").and_then(Value::as_array).map(|a| a.iter().filter(|r| r.is_object()).cloned().collect()).unwrap_or_default()
}

fn token_text(v: Option<&Value>) -> Option<String> {
    v.map(|t| match t {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

// asks roblox about a batch: one request for the names, one for the icon addresses, and an image only for an icon whose address changed, which is how roblox shows a new icon; an old icon stays on disk for the clips made with it
fn fetch(batch: &[String]) -> Result<(), Failure> {
    if !clip_games::recognition_on() {
        return Ok(());
    }
    let ids = batch.join(",");
    let games = data_rows(&get_json(&format!("https://games.roblox.com/v1/games?universeIds={ids}"))?);
    if !clip_games::recognition_on() {
        return Ok(());
    }
    let thumbs = data_rows(&get_json(&format!(
        "https://thumbnails.roblox.com/v1/games/icons?universeIds={ids}&returnPolicy=PlaceHolder&size=150x150&format=Png&isCircular=false"
    ))?);
    let now = Utc::now();
    for universe in batch {
        if !clip_games::recognition_on() {
            return Ok(());
        }
        let game = games.iter().find(|g| token_text(g.get("id")).as_deref() == Some(universe.as_str()));
        let thumb = thumbs.iter().find(|t| token_text(t.get("targetId")).as_deref() == Some(universe.as_str()));
        let name = game.and_then(|g| g.get("name")).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let url = thumb.filter(|t| token_text(t.get("state")).as_deref() == Some("Completed")).and_then(|t| token_text(t.get("imageUrl")));
        let valid_name = !name.is_empty() && name.chars().count() <= 160 && !name.chars().any(char::is_control);
        let (known_url, known_icon) = {
            let mut s = lock();
            let entry = s.cache.entry(universe.clone()).or_default();
            if valid_name {
                entry.name = Some(name.clone());
            }
            // an icon still in moderation, or an experience made private or deleted, keeps the last icon; it is asked about again after ten minutes, then twice as long each time it still has none, up to a day
            if url.is_none() {
                entry.misses = (entry.misses + 1).min(8);
                entry.retry_at = Some(now + TimeDelta::minutes((24 * 60).min(10i64 << (entry.misses - 1))));
                entry.checked = Some(now);
                if !s.due.iter().any(|d| d == universe) {
                    s.due.push(universe.clone());
                }
                continue;
            }
            (entry.url.clone(), entry.icon.clone())
        };
        let url = url.unwrap_or_default();
        let mut saved_icon = known_icon.clone();
        let icon_missing = known_icon.as_deref().is_none_or(|i| !game_catalog::icon_dir().join(format!("{}.png", icon_id(universe, i))).is_file());
        if Some(&url) != known_url.as_ref() || icon_missing {
            saved_icon = Some(save_icon(universe, &url)?);
        }
        let mut s = lock();
        let entry = s.cache.entry(universe.clone()).or_default();
        entry.misses = 0;
        entry.retry_at = None;
        entry.icon = saved_icon;
        entry.url = Some(url);
        entry.checked = Some(now);
    }
    let snapshot: Vec<(String, Entry)> = {
        let s = lock();
        batch.iter().filter_map(|u| s.cache.get(u).map(|e| (u.clone(), e.clone()))).collect()
    };
    clip_store::update(
        &game_catalog::custom_file(),
        |db| {
            let mut cache = db.get(CACHE_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
            for (universe, entry) in &snapshot {
                if cache.len() >= 1000 && !cache.contains_key(universe) {
                    continue;
                }
                let checked = entry.checked.map(|c| c.to_rfc3339_opts(SecondsFormat::AutoSi, true));
                cache.insert(universe.clone(), json!({ "name": entry.name, "icon": entry.icon, "url": entry.url, "checked": checked }));
            }
            db.insert(CACHE_KEY.into(), Value::Object(cache));
            Ok(true)
        },
        1024 * 1024,
    )
    .map_err(|e| Failure::Other(e.to_string()))?;
    Ok(())
}

// the picture only from the roblox image servers over https, decoded and drawn again so nothing but pixels is kept; named after a hash of its address, so a new icon is a new file and never replaces the one older clips show
fn save_icon(universe: &str, url: &str) -> Result<String, Failure> {
    let rest = url.get(..8).filter(|s| s.eq_ignore_ascii_case("https://")).and_then(|_| url.get(8..));
    let host_ok = rest.is_some_and(|r| {
        let authority = r.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return false;
        }
        let host = authority.split(':').next().unwrap_or("").to_ascii_lowercase();
        host.len() > ".rbxcdn.com".len() && host.ends_with(".rbxcdn.com")
    });
    if !host_ok {
        return Err(Failure::Other(locales::message("clips.noUsableExperienceIcon", &[])));
    }
    let digest = Sha256::digest(url.as_bytes());
    let version: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let dir = game_catalog::icon_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Failure::Other(e.to_string()))?;
    if is_reparse(&dir) {
        return Err(Failure::Other(locales::message("clips.theIconFolderIsALink", &[])));
    }
    let target = dir.join(format!("{}.png", icon_id(universe, &version)));
    if target.is_file() {
        return Ok(version);
    }
    let response = send(url)?;
    if !(200..300).contains(&response.status) || response.content_length.is_some_and(|l| l > 1024 * 1024) {
        return Err(Failure::Other(locales::message("clips.iconUnavailable", &[])));
    }
    if response.body.is_empty() || response.body.len() > 1024 * 1024 {
        return Err(Failure::Other(locales::message("clips.iconTooLarge", &[])));
    }
    let part = dir.join(format!("{}.png.{}.part", icon_id(universe, &version), uuid::Uuid::new_v4().simple()));
    let result = util::wic_scale_bytes_to_png(&response.body, &part, 64, 64).map_err(|e| e.to_string()).and_then(|_| std::fs::rename(&part, &target).map_err(|e| e.to_string()));
    if part.exists() {
        let _ = std::fs::remove_file(&part);
    }
    result.map_err(Failure::Other)?;
    // the single icon file of the first version of this feature is replaced by the versioned ones
    let legacy = dir.join(format!("roblox-{universe}.png"));
    if legacy.is_file() {
        let _ = std::fs::remove_file(&legacy);
    }
    log::write(&format!("Roblox experience {universe} icon {version} saved"));
    Ok(version)
}

// clips of these experiences that have no icon of their own yet get the current one and the current name written into their tag, after which they keep them
fn pin(universes: &[String]) {
    let known: HashMap<String, Entry> = {
        let s = lock();
        universes.iter().filter_map(|u| s.cache.get(u).filter(|e| e.icon.is_some()).map(|e| (u.clone(), e.clone()))).collect()
    };
    if known.is_empty() {
        return;
    }
    let result = clips::library::update_db(
        |db| {
            let mut changed = false;
            for (_, row) in db.iter_mut() {
                let Some(experience) = row.get_mut("capture").and_then(|c| c.get_mut("experience")).and_then(Value::as_object_mut) else { continue };
                if experience.get("icon").is_some_and(|v| !v.is_null()) {
                    continue;
                }
                let Some(e) = experience.get("universe").and_then(Value::as_str).and_then(|u| known.get(u)) else { continue };
                experience.insert("icon".into(), json!(e.icon));
                experience.insert("name".into(), json!(e.name.clone().unwrap_or_default()));
                changed = true;
            }
            changed
        },
        None,
    );
    if let Err(e) = result {
        log::write(&format!("Roblox icons not pinned: {e}"));
    }
}

pub struct Experience {
    pub universe: String,
    pub name: Option<String>,
    pub image_url: Option<String>,
}

// the experience the logs say is open now with what is known of it, for the discord presence; none when roblox shows its menu or is closed, and one not known yet is looked up
pub fn playing(process: &str) -> Option<Experience> {
    let visit = current_visit(Utc::now(), &[process])?;
    let universe = visit.universe.clone().unwrap_or_default();
    load();
    let mut s = lock();
    let known = s.cache.get(&universe).cloned();
    if known.as_ref().and_then(|k| k.name.as_ref()).is_none() {
        want(&mut s, &universe, false);
    }
    Some(Experience { universe, name: known.as_ref().and_then(|k| k.name.clone()), image_url: known.and_then(|k| k.url) })
}

fn current_visit(now: DateTime<Utc>, names: &[&str]) -> Option<Visit> {
    let mut latest: Option<i64> = None;
    for p in crate::win32::list_processes() {
        let stem = p
            .exe_name
            .len()
            .checked_sub(4)
            .filter(|&i| p.exe_name.as_bytes()[i..].eq_ignore_ascii_case(b".exe"))
            .map(|i| &p.exe_name[..i])
            .unwrap_or(&p.exe_name);
        if !names.iter().any(|n| n.eq_ignore_ascii_case(stem)) {
            continue;
        }
        if let Some(ft) = crate::win32::process_start_time_filetime(p.pid)
            && latest.is_none_or(|l| ft > l)
        {
            latest = Some(ft);
        }
    }
    // a filetime counts 100 ns steps from 1601; the file name records the start rounded down to seconds
    let secs = latest? / 10_000_000 - 11_644_473_600;
    let launch = DateTime::<Utc>::from_timestamp(secs, 0)?;
    during(now, now, Some(launch))
}

// what the sdk shows: the experience the logs say is open now, what is known, and whether lookups are waiting on roblox
pub fn state() -> Value {
    let now = Utc::now();
    let visit = current_visit(now, &["RobloxPlayerBeta", "Windows10Universal"]);
    load();
    let s = lock();
    let iso = |d: Option<DateTime<Utc>>| {
        d.map(|t| t.to_rfc3339_opts(SecondsFormat::AutoSi, true))
            .unwrap_or_else(|| "0001-01-01T00:00:00Z".into())
    };
    json!({
        "ok": true,
        "current": visit.map(|v| json!({ "universe": v.universe, "place": v.place, "joinedUtc": iso(Some(v.at)) })),
        "known": s.cache.iter().map(|(u, e)| json!({ "universe": u, "name": e.name, "icon": e.icon, "checkedUtc": iso(e.checked) })).collect::<Vec<_>>(),
        "due": s.due.len(),
        "blockedForSeconds": s.blocked_until.map(|b| (b - now).num_seconds().max(0)).unwrap_or(0),
        "requestsLastMinute": s.sent.iter().filter(|t| now - **t <= TimeDelta::seconds(60)).count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_universe_accepts_digits_only() {
        assert!(valid_universe("1"));
        assert!(valid_universe("12345678901234567890"));
        assert!(!valid_universe(""));
        assert!(!valid_universe("123456789012345678901"));
        assert!(!valid_universe("123a"));
        assert!(!valid_universe("-5"));
    }

    #[test]
    fn log_patterns_match_join_leave_and_filename() {
        let j = "2026-04-01T12:34:56.789Z,10.0,abcd,6 [FLog::GameJoinLoadTime] Report game_join_loadtime: placeid:1818, something universeid:13058";
        let jc = join_line().captures(j).expect("join line must match");
        assert_eq!(&jc[1], "2026-04-01T12:34:56.789Z");
        assert_eq!(&jc[2], "1818");
        assert_eq!(&jc[3], "13058");

        let l = "2026-04-01T12:40:00Z,12.0,abcd,6 [FLog::SessionTransitionFSM] Entered app session.";
        let lc = leave_line().captures(l).expect("leave line must match");
        assert_eq!(&lc[1], "2026-04-01T12:40:00Z");

        let td = "2026-04-01T12:45:00.12Z,14.0,abcd,6 [FLog::SessionTransitionFSM] Tearing down.";
        assert!(leave_line().is_match(td));

        let fn_cap = log_name().captures("0.600.0_20260401T123000Z_Player_1A2B3C_last.log").expect("log name must match");
        assert_eq!(&fn_cap[1], "20260401T123000Z");
        assert!(!log_name().is_match("0.600.0_20260401T123000Z_Studio_1A2B3C.log"));
    }

    #[test]
    fn visits_cache_skips_rescan_on_unchanged_logs_and_wait_bounds_rate_limit() {
        use std::io::Write;
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("rk_roblox_bench_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // 4 synthetic multi-MB logs (~4 MB each = 16 MB total)
        let filler = "2026-04-01T12:00:00Z,1.0,abcd,6 [FLog::Info] ordinary log line padding for benchmark scanning\n";
        for i in 0..4 {
            let p = dir.join(format!("0.600.0_20260401T120{i}00Z_Player_1A2B3C{i}.log"));
            let mut f = std::fs::File::create(&p).unwrap();
            for _ in 0..40_000 {
                f.write_all(filler.as_bytes()).unwrap();
            }
            writeln!(
                f,
                "2026-04-01T12:1{i}:00Z,10.0,abcd,6 [FLog::GameJoinLoadTime] Report game_join_loadtime: placeid:181{i}, universeid:1305{i}"
            )
            .unwrap();
        }

        let until = Utc::now() + TimeDelta::days(365);
        let t_cold = Instant::now();
        let cold = visits_in_dirs(std::slice::from_ref(&dir), until, None);
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(cold.len(), 8);

        let t_warm = Instant::now();
        let warm = visits_in_dirs(std::slice::from_ref(&dir), until, None);
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(warm, cold);
        eprintln!(
            "[bench] roblox_experiences::visits(4x~4MB) cold={cold_ms:.2}ms warm={warm_ms:.3}ms"
        );
        assert!(warm_ms < cold_ms);

        let now = Utc::now();
        assert_eq!(rate_limit_wait(Some(now + TimeDelta::seconds(12)), now), Duration::from_secs(12));
        assert_eq!(rate_limit_wait(Some(now + TimeDelta::milliseconds(200)), now), Duration::from_secs(1));
        assert_eq!(rate_limit_wait(Some(now + TimeDelta::seconds(300)), now), Duration::from_secs(60));
        assert_eq!(rate_limit_wait(None, now), Duration::from_secs(60));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visit_log_cache_invalidates_on_growth_and_evicts_lru_above_16() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("rk_roblox_lru_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let growing = dir.join("0.600.0_20260401T130000Z_Player_AAAA0001.log");
        std::fs::write(
            &growing,
            "2026-04-01T13:01:00Z,10.0,abcd,6 [FLog::GameJoinLoadTime] Report game_join_loadtime: placeid:100, universeid:200\n",
        )
        .unwrap();
        let until = Utc::now() + TimeDelta::days(365);
        let v1 = visits_in_dirs(std::slice::from_ref(&dir), until, None);
        assert_eq!(v1.len(), 2);
        assert_eq!(v1[1].universe.as_deref(), Some("200"));

        // Append a second join -> length grows -> cache must invalidate
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&growing).unwrap();
            writeln!(
                f,
                "2026-04-01T13:05:00Z,12.0,abcd,6 [FLog::GameJoinLoadTime] Report game_join_loadtime: placeid:101, universeid:201"
            )
            .unwrap();
        }
        let v2 = visits_in_dirs(std::slice::from_ref(&dir), until, None);
        assert_eq!(v2.len(), 3);
        assert_eq!(v2[2].universe.as_deref(), Some("201"));

        // Populate >16 entries via parse_log_visits and verify bound + LRU eviction
        {
            visit_log_cache().lock().unwrap_or_else(|e| e.into_inner()).entries.clear();
        }
        let started = Utc::now();
        let mut paths = Vec::new();
        for i in 0..20 {
            let p = dir.join(format!("0.600.0_20260401T1400{i:02}Z_Player_BBBB{i:04}.log"));
            std::fs::write(&p, "filler\n").unwrap();
            paths.push(p);
        }
        for p in &paths[..16] {
            assert!(parse_log_visits(started, p).is_some());
        }
        // Touch paths[0] so paths[1] becomes the least-recently-used entry
        assert!(parse_log_visits(started, &paths[0]).is_some());
        // Insert 4 more entries (17..20)
        for p in &paths[16..] {
            assert!(parse_log_visits(started, p).is_some());
        }
        let cache = visit_log_cache().lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(cache.entries.len(), VISIT_LOG_CACHE_MAX);
        assert!(cache.entries.contains_key(&paths[0]), "recently touched entry must survive LRU eviction");
        assert!(!cache.entries.contains_key(&paths[1]), "oldest unused entry must be evicted");
        drop(cache);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
