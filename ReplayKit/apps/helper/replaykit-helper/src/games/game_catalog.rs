// The bundled game catalog, the saved games of the user (game_mappings.json), the played and hidden marks, the game search and the game icons kept by a hash of their pixels
use crate::clips::{self, clip_store, util};
use crate::config;
use crate::games::{launcher_games, steam_games};
use crate::locales;
use crate::log;
use crate::settings::schema;
use crate::shared::state_layout;
use crate::shared_values::STATE_LAYOUT_GAME_MAPPINGS_FILE;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const CUSTOM_LIMIT: usize = 1024 * 1024;
const ICONS_KEY: &str = "@icons";
const ICON_REFRESH: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, Default)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub icon_hash: Option<String>,
    pub steam_icon_hash: Option<String>,
    pub steam_app_id: u32,
    pub rules: Vec<String>,
}

impl Game {
    pub fn simple(id: &str, name: &str) -> Game {
        Game { id: id.into(), name: name.into(), ..Default::default() }
    }

    pub fn json(&self) -> Value {
        json!({ "id": self.id, "name": self.name, "steamAppId": steam_app_id_for(&self.id) })
    }
}

struct Index {
    games: HashMap<String, Arc<Game>>,
    // keyed by lowercase exe name and lowercase game name
    exes: HashMap<String, Vec<Arc<Game>>>,
    names: HashMap<String, Vec<Arc<Game>>>,
    steam: HashMap<u32, Arc<Game>>,
    // catalog order, so a search sorts ties the way the file lists them
    order: Vec<Arc<Game>>,
}

fn re(pattern: &'static str, cell: &'static OnceLock<Regex>) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

fn id_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\A(?:[0-9]{1,24}|steam-[0-9]{1,10}|custom-[a-f0-9]{32})\z", &R)
}

fn icon_id_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\A(?:[0-9]{1,24}|steam-[0-9]{1,10}|custom-[a-f0-9]{32}|roblox-[0-9]{1,20})-[a-f0-9]{16}\z", &R)
}

fn icon_version_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(r"\A[a-f0-9]{16}\z", &R)
}

pub fn custom_file() -> PathBuf {
    state_layout::resolve(&config::get_replaykit_root(), STATE_LAYOUT_GAME_MAPPINGS_FILE)
}

pub fn icon_dir() -> PathBuf {
    config::get_replaykit_root().join("game-icons")
}

pub fn valid_id(id: &str) -> bool {
    id_re().is_match(id)
}

// the icon of a roblox experience sits beside the game icons, though an experience is no game of its own
pub fn valid_icon_id(id: &str) -> bool {
    valid_id(id) || icon_id_re().is_match(id)
}

pub fn valid_icon_version(version: &str) -> bool {
    icon_version_re().is_match(version)
}

pub fn playable(exe: &str) -> bool {
    let name = exe.to_lowercase();
    !name.contains("launcher")
        && !name.contains("installer")
        && !name.contains("updater")
        && !name.contains("crashreport")
        && !name.contains("crashhandler")
        && !name.contains("crashpad")
        && !name.contains("anticheat")
        && name != "setup.exe"
        && !name.contains("uninstall")
}

