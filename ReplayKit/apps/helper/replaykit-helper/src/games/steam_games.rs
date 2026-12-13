// The games steam installed, read from its library list, the app manifests and the app cache; a captured exe inside one of their folders is that game
use crate::games::game_catalog::{self, Game};
use crate::games::steam_data;
use crate::games::sys::{self, Hive, View};
use crate::locales;
use crate::log;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Default)]
pub struct Library {
    // keyed by folder with a trailing separator, compared without case
    folders: Vec<(String, Game)>,
    // the steamapps folders the read looked in, so the next refresh can tell whether anything was installed or removed
    scanned: Vec<PathBuf>,
}

impl Library {
    fn find(&self, file: &str) -> Option<Game> {
        let path = local_path(file)?;
        let name = Path::new(&path).file_name()?.to_string_lossy().to_string();
        if !path.to_lowercase().ends_with(".exe") || !game_catalog::playable(&name) {
            return None;
        }
        let lower = path.to_lowercase();
        let matches: Vec<&(String, Game)> = self.folders.iter().filter(|(f, _)| lower.starts_with(f)).collect();
        if matches.len() != 1 || !Path::new(&path).is_file() {
            return None;
        }
        let mut current: Option<&Path> = Some(Path::new(&path));
        while let Some(c) = current {
            if c.as_os_str().is_empty() {
                break;
            }
            if let Ok(meta) = std::fs::symlink_metadata(c)
                && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            {
                return None;
            }
            current = c.parent();
        }
        Some(matches[0].1.clone())
    }
}

struct State {
    library: Arc<Library>,
    refresh_at: Option<Instant>,
    pending: bool,
    status: String,
    read_signature: String,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(State { library: Arc::new(Library::default()), refresh_at: None, pending: false, status: "not-checked".into(), read_signature: String::new() }))
}

fn ticks(t: std::time::SystemTime) -> String {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_nanos().to_string()).unwrap_or_default()
}

// what a read of the library depends on: the library list, the app cache and every steamapps folder, whose write time changes when a game is installed or removed
fn signature(root: &str, last: &Library) -> String {
    let mut parts = Vec::new();
    for file in [Path::new(root).join("steamapps").join("libraryfolders.vdf"), Path::new(root).join("appcache").join("appinfo.vdf")] {
        parts.push(match std::fs::metadata(&file).ok().filter(|m| m.is_file()) {
            Some(m) => format!("{}:{}", m.len(), m.modified().map(ticks).unwrap_or_default()),
            None => "none".into(),
        });
    }
    for apps in &last.scanned {
        parts.push(
            std::fs::metadata(apps)
                .ok()
                .filter(|m| m.is_dir())
                .and_then(|m| m.modified().ok())
                .map(ticks)
                .unwrap_or_else(|| "none".into()),
        );
    }
    format!("{root}|{}", parts.join("|"))
}

fn local_path(path: &str) -> Option<String> {
    let c: Vec<char> = path.chars().collect();
    if path.trim().is_empty() || c.len() < 3 || c.len() > 32767 || !c[0].is_ascii_alphabetic() || c[1] != ':' || (c[2] != '\\' && c[2] != '/') || path[2..].contains(':') {
        return None;
    }
    let full = std::path::absolute(Path::new(path)).ok()?;
    Some(full.to_string_lossy().trim_end_matches(['\\', '/']).to_string())
}

fn root() -> Option<String> {
    if let Some(k) = sys::open(Hive::CurrentUser, View::Default, r"Software\Valve\Steam")
        && let Some(r) = k.string("SteamPath").and_then(|p| local_path(&p))
    {
        return Some(r);
    }
    sys::open(Hive::LocalMachine, View::Bits32, r"Software\Valve\Steam").and_then(|k| k.string("InstallPath")).and_then(|p| local_path(&p))
}

const INVALID_NAME_CHARS: &[char] = &['"', '<', '>', '|', ':', '*', '?', '\\', '/'];

