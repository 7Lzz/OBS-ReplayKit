// The games other launchers installed, found the way the steam library is: each launcher keeps a record of what it installed and where, and a captured program inside one of those folders is that game. A game the bundled catalog knows by the same name keeps its catalog entry (and its artwork); any other one gets a saved game of its own name, the same one a name typed in the game picker makes
use crate::games::game_catalog::{self, Game};
use crate::games::sys::{self, Hive, View};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_Profile, FOLDERID_ProgramFiles,
    FOLDERID_ProgramFilesX86, FOLDERID_RoamingAppData, FOLDERID_Windows,
};

#[derive(Clone)]
struct Entry {
    folder: String,
    folder_chars: usize,
    name: String,
    source: String,
}

struct State {
    entries: Arc<Vec<Entry>>,
    refresh_at: Option<Instant>,
    pending: bool,
    status: String,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State { entries: Arc::new(Vec::new()), refresh_at: None, pending: false, status: "not-checked".into() }))
}

fn launcher_names() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)^(?:Battle\.net|EA app|EA Desktop|Origin|Riot Client|Riot Vanguard|Rockstar Games Launcher|Rockstar Games Social Club|Social Club|Ubisoft Connect|Uplay|Epic Games Launcher|Epic Online Services|GOG GALAXY|GOG Galaxy|Amazon Games|itch|Steam|Xbox|Bethesda\.net Launcher|Unreal Engine)\b").unwrap()
    })
}

fn local_path(path: &str) -> Option<String> {
    let path = path.trim().trim_matches('"').replace('/', "\\");
    let c: Vec<char> = path.chars().collect();
    if c.len() < 4 || c.len() > 1000 || !c[0].is_ascii_alphabetic() || c[1] != ':' || c[2] != '\\' || path[2..].contains(':') {
        return None;
    }
    let full = std::path::absolute(Path::new(&path)).ok()?;
    Some(full.to_string_lossy().trim_end_matches('\\').to_string())
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

// a folder that holds far more than one game is never a game folder: a drive, the program folders, windows, the folders of a user
fn broad_folders() -> &'static HashSet<String> {
    static B: OnceLock<HashSet<String>> = OnceLock::new();
    B.get_or_init(|| {
        let mut set = HashSet::new();
        let mut add = |p: Option<String>| {
            if let Some(p) = p {
                set.insert(p.to_lowercase());
            }
        };
        for id in [&FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86, &FOLDERID_Windows, &FOLDERID_ProgramData, &FOLDERID_Profile, &FOLDERID_RoamingAppData, &FOLDERID_LocalAppData, &FOLDERID_Documents, &FOLDERID_Desktop] {
            add(sys::known_folder(id).and_then(|p| local_path(&p.to_string_lossy())));
        }
        if let Some(profile) = sys::known_folder(&FOLDERID_Profile).and_then(|p| local_path(&p.to_string_lossy())) {
            add(Path::new(&profile).parent().map(|p| p.to_string_lossy().to_string()));
            for sub in ["Downloads", "AppData", r"AppData\LocalLow", "Games"] {
                add(Some(format!("{profile}\\{sub}")));
            }
        }
        for sub in [
            r"Program Files\Common Files", r"Program Files (x86)\Common Files", "Games", "XboxGames", "Riot Games", r"Program Files\Epic Games", r"Program Files (x86)\Epic Games",
            r"Program Files (x86)\GOG Galaxy\Games", r"Program Files\EA Games", r"Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games", r"Program Files\Rockstar Games",
        ] {
            for drive in sys::fixed_drives() {
                add(Some(format!("{drive}\\{sub}")));
            }
        }
        set
    })
}

fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) { None } else { Some(name.to_string()) }
}