fn load_from_value(doc: &Value) -> Result<Index, String> {
    let games = doc.get("games").and_then(Value::as_array).filter(|g| g.len() <= 30000).ok_or_else(|| locales::message("clips.theBundledGameCatalogIsInvalid", &[]))?;
    static ICON_HASH: OnceLock<Regex> = OnceLock::new();
    static STEAM_HASH: OnceLock<Regex> = OnceLock::new();
    let icon_re = re(r"\A[a-f0-9]{32}\z", &ICON_HASH);
    let steam_re = re(r"\A[a-f0-9]{40}\z", &STEAM_HASH);
    let mut index = Index { games: HashMap::new(), exes: HashMap::new(), names: HashMap::new(), steam: HashMap::new(), order: Vec::new() };
    for raw in games {
        // v3 ships compact tuples [id, name, executables, iconHash?, steamAppId?, steamIconHash?]; v2 uses objects
        let (id, name, icon_val, steam_app_val, steam_icon_val, exes_val) = match raw {
            Value::Array(arr) => (
                arr.first().map(text_of).unwrap_or_default(),
                arr.get(1).map(text_of).unwrap_or_default(),
                arr.get(3).filter(|v| !v.is_null()),
                arr.get(4).filter(|v| !v.is_null()),
                arr.get(5).filter(|v| !v.is_null()),
                arr.get(2).and_then(Value::as_array),
            ),
            Value::Object(_) => (
                raw.get("id").map(text_of).unwrap_or_default(),
                raw.get("name").map(text_of).unwrap_or_default(),
                raw.get("iconHash").filter(|v| !v.is_null()),
                raw.get("steamAppId").filter(|v| !v.is_null()),
                raw.get("steamIconHash").filter(|v| !v.is_null()),
                raw.get("executables").and_then(Value::as_array),
            ),
            _ => continue,
        };
        if !valid_id(&id) || name.trim().is_empty() || name.chars().count() > 160 || name.chars().any(char::is_control) {
            continue;
        }
        let mut game = Game::simple(&id, if name == "ROBLOX" { "Roblox" } else { &name });
        if let Some(icon) = icon_val.map(text_of).filter(|i| icon_re.is_match(i)) {
            game.icon_hash = Some(icon);
        }
        game.steam_app_id = steam_app_val.map(text_of).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        if game.steam_app_id != 0
            && let Some(si) = steam_icon_val.map(text_of).filter(|i| steam_re.is_match(i))
        {
            game.steam_icon_hash = Some(si);
        }
        for rule in exes_val.into_iter().flatten() {
            let clean = text_of(rule).replace('\\', "/").to_lowercase();
            if clean.chars().count() > 400 || clean.contains("..") || clean.chars().any(|c| c.is_control() || "*?:\"<>|".contains(c)) || !clean.ends_with(".exe") {
                continue;
            }
            game.rules.push(clean.trim_start_matches('/').to_string());
        }
        let game = Arc::new(game);
        // a later entry with the same id replaces the earlier one, as a dictionary set does
        if index.games.insert(id.clone(), game.clone()).is_some() {
            index.order.retain(|g| g.id != id);
        }
        index.order.push(game.clone());
        if game.rules.is_empty() {
            continue;
        }
        index.names.entry(game.name.to_lowercase()).or_default().push(game.clone());
        for rule in &game.rules {
            let exe = rule.rsplit('/').next().unwrap_or(rule).to_string();
            let list = index.exes.entry(exe).or_default();
            if !list.iter().any(|g| Arc::ptr_eq(g, &game)) {
                list.push(game.clone());
            }
        }
    }
    let mut by_app: HashMap<u32, Vec<Arc<Game>>> = HashMap::new();
    for g in &index.order {
        if g.steam_app_id != 0 {
            by_app.entry(g.steam_app_id).or_default().push(g.clone());
        }
    }
    index.steam = by_app.into_iter().filter(|(_, v)| v.len() == 1).map(|(k, mut v)| (k, v.remove(0))).collect();
    Ok(index)
}

fn load() -> Result<Index, String> {
    let file = config::get_replaykit_root().join("data").join("games.json");
    let meta = std::fs::metadata(&file).map_err(|_| locales::message("clips.theBundledGameCatalogIsMissing", &[]))?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return Err(locales::message("clips.theBundledGameCatalogIsMissing", &[]));
    }
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let doc: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    load_from_value(&doc)
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

// a catalog that failed to load is tried again on the next use instead of failing for the whole session
fn catalog() -> Result<Arc<Index>, String> {
    static C: OnceLock<Mutex<Option<Arc<Index>>>> = OnceLock::new();
    let cell = C.get_or_init(|| Mutex::new(None));
    if let Some(i) = cell.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return Ok(i.clone());
    }
    let loaded = Arc::new(load()?);
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    Ok(guard.get_or_insert(loaded).clone())
}