pub fn read(root: &str) -> Result<Library, String> {
    let root = local_path(root).ok_or_else(|| locales::message("clips.invalidSteamInstallation", &[]))?;
    let mut folders: Vec<String> = vec![root.clone()];
    let file = Path::new(&root).join("steamapps").join("libraryfolders.vdf");
    if file.is_file() {
        let doc = steam_data::text(&file)?;
        let entries = doc.get("libraryfolders").and_then(Value::as_object).filter(|e| e.len() <= 64).ok_or_else(|| locales::message("clips.invalidSteamLibraryList", &[]))?;
        for value in entries.values() {
            let raw = match value {
                Value::String(s) => Some(s.clone()),
                other => other.get("path").and_then(Value::as_str).map(ToOwned::to_owned),
            };
            if let Some(p) = raw.and_then(|r| local_path(&r))
                && !folders.iter().any(|f| f.eq_ignore_ascii_case(&p))
            {
                folders.push(p);
            }
        }
    }
    let mut installed: Vec<(u32, String, String)> = Vec::new();
    let mut result = Library::default();
    for folder in &folders {
        let apps = Path::new(folder).join("steamapps");
        result.scanned.push(apps.clone());
        let Ok(rd) = std::fs::read_dir(&apps) else { continue };
        for entry in rd
            .flatten()
            .filter(|e| {
                if !e.file_type().is_ok_and(|t| !t.is_dir()) {
                    return false;
                }
                let lower = e.file_name().to_string_lossy().to_lowercase();
                lower.starts_with("appmanifest_") && lower.ends_with(".acf")
            })
            .take(10001)
        {
            let name = entry.file_name().to_string_lossy().to_string();
            if installed.len() >= 10000 {
                return Err(locales::message("clips.tooManyInstalledSteamApps", &[]));
            }
            let manifest = entry.path();
            let doc = steam_data::text(&manifest)?;
            let Some(app) = doc.get("AppState").and_then(Value::as_object) else { continue };
            let Some(id) = app.get("appid").and_then(Value::as_str).and_then(|s| s.parse::<u32>().ok()).filter(|i| *i != 0) else { continue };
            let Some(flags) = app.get("StateFlags").and_then(Value::as_str).and_then(|s| s.parse::<u32>().ok()) else { continue };
            if flags & 4 == 0 || !name.eq_ignore_ascii_case(&format!("appmanifest_{id}.acf")) {
                continue;
            }
            let game_name = app.get("name").and_then(Value::as_str).unwrap_or("");
            let directory = app.get("installdir").and_then(Value::as_str).unwrap_or("");
            if game_name.trim().is_empty() || game_name.chars().count() > 160 || game_name.chars().any(char::is_control) {
                continue;
            }
            if directory.trim().is_empty() || directory == "." || directory == ".." || directory.chars().any(|c| c.is_control() || INVALID_NAME_CHARS.contains(&c)) {
                continue;
            }
            let path = std::path::absolute(apps.join("common").join(directory)).map_err(|e| e.to_string())?;
            if path.is_dir() {
                installed.push((id, game_name.to_string(), format!("{}\\", path.to_string_lossy().trim_end_matches('\\'))));
            }
        }
    }
    if installed.is_empty() {
        return Ok(result);
    }
    let wanted: HashSet<u32> = installed.iter().map(|p| p.0).collect();
    let info: HashMap<u32, serde_json::Map<String, Value>> = steam_data::apps(&Path::new(&root).join("appcache").join("appinfo.vdf"), &wanted)?;
    for (id, name, folder) in installed {
        let Some(details) = info.get(&id) else { continue };
        let kind = details.get("common").and_then(|c| c.get("type")).and_then(Value::as_str).unwrap_or("");
        if !kind.eq_ignore_ascii_case("game") && !kind.eq_ignore_ascii_case("demo") {
            continue;
        }
        let folder_lower = folder.to_lowercase();
        if result.folders.iter().any(|(f, _)| f == &folder_lower) {
            return Err(locales::message("clips.ambiguousSteamInstallation", &[]));
        }
        let game = game_catalog::known(&name).unwrap_or_else(|| Game::simple(&format!("steam-{id}"), &name));
        result.folders.push((folder_lower, game));
    }
    Ok(result)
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
        let mut next = Arc::new(Library::default());
        let mut message = "unavailable".to_string();
        let run = (|| -> Result<(), String> {
            match root() {
                None => message = "not-installed".into(),
                Some(root) => {
                    // nothing steam keeps about installed games changed since the last read, so that read still stands
                    let (last, last_signature, last_status) = {
                        let s = state().lock().unwrap_or_else(|e| e.into_inner());
                        (s.library.clone(), s.read_signature.clone(), s.status.clone())
                    };
                    let mut sig = signature(&root, &last);
                    if last_status == "ready" && sig == last_signature {
                        next = last;
                    } else {
                        let fresh = read(&root)?;
                        sig = signature(&root, &fresh);
                        next = Arc::new(fresh);
                    }
                    state().lock().unwrap_or_else(|e| e.into_inner()).read_signature = sig;
                    message = "ready".into();
                }
            }
            Ok(())
        })();
        // the readers refuse any file they do not understand; errors stay contained on this worker thread
        if let Err(e) = run {
            log::write(&format!("Local Steam metadata unavailable: {e}"));
            next = Arc::new(Library::default());
            message = "unavailable".into();
        }
        let mut s = state().lock().unwrap_or_else(|e| e.into_inner());
        s.library = next;
        s.status = message;
        s.pending = false;
    });
}