fn add(list: &mut Vec<Entry>, folder: Option<&str>, name: Option<&str>, source: &str) {
    let Some(folder) = folder.and_then(local_path) else { return };
    let Some(name) = name.and_then(clean_name) else { return };
    if launcher_names().is_match(&name) {
        return;
    }
    // a drive root, or a folder one step under a drive, is too broad unless it is the folder name of the game itself (d:\Fortnite is fine, d:\Games is not)
    if !folder.contains('\\') || broad_folders().contains(&folder.to_lowercase()) {
        return;
    }
    if list.len() >= 5000 || !Path::new(&folder).is_dir() {
        return;
    }
    let folder_lower = format!("{folder}\\").to_lowercase();
    let folder_chars = folder_lower.chars().count();
    list.push(Entry { folder: folder_lower, folder_chars, name, source: source.into() });
}

// every subkey of a registry folder, in both views of the machine part where a launcher may have written it
fn sub_keys(hive: Hive, path: &str) -> Vec<(String, sys::Key)> {
    let mut out = Vec::new();
    for view in [View::Bits64, View::Bits32] {
        let Some(root) = sys::open(hive, view, path) else { continue };
        for name in root.sub_key_names(5000) {
            if let Some(k) = root.sub(&name, view) {
                out.push((name, k));
            }
        }
    }
    out
}

fn program_data() -> String {
    sys::known_folder(&FOLDERID_ProgramData).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| r"C:\ProgramData".into())
}

// epic games: one json manifest for each install, with its name, its folder and what kind of app it is (the unreal engine is not a game)
fn read_epic(list: &mut Vec<Entry>) {
    let dir = Path::new(&program_data()).join("Epic").join("EpicGamesLauncher").join("Data").join("Manifests");
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for entry in rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()) && e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("item")))
        .take(2000)
    {
        let file = entry.path();
        if std::fs::metadata(&file).map(|m| m.len()).unwrap_or(u64::MAX) > 1024 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let Ok(item) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else { continue };
        if item.get("bIsIncompleteInstall").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(categories) = item.get("AppCategories").and_then(Value::as_array) {
            let cats: Vec<&str> = categories.iter().filter_map(Value::as_str).collect();
            if !cats.is_empty() && !cats.iter().any(|c| c.eq_ignore_ascii_case("games")) {
                continue;
            }
        }
        add(list, item.get("InstallLocation").and_then(Value::as_str), item.get("DisplayName").and_then(Value::as_str), "epic");
    }
}

// gog galaxy: a registry key for each game with its name and folder
fn read_gog(list: &mut Vec<Entry>) {
    for (_, key) in sub_keys(Hive::LocalMachine, r"SOFTWARE\GOG.com\Games") {
        let name = key.string("gameName").or_else(|| key.string("GAMENAME"));
        add(list, key.string("path").as_deref(), name.as_deref(), "gog");
    }
}

// ubisoft connect: the folder of each install by its id, and the name the uninstaller entry of that id carries
fn read_ubisoft(list: &mut Vec<Entry>, uninstall_names: &HashMap<String, String>) {
    for (id, key) in sub_keys(Hive::LocalMachine, r"SOFTWARE\Ubisoft\Launcher\Installs") {
        let folder = key.string("InstallDir");
        let name = uninstall_names
            .get(&format!("uplay install {}", id.to_lowercase()))
            .cloned()
            .unwrap_or_else(|| file_name(local_path(folder.as_deref().unwrap_or("")).unwrap_or_default().trim_end_matches('\\')));
        add(list, folder.as_deref(), Some(&name), "ubisoft");
    }
}

// the ea app and origin, and rockstar: a key for each game under the publisher, with its install folder
fn read_publisher_keys(list: &mut Vec<Entry>) {
    for root in [r"SOFTWARE\EA Games", r"SOFTWARE\Electronic Arts", r"SOFTWARE\Electronic Arts\EA Games"] {
        for (name, key) in sub_keys(Hive::LocalMachine, root) {
            let folder = key.string("Install Dir").or_else(|| key.string("InstallDir"));
            let shown = key.string("DisplayName").unwrap_or(name);
            add(list, folder.as_deref(), Some(&shown), "ea");
        }
    }
    for (name, key) in sub_keys(Hive::LocalMachine, r"SOFTWARE\Rockstar Games") {
        let folder = key.string("InstallFolder").or_else(|| key.string("Install Folder"));
        add(list, folder.as_deref(), Some(&name), "rockstar");
    }
}