fn catalog_or_empty() -> Arc<Index> {
    catalog().unwrap_or_else(|e| {
        log::write(&format!("Game catalog unavailable: {e}"));
        Arc::new(Index { games: HashMap::new(), exes: HashMap::new(), names: HashMap::new(), steam: HashMap::new(), order: Vec::new() })
    })
}

fn match_in_index(index: &Index, normalized: &str, exe: &str) -> Option<Game> {
    let candidates = index.exes.get(exe).cloned().unwrap_or_default();
    let matches: Vec<Arc<Game>> = candidates.into_iter().filter(|g| g.rules.iter().any(|r| normalized.ends_with(&format!("/{r}")))).collect();
    let runtime = exe == "java.exe" || exe == "javaw.exe" || exe == "electron.exe";
    if matches.len() == 1 && (!runtime || matches[0].rules.iter().any(|r| r.contains('/') && normalized.ends_with(&format!("/{r}")))) {
        return Some((*matches[0]).clone());
    }
    None
}

pub fn find(path: &str) -> Result<Option<Game>, String> {
    if path.trim().is_empty() || path.chars().count() > 32768 {
        return Ok(None);
    }
    let normalized = path.replace('\\', "/").to_lowercase();
    let exe = normalized.rsplit('/').next().unwrap_or("").to_string();
    if !playable(&exe) {
        return Ok(None);
    }
    let index = catalog()?;
    if let Some(found) = match_in_index(&index, &normalized, &exe) {
        return Ok(Some(found));
    }
    let settings = schema::read_settings_checked()?;
    if let Some(explicit) = settings.get("screenshareGameOverrides").and_then(Value::as_array)
        && explicit.iter().any(|g| g.get("exeName").and_then(Value::as_str).is_some_and(|e| e.eq_ignore_ascii_case(&exe)))
    {
        let stem = Path::new(&exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        return custom(&stem).map(Some);
    }
    // installed through steam, else through another launcher (epic, gog, ubisoft, ea, battle.net, riot, rockstar, itch.io, xbox)
    let installed = steam_games::find(path).or_else(|| launcher_games::find(path));
    if let Some(g) = installed.as_ref() {
        remember(g)?;
    }
    Ok(installed)
}

// minecraft java edition runs as the plain java runtime, so only java the plugin saw launched as minecraft or with a minecraft window title is it: the vanilla, forge, fabric and prism launchers title it Minecraft, and the lunar, badlion and feather clients carry their own names
pub fn minecraft_java(path: &str, title: &str, launched: bool) -> Option<Game> {
    static TITLE: OnceLock<Regex> = OnceLock::new();
    let title_re = re(r"^(?:Minecraft\b|Lunar Client\b|Feather Client\b|Badlion Minecraft Client\b)", &TITLE);
    let exe = Path::new(path).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if exe != "javaw.exe" && exe != "java.exe" {
        return None;
    }
    if launched || title_re.is_match(title) { known("Minecraft") } else { None }
}

// where the minecraft icon comes from, since the java runtime carries only the java cup: the launcher from the xbox app or from the classic installer
pub fn minecraft_icon() -> Option<String> {
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFilesX86, FOLDERID_Windows};
    let windows_dir = crate::games::sys::known_folder(&FOLDERID_Windows).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| r"C:\Windows".into());
    let drive_root = windows_dir.get(..3).unwrap_or(r"C:\").to_string();
    let x86 = crate::games::sys::known_folder(&FOLDERID_ProgramFilesX86).unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    for file in [
        Path::new(&drive_root).join("XboxGames").join("Minecraft Launcher").join("Content").join("Minecraft.exe"),
        x86.join("Minecraft Launcher").join("MinecraftLauncher.exe"),
    ] {
        if file.is_file() {
            return Some(file.to_string_lossy().to_string());
        }
    }
    None
}

pub fn known(name: &str) -> Option<Game> {
    let index = catalog_or_empty();
    index.names.get(&name.to_lowercase()).filter(|g| g.len() == 1).map(|g| (*g[0]).clone())
}