pub fn find(path: &str) -> Option<Game> {
    refresh();
    let snapshot = state().lock().unwrap_or_else(|e| e.into_inner()).library.clone();
    snapshot.find(path)
}

pub fn games() -> Vec<Game> {
    refresh();
    state().lock().unwrap_or_else(|e| e.into_inner()).library.folders.iter().map(|(_, g)| g.clone()).collect()
}

// the first read of the steam library is done, so a game it did not find is not about to show up
pub fn settled() -> bool {
    let s = state().lock().unwrap_or_else(|e| e.into_inner());
    s.status != "not-checked" && !s.pending
}

pub fn status() -> Value {
    let s = state().lock().unwrap_or_else(|e| e.into_inner());
    json!({ "status": s.status, "refreshing": s.pending, "games": s.library.folders.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_appinfo_v40(entries: &[(u32, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((0x075644u32 << 8) | 40).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        for &(id, kind) in entries {
            let mut payload = Vec::new();
            payload.push(0);
            payload.extend_from_slice(b"appinfo\0");
            payload.push(0);
            payload.extend_from_slice(b"common\0");
            payload.push(1);
            payload.extend_from_slice(b"type\0");
            payload.extend_from_slice(kind.as_bytes());
            payload.push(0);
            payload.push(8);
            payload.push(8);
            payload.push(8);
            let size = 60u32 + payload.len() as u32;
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&[0u8; 60]);
            out.extend_from_slice(&payload);
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[test]
    fn local_path_validates_drive_and_rejects_non_ascii_and_extra_colons() {
        assert!(local_path(r"C:\Games\Test").is_some());
        assert!(local_path("C:/Games/Test/").is_some());
        assert!(local_path(r"\\server\share").is_none());
        assert!(local_path(r"C:\Games\a:b").is_none());
        assert!(local_path("é:\\Games\\Test").is_none());
        assert!(local_path("relative\\path").is_none());
    }

    #[test]
    fn read_filters_games_demos_tools_and_finds_playable_exe() {
        let root = std::env::temp_dir().join(format!("rk_steam_test_{}", uuid::Uuid::new_v4().simple()));
        let apps = root.join("steamapps");
        let common = apps.join("common");
        let game_dir = common.join("MyIndie");
        let tool_dir = common.join("MyTool");
        let appcache = root.join("appcache");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::create_dir_all(&tool_dir).unwrap();
        std::fs::create_dir_all(&appcache).unwrap();

        let game_exe = game_dir.join("myindie.exe");
        let launcher_exe = game_dir.join("myindie_launcher.exe");
        let tool_exe = tool_dir.join("tool.exe");
        std::fs::write(&game_exe, b"exe").unwrap();
        std::fs::write(&launcher_exe, b"exe").unwrap();
        std::fs::write(&tool_exe, b"exe").unwrap();

        std::fs::write(
            apps.join("appmanifest_1001.acf"),
            "\"AppState\" { \"appid\" \"1001\" \"StateFlags\" \"4\" \"name\" \"My Unique Indie\" \"installdir\" \"MyIndie\" }",
        )
        .unwrap();
        // tool should be skipped by appinfo type filter
        std::fs::write(
            apps.join("appmanifest_1002.acf"),
            "\"AppState\" { \"appid\" \"1002\" \"StateFlags\" \"4\" \"name\" \"My Tool\" \"installdir\" \"MyTool\" }",
        )
        .unwrap();
        // StateFlags without bit 4 (not installed) should be skipped
        std::fs::write(
            apps.join("appmanifest_1003.acf"),
            "\"AppState\" { \"appid\" \"1003\" \"StateFlags\" \"2\" \"name\" \"Uninstalled\" \"installdir\" \"MyIndie\" }",
        )
        .unwrap();
        std::fs::write(appcache.join("appinfo.vdf"), build_appinfo_v40(&[(1001, "Game"), (1002, "Tool")])).unwrap();

        let lib = read(&root.to_string_lossy()).expect("steam library should parse");
        assert_eq!(lib.folders.len(), 1);
        let found = lib.find(&game_exe.to_string_lossy()).expect("game exe should match");
        assert_eq!(found.id, "steam-1001");
        assert_eq!(found.name, "My Unique Indie");
        // launcher exe inside the game folder is filtered out by playable()
        assert!(lib.find(&launcher_exe.to_string_lossy()).is_none());
        // tool exe is not in the library
        assert!(lib.find(&tool_exe.to_string_lossy()).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