fn walk_files(dir: &Path, suffix: &str, limit: usize, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        if out.len() >= limit {
            return;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => walk_files(&path, suffix, limit, out),
            Ok(t) if t.is_file() && entry.file_name().to_string_lossy().to_lowercase().ends_with(suffix) => out.push(path),
            _ => {}
        }
    }
}

// riot games: a settings file for each product with the folder it is installed in; the folder carries the name (VALORANT, League of Legends)
fn read_riot(list: &mut Vec<Entry>) {
    static RIOT_PATH: OnceLock<Regex> = OnceLock::new();
    let re = RIOT_PATH.get_or_init(|| Regex::new(r#"(?m)^\s*product_install_full_path:\s*"?(?P<path>[^"\r\n]+)"?\s*$"#).unwrap());
    let dir = Path::new(&program_data()).join("Riot Games").join("Metadata");
    if !dir.is_dir() {
        return;
    }
    let mut files = Vec::new();
    walk_files(&dir, ".product_settings.yaml", 200, &mut files);
    for file in files {
        if std::fs::metadata(&file).map(|m| m.len()).unwrap_or(u64::MAX) > 256 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let Some(c) = re.captures(&text) else { continue };
        if let Some(folder) = local_path(&c["path"]) {
            let name = file_name(&folder);
            if !name.to_lowercase().starts_with("riot client") {
                add(list, Some(&folder), Some(&name), "riot");
            }
        }
    }
}

// itch.io: each game is a folder of the itch apps folder, and its receipt has the title
fn read_itch(list: &mut Vec<Entry>) {
    let Some(roaming) = sys::known_folder(&FOLDERID_RoamingAppData) else { return };
    let dir = roaming.join("itch").join("apps");
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for entry in rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).take(2000) {
        let folder = entry.path();
        let receipt = folder.join(".itch").join("receipt.json.gz");
        let mut name: Option<String> = None;
        if std::fs::metadata(&receipt).is_ok_and(|m| m.len() < 1024 * 1024)
            && let Ok(f) = std::fs::File::open(&receipt)
        {
            let mut text = String::new();
            if flate2::read::GzDecoder::new(f).take(512 * 1024).read_to_string(&mut text).is_ok()
                && let Ok(v) = serde_json::from_str::<Value>(&text)
            {
                name = v.get("game").and_then(|g| g.get("title")).and_then(Value::as_str).map(ToOwned::to_owned);
            }
        }
        let folder_s = folder.to_string_lossy().to_string();
        let shown = name.unwrap_or_else(|| file_name(&folder_s));
        add(list, Some(&folder_s), Some(&shown), "itch");
    }
}

// the xbox app and the microsoft store put pc games in an XboxGames folder at the root of a drive, one folder for each game under its title
fn read_xbox(list: &mut Vec<Entry>) {
    for drive in sys::fixed_drives() {
        let dir = format!("{drive}\\XboxGames");
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).take(500) {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                add(list, Some(&entry.path().to_string_lossy()), Some(&name), "xbox");
            }
        }
    }
}

// ubisoft installs supply the game id and folder; their uninstall entries supply the display name
fn read_uninstall_names(names: &mut HashMap<String, String>) {
    for hive in [Hive::LocalMachine, Hive::CurrentUser] {
        for (key_name, key) in sub_keys(hive, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall") {
            if let Some(name) = key.string("DisplayName") {
                names.insert(key_name.to_lowercase(), name);
            }
        }
    }
}