fn plain_name(name: &str) -> String {
    let stripped: String = name.chars().filter(|c| !"™®©".contains(*c)).collect();
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

// the catalog game a launcher name stands for when the names differ only by a trademark sign, spaces or case, or the game has no exe the catalog knows; only for borrowing its art, never for the id a clip is filed under, so the games already sorted keep their groups
pub fn art_twin(name: &str) -> Option<Game> {
    static PLAIN: OnceLock<HashMap<String, Vec<Arc<Game>>>> = OnceLock::new();
    let index = catalog().ok()?;
    let plain = PLAIN.get_or_init(|| {
        let mut map: HashMap<String, Vec<Arc<Game>>> = HashMap::new();
        for g in &index.order {
            let key = plain_name(&g.name).to_lowercase();
            if !key.is_empty() {
                map.entry(key).or_default().push(g.clone());
            }
        }
        map
    });
    plain.get(&plain_name(name).to_lowercase()).filter(|g| g.len() == 1).map(|g| (*g[0]).clone())
}

pub fn by_steam_id(app_id: u32) -> Option<Game> {
    catalog().ok()?.steam.get(&app_id).map(|g| (**g).clone())
}

pub fn steam_app_id_for(id: &str) -> u32 {
    if let Ok(index) = catalog()
        && let Some(g) = index.games.get(id)
    {
        return g.steam_app_id;
    }
    id.strip_prefix("steam-").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0)
}

pub fn get(id: &str) -> Result<Option<Game>, String> {
    if !valid_id(id) {
        return Ok(None);
    }
    if let Some(g) = catalog()?.games.get(id) {
        return Ok(Some((**g).clone()));
    }
    if let Some(g) = steam_games::games().into_iter().find(|g| g.id == id) {
        return Ok(Some(g));
    }
    clip_store::read(
        &custom_file(),
        |db| {
            Ok(db.get(id).and_then(Value::as_object).map(|row| {
                Game::simple(id, row.get("name").and_then(Value::as_str).unwrap_or("Game"))
            }))
        },
        CUSTOM_LIMIT,
    )
    .map_err(|e| e.to_string())
}

pub fn custom(name: &str) -> Result<Game, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(locales::message("clips.enterAGameNameOf1", &[]));
    }
    let game = custom_game(name);
    remember(&game)?;
    Ok(game)
}

// the saved game a name stands for, the same one whether the name was typed in the game picker or read from a launcher; not saved until it is used
pub fn custom_game(name: &str) -> Game {
    let digest = Sha256::digest(name.to_uppercase().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Game::simple(&format!("custom-{}", &hex[..32]), name)
}

fn remember(game: &Game) -> Result<(), String> {
    clip_store::update(
        &custom_file(),
        |db| {
            if db.get(&game.id).and_then(|r| r.get("name")).and_then(Value::as_str) == Some(game.name.as_str()) {
                return Ok(false);
            }
            if db.len() >= 1000 && !db.contains_key(&game.id) {
                return Err(io::Error::other(locales::message("clips.tooManySavedGames", &[])));
            }
            // the name is all that changes, so a game that was played stays marked as played
            let mut row = db.get(&game.id).and_then(Value::as_object).cloned().unwrap_or_default();
            row.insert("name".into(), json!(game.name));
            db.insert(game.id.clone(), Value::Object(row));
            Ok(true)
        },
        CUSTOM_LIMIT,
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn flag(row: &Value, key: &str) -> bool {
    row.get(key).and_then(Value::as_bool) == Some(true)
}

// every game a clip or screenshot was ever tagged with stays one of the games of the user, so it is still offered after those clips are deleted; returns all of them
pub fn played(seen: &[Game], restore: bool) -> Result<Vec<Game>, String> {
    let mut fresh: Vec<&Game> = Vec::new();
    for g in seen.iter().filter(|g| valid_id(&g.id) && !g.name.trim().is_empty() && g.name.chars().count() <= 160) {
        if !fresh.iter().any(|f| f.id == g.id) {
            fresh.push(g);
        }
    }
    let mut out: Vec<Game> = Vec::new();
    clip_store::update(
        &custom_file(),
        |db| {
            let mut changed = false;
            for game in &fresh {
                let existing = db.get(&game.id).filter(|r| r.is_object()).cloned();
                let mut row = match existing {
                    Some(r) => r,
                    None => {
                        if db.len() >= 1000 {
                            continue;
                        }
                        json!({ "name": game.name })
                    }
                };
                if flag(&row, "hidden") {
                    if !restore {
                        continue;
                    }
                    if let Some(o) = row.as_object_mut() {
                        o.remove("hidden");
                    }
                    changed = true;
                    if flag(&row, "played") {
                        db.insert(game.id.clone(), row);
                        continue;
                    }
                } else if flag(&row, "played") {
                    continue;
                }
                row["played"] = json!(true);
                db.insert(game.id.clone(), row);
                changed = true;
            }
            out = db
                .iter()
                .filter(|(k, v)| valid_id(k) && v.is_object() && flag(v, "played") && v.get("name").is_some_and(Value::is_string))
                .map(|(k, v)| Game::simple(k, v.get("name").and_then(Value::as_str).unwrap_or("")))
                .collect();
            Ok(changed)
        },
        CUSTOM_LIMIT,
    )
    .map_err(|e| e.to_string())?;
    Ok(out)
}

pub fn hidden() -> Result<HashSet<String>, String> {
    clip_store::read(
        &custom_file(),
        |db| Ok(db.iter().filter(|(k, v)| valid_id(k) && v.is_object() && flag(v, "hidden")).map(|(k, _)| k.clone()).collect()),
        CUSTOM_LIMIT,
    )
    .map_err(|e| e.to_string())
}

pub fn search(query: &str) -> Result<Vec<Value>, String> {
    let text = query.trim();
    if text.chars().count() > 100 {
        return Err(locales::message("clips.searchIsTooLong", &[]));
    }
    let custom: Vec<Game> = clip_store::read(
        &custom_file(),
        |db| Ok(db.iter().filter(|(k, v)| valid_id(k) && v.is_object()).map(|(k, v)| Game::simple(k, v.get("name").and_then(Value::as_str).unwrap_or("Game"))).collect()),
        CUSTOM_LIMIT,
    )
    .map_err(|e| e.to_string())?;
    let index = catalog()?;
    let needle = text.to_lowercase();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_groups: HashSet<String> = HashSet::new();
    let mut picked: Vec<Game> = Vec::new();
    let all = index.order.iter().map(|g| (**g).clone()).chain(steam_games::games()).chain(custom);
    for game in all {
        if !seen_ids.insert(game.id.clone()) {
            continue;
        }
        if !game.name.to_lowercase().contains(&needle) {
            continue;
        }
        let app = steam_app_id_for(&game.id);
        let group = if app == 0 { game.id.clone() } else { format!("steam-{app}") };
        if seen_groups.insert(group) {
            picked.push(game);
        }
    }
    // stable ordinal sort keeps ties in the order they appeared
    picked.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(picked.into_iter().take(60).map(|g| g.json()).collect())
}

struct Icons {
    current: Option<HashMap<String, String>>,
    checked: HashMap<String, Instant>,
    jobs: usize,
}

fn icons_state() -> &'static Mutex<Icons> {
    static S: OnceLock<Mutex<Icons>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Icons { current: None, checked: HashMap::new(), jobs: 0 }))
}

// a game icon is read from the exe of the game, again whenever the game is seen after an hour, and kept under a hash of its pixels: an unchanged icon reuses its file, a changed one becomes a new file, and each clip keeps the version it was made with
fn current_icons() -> HashMap<String, String> {
    if let Some(c) = icons_state().lock().unwrap_or_else(|e| e.into_inner()).current.as_ref() {
        return c.clone();
    }
    let mut loaded = HashMap::new();
    match clip_store::read(&custom_file(), |db| Ok(db.get(ICONS_KEY).and_then(Value::as_object).cloned()), CUSTOM_LIMIT) {
        Ok(stored) => {
            for (k, v) in stored.into_iter().flatten() {
                if let Some(s) = v.as_str().filter(|s| valid_id(&k) && valid_icon_version(s)) {
                    loaded.insert(k, s.to_string());
                }
            }
        }
        Err(e) => log::write(&format!("Game icon versions unreadable: {e}")),
    }
    let mut s = icons_state().lock().unwrap_or_else(|e| e.into_inner());
    s.current.get_or_insert(loaded).clone()
}