fn read() -> Vec<Entry> {
    let mut list = Vec::new();
    let mut uninstall_names = HashMap::new();
    // each reader stands on its own, so one launcher with a record it cannot read leaves the others
    read_uninstall_names(&mut uninstall_names);
    read_epic(&mut list);
    read_gog(&mut list);
    read_ubisoft(&mut list, &uninstall_names);
    read_publisher_keys(&mut list);
    read_riot(&mut list);
    read_itch(&mut list);
    read_xbox(&mut list);
    list
}

pub fn refresh() {
    {
        let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
        if s.pending || s.refresh_at.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return;
        }
        s.pending = true;
        s.refresh_at = Some(Instant::now());
    }
    thread::spawn(|| {
        let next = read();
        let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
        s.entries = Arc::new(next);
        s.status = "ready".into();
        s.pending = false;
    });
}

// prefer the deepest matching game folder and leave conflicting names at that depth unassigned
pub fn find(file: &str) -> Option<Game> {
    refresh();
    let path = local_path(file)?;
    if !path.to_lowercase().ends_with(".exe") || !game_catalog::playable(&file_name(&path)) {
        return None;
    }
    let snapshot = state().lock().unwrap_or_else(|e| e.into_inner()).entries.clone();
    let lower = path.to_lowercase();
    let matches: Vec<&Entry> = snapshot.iter().filter(|e| lower.starts_with(&e.folder)).collect();
    let deepest = matches.iter().map(|e| e.folder_chars).max()?;
    let mut names: Vec<String> = Vec::new();
    for e in matches.iter().filter(|e| e.folder_chars == deepest) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&e.name)) {
            names.push(e.name.clone());
        }
    }
    if names.len() != 1 {
        return None;
    }
    Some(game_catalog::known(&names[0]).unwrap_or_else(|| game_catalog::custom_game(&names[0])))
}

// the first read of the launchers is done, so a game they did not name is not about to show up
pub fn settled() -> bool {
    let s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.status != "not-checked" && !s.pending
}

pub fn status() -> Value {
    let s = state().lock().unwrap_or_else(|e| e.into_inner());
    let mut sources = Map::new();
    for e in s.entries.iter() {
        let n = sources.get(&e.source).and_then(Value::as_i64).unwrap_or(0);
        sources.insert(e.source.clone(), json!(n + 1));
    }
    json!({ "status": s.status, "refreshing": s.pending, "folders": s.entries.len(), "sources": sources })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_path_and_clean_name_filter_bad_inputs() {
        assert!(local_path(r#" "C:\Games\Hades" "#).is_some());
        assert!(local_path(r"C:\").is_none());
        assert!(local_path(r"C:\a:b").is_none());
        assert!(local_path("é:\\Games\\Test").is_none());
        assert_eq!(clean_name("  Hades  ").as_deref(), Some("Hades"));
        assert!(clean_name("   ").is_none());
        assert!(clean_name("Bad\x07Name").is_none());
        assert!(launcher_names().is_match("Epic Games Launcher"));
        assert!(launcher_names().is_match("Riot Vanguard"));
        assert!(!launcher_names().is_match("VALORANT"));
    }

    #[test]
    fn add_filters_broad_and_launcher_folders() {
        let dir = std::env::temp_dir().join(format!("rk_launcher_test_{}", uuid::Uuid::new_v4().simple()));
        let game_dir = dir.join("MyGame");
        std::fs::create_dir_all(&game_dir).unwrap();
        let mut list = Vec::new();
        add(&mut list, Some(&game_dir.to_string_lossy()), Some("Epic Games Launcher"), "epic");
        assert!(list.is_empty());
        add(&mut list, Some(&game_dir.to_string_lossy()), Some("My Game"), "epic");
        assert_eq!(list.len(), 1);
        assert!(list[0].folder.ends_with('\\'));
        assert_eq!(list[0].name, "My Game");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