// the icon version a new clip of this game gets: the newest one read from its exe, or none yet
pub fn current_icon(id: &str) -> Option<String> {
    if !valid_id(id) {
        return None;
    }
    current_icons().get(id).cloned()
}

fn is_reparse(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0).unwrap_or(false)
}

// a game the xbox app installed often has an exe with no icon of its own, which windows hands out as a blank window, so the store logo that the MicrosoftGame.config beside it names is its icon instead
fn icon_source(path: &Path) -> PathBuf {
    let is_exe = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"));
    if !is_exe || crate::games::icons::icon_count(path) > 0 {
        return path.to_path_buf();
    }
    let Some(dir) = path.parent() else { return path.to_path_buf() };
    let config_file = dir.join("MicrosoftGame.config");
    if std::fs::metadata(&config_file).map(|m| m.len() > 256 * 1024).unwrap_or(true) {
        return path.to_path_buf();
    }
    static LOGO: OnceLock<Regex> = OnceLock::new();
    let logo_re = re(r#"StoreLogo="([A-Za-z0-9 ._-]{1,100}\.png)""#, &LOGO);
    let Ok(text) = std::fs::read_to_string(&config_file) else { return path.to_path_buf() };
    match logo_re.captures(&text).map(|c| dir.join(&c[1])) {
        Some(logo) if logo.is_file() => logo,
        _ => path.to_path_buf(),
    }
}

pub fn cache_icon(game: &Game, path: &str) {
    if !valid_id(&game.id) {
        return;
    }
    let icons = current_icons();
    {
        let mut s = icons_state().lock().unwrap_or_else(|e| e.into_inner());
        if s.jobs >= 2 || (icons.len() >= 512 && !icons.contains_key(&game.id)) {
            return;
        }
        if s.checked.get(&game.id).is_some_and(|at| at.elapsed() < ICON_REFRESH) {
            return;
        }
        s.checked.insert(game.id.clone(), Instant::now());
        s.jobs += 1;
    }
    let game = game.clone();
    let path = PathBuf::from(path);
    thread::spawn(move || {
        let saved = match make_icon(&game, &path) {
            Ok(saved) => saved,
            Err(e) => {
                log::write(&format!("Game icon could not be cached: {e}"));
                false
            }
        };
        // a game whose icon could not be made is tried again the next time it is seen
        let mut s = icons_state().lock().unwrap_or_else(|e| e.into_inner());
        s.jobs -= 1;
        if !saved {
            s.checked.remove(&game.id);
        }
    });
}

fn make_icon(game: &Game, path: &Path) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let dir = icon_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    if is_reparse(&dir) {
        return Ok(false);
    }
    let from = icon_source(path);
    let part = dir.join(format!("{}.{}.part", game.id, uuid::Uuid::new_v4().simple()));
    let made = (|| -> Result<Vec<u8>, String> {
        // a picture file is drawn as it is, since the icon windows associates with it is the one of the picture viewer
        if from.extension().is_some_and(|x| x.eq_ignore_ascii_case("png")) {
            if std::fs::metadata(&from).map_err(|e| e.to_string())?.len() > 1024 * 1024 {
                return Err("icon picture too large".into());
            }
            let bytes = std::fs::read(&from).map_err(|e| e.to_string())?;
            util::wic_scale_bytes_to_png(&bytes, &part, 32, 32).map_err(|e| e.to_string())?;
        } else {
            crate::games::icons::save_associated_icon_png(&from, &part, 32)?;
        }
        std::fs::read(&part).map_err(|e| e.to_string())
    })();
    let png = match made {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    let digest = Sha256::digest(&png);
    let version: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let target = dir.join(format!("{}-{version}.png", game.id));
    if target.is_file() {
        let _ = std::fs::remove_file(&part);
    } else {
        let count = std::fs::read_dir(&dir)
            .map(|rd| rd.flatten().filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("png"))).take(2048).count())
            .unwrap_or(0);
        if count >= 2048 {
            let _ = std::fs::remove_file(&part);
            return Ok(false);
        }
        // written beside the target and moved in, so a failed save never leaves a broken icon behind
        if let Err(e) = std::fs::rename(&part, &target) {
            let _ = std::fs::remove_file(&part);
            return Err(e.to_string());
        }
    }
    let changed = {
        let mut s = icons_state().lock().unwrap_or_else(|e| e.into_inner());
        let current = s.current.get_or_insert_with(HashMap::new);
        let changed = current.get(&game.id) != Some(&version);
        current.insert(game.id.clone(), version.clone());
        changed
    };
    if changed {
        clip_store::update(
            &custom_file(),
            |db| {
                let mut stored = db.get(ICONS_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
                stored.insert(game.id.clone(), json!(version));
                db.insert(ICONS_KEY.into(), Value::Object(stored));
                Ok(true)
            },
            CUSTOM_LIMIT,
        )
        .map_err(|e| e.to_string())?;
        clips::invalidate_clips_cache();
        log::write(&format!("Game icon for {} is version {version}", game.name));
    }
    Ok(true)
}

// a versioned id names one icon file; a plain game id is the newest version, or the single icon file the first version of this feature kept
pub fn icon_bytes(id: &str) -> Option<Vec<u8>> {
    let dir = icon_dir();
    if !valid_icon_id(id) || !dir.is_dir() || is_reparse(&dir) {
        return None;
    }
    let mut file = dir.join(format!("{id}.png"));
    if valid_id(id)
        && let Some(current) = current_icon(id)
    {
        let versioned = dir.join(format!("{id}-{current}.png"));
        if versioned.is_file() {
            file = versioned;
        }
    }
    let meta = std::fs::symlink_metadata(&file).ok()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || meta.len() > 65536 {
        return None;
    }
    std::fs::read(&file).ok()
}

pub fn games_json(games: &[Game]) -> Vec<Value> {
    games.iter().map(Game::json).collect()
}

pub fn map_of(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_and_icon_validation_rules() {
        assert!(valid_id("363445589247131668"));
        assert!(valid_id("steam-730"));
        assert!(valid_id("custom-0123456789abcdef0123456789abcdef"));
        assert!(!valid_id(""));
        assert!(!valid_id("steam-"));
        assert!(!valid_id("custom-short"));
        assert!(!valid_id("../etc"));

        assert!(valid_icon_version("0123456789abcdef"));
        assert!(!valid_icon_version("0123456789ABCDEF"));
        assert!(valid_icon_id("363445589247131668-0123456789abcdef"));
        assert!(valid_icon_id("roblox-13058-0123456789abcdef"));
        assert!(!valid_icon_id("roblox-13058"));
    }

    #[test]
    fn playable_rejects_helpers_and_launchers() {
        assert!(playable("cs2.exe"));
        assert!(playable("VALORANT-Win64-Shipping.exe"));
        assert!(!playable("GameLauncher.exe"));
        assert!(!playable("EasyAntiCheat_EOS.exe"));
        assert!(!playable("crashpad_handler.exe"));
        assert!(!playable("setup.exe"));
        assert!(!playable("uninstall.exe"));
        assert!(!playable("updater.exe"));
    }

    #[test]
    fn custom_game_hash_is_deterministic_and_case_insensitive() {
        let a = custom_game("Hades II");
        let b = custom_game("hades ii");
        assert_eq!(a.id, b.id);
        assert!(valid_id(&a.id));
        assert!(a.id.starts_with("custom-"));
    }

    #[test]
    fn plain_name_strips_trademarks_and_collapses_whitespace() {
        assert_eq!(plain_name("DOOM™   Eternal® ©"), "DOOM Eternal");
    }

    #[test]
    fn catalog_matching_handles_rules_runtime_exes_roblox_and_steam_ids() {
        let doc = json!({
            "games": [
                {
                    "id": "363445589247131668",
                    "name": "ROBLOX",
                    "executables": ["RobloxPlayerBeta.exe"]
                },
                {
                    "id": "1001",
                    "name": "Counter-Strike 2",
                    "steamAppId": "730",
                    "iconHash": "0123456789abcdef0123456789abcdef",
                    "steamIconHash": "0123456789abcdef0123456789abcdef01234567",
                    "executables": ["game/bin/win64/cs2.exe"]
                },
                {
                    "id": "1002",
                    "name": "Bare Java App",
                    "executables": ["javaw.exe"]
                },
                {
                    "id": "1003",
                    "name": "Scoped Electron Game",
                    "executables": ["mygame/electron.exe"]
                },
                {
                    "id": "1004",
                    "name": "Shared Exe A",
                    "executables": ["game.exe"]
                },
                {
                    "id": "1005",
                    "name": "Shared Exe B",
                    "executables": ["game.exe"]
                }
            ]
        });
        let index = load_from_value(&doc).expect("valid catalog");
        // ROBLOX is normalized to Roblox
        assert_eq!(index.games["363445589247131668"].name, "Roblox");
        // unique steam app id indexed
        assert_eq!(index.steam[&730].id, "1001");
        assert_eq!(index.games["1001"].icon_hash.as_deref(), Some("0123456789abcdef0123456789abcdef"));

        // subfolder rule matches full normalized path
        let cs2 = match_in_index(&index, "c:/steam/csgo/game/bin/win64/cs2.exe", "cs2.exe").expect("cs2 must match");
        assert_eq!(cs2.id, "1001");
        assert!(match_in_index(&index, "c:/other/cs2.exe", "cs2.exe").is_none());

        // bare runtime exe without folder qualifier is rejected
        assert!(match_in_index(&index, "c:/java/bin/javaw.exe", "javaw.exe").is_none());
        // folder-qualified runtime exe is accepted
        let elec = match_in_index(&index, "c:/games/mygame/electron.exe", "electron.exe").expect("scoped electron matches");
        assert_eq!(elec.id, "1003");

        // ambiguous exe across two games is rejected
        assert!(match_in_index(&index, "c:/games/game.exe", "game.exe").is_none());
    }

    #[test]
    fn catalog_v3_tuples_match_v2_semantics_and_optional_fields() {
        let doc = json!({
            "version": 3,
            "games": [
                ["363445589247131668", "ROBLOX", ["RobloxPlayerBeta.exe"]],
                [
                    "1001",
                    "Counter-Strike 2",
                    ["game/bin/win64/cs2.exe"],
                    "0123456789abcdef0123456789abcdef",
                    730,
                    "0123456789abcdef0123456789abcdef01234567"
                ],
                ["1002", "Steam Only", ["steamonly.exe"], null, 440],
                ["1003", "Icon Only", ["icononly.exe"], "fedcba9876543210fedcba9876543210"]
            ]
        });
        let index = load_from_value(&doc).expect("valid v3 catalog");
        assert_eq!(index.games["363445589247131668"].name, "Roblox");
        assert_eq!(index.games["1001"].icon_hash.as_deref(), Some("0123456789abcdef0123456789abcdef"));
        assert_eq!(index.games["1001"].steam_app_id, 730);
        assert_eq!(index.games["1001"].steam_icon_hash.as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        assert_eq!(index.steam[&730].id, "1001");

        assert_eq!(index.games["1002"].icon_hash, None);
        assert_eq!(index.games["1002"].steam_app_id, 440);
        assert_eq!(index.games["1002"].steam_icon_hash, None);
        assert_eq!(index.steam[&440].id, "1002");

        assert_eq!(index.games["1003"].icon_hash.as_deref(), Some("fedcba9876543210fedcba9876543210"));
        assert_eq!(index.games["1003"].steam_app_id, 0);

        let cs2 = match_in_index(&index, "c:/steam/csgo/game/bin/win64/cs2.exe", "cs2.exe").expect("cs2 must match");
        assert_eq!(cs2.id, "1001");
    }
}
