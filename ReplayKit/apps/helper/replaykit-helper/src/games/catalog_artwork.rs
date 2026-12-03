// The art of catalog games from the discord and steam image servers, kept in memory and on disk, with each provider spaced out and cooled down when it asks for it
use crate::games::game_catalog::{self, Game};
use crate::log;
use crate::winhttp;
use regex::Regex;
use std::collections::HashMap;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const CACHE_LIMIT: usize = 96;
const MAX_BYTES: usize = 192 * 1024;
const DISK_LIMIT: usize = 256;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const SCRAPE_RETRY: Duration = Duration::from_secs(30 * 60);

struct Provider {
    spacing: Duration,
    state: Mutex<(Option<Instant>, Option<Instant>)>,
}

impl Provider {
    const fn new(spacing_ms: u64) -> Provider {
        Provider { spacing: Duration::from_millis(spacing_ms), state: Mutex::new((None, None)) }
    }

    fn reserve(&self) -> bool {
        let delay;
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if s.1.is_some_and(|b| b > now) {
                return false;
            }
            delay = s.0.filter(|n| *n > now).map(|n| n - now).unwrap_or_default();
            if delay > Duration::from_millis(750) {
                return false;
            }
            s.0 = Some(now + delay + self.spacing);
        }
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1.is_none_or(|b| b <= Instant::now())
    }

    fn cool_down(&self, retry_after: Option<&str>) {
        let wait = retry_after.and_then(parse_retry_after).unwrap_or(Duration::from_secs(60)).max(Duration::from_secs(1));
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let until = Instant::now() + wait;
        if s.1.is_none_or(|b| until > b) {
            s.1 = Some(until);
        }
    }
}

// a retry-after holds seconds or an http date
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let v = value.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = chrono::DateTime::parse_from_rfc2822(v).ok()?;
    let delta = at.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some(delta.to_std().unwrap_or_default())
}

static STEAM: Provider = Provider::new(250);
static STEAM_STORE: Provider = Provider::new(500);
static STEAM_COMMUNITY: Provider = Provider::new(500);
static DISCORD: Provider = Provider::new(250);

fn cache_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\A(?:discord-[0-9]{1,24}-[a-f0-9]{32}\.png|steam-(?:square-)?[0-9]{1,10}\.jpg)\z").unwrap())
}

fn steam_icon_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"class="apphub_AppIcon"[^>]*>\s*<img\s+src="https://shared\.(?:fastly|akamai)\.steamstatic\.com/community_assets/images/apps/([0-9]{1,10})/([a-f0-9]{40})\.jpg""#).unwrap()
    })
}

type Cached = (Option<Arc<Vec<u8>>>, Instant);

fn memory() -> &'static Mutex<HashMap<String, Cached>> {
    static M: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

// one download per name at a time; a second caller waits for the first one
fn pending() -> &'static (Mutex<HashMap<String, ()>>, Condvar) {
    static P: OnceLock<(Mutex<HashMap<String, ()>>, Condvar)> = OnceLock::new();
    P.get_or_init(|| (Mutex::new(HashMap::new()), Condvar::new()))
}

fn downloads() -> &'static (Mutex<usize>, Condvar) {
    static D: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    D.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn disk_gate() -> &'static Mutex<()> {
    static G: OnceLock<Mutex<()>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(()))
}

pub fn get(id: &str) -> Option<(Vec<u8>, &'static str)> {
    if !game_catalog::valid_id(id) {
        return None;
    }
    let game = game_catalog::get(id).ok().flatten()?;
    let steam = if game.steam_app_id != 0 { game.steam_app_id } else { game_catalog::steam_app_id_for(id) };
    let source = if id.starts_with("steam-") && steam != 0 { game_catalog::by_steam_id(steam).unwrap_or_else(|| game.clone()) } else { game.clone() };
    if source.icon_hash.is_none() && steam == 0 {
        return None;
    }
    if steam != 0 {
        let hash = source.steam_icon_hash.clone();
        if let Some(bytes) = artwork(&format!("steam-square-{steam}.jpg"), "image/jpeg", move || fetch_steam(steam, hash.as_deref())) {
            return Some((bytes.to_vec(), "image/jpeg"));
        }
    }
    if let Some(hash) = source.icon_hash.clone() {
        let url = discord_icon_url(&source.id, &hash, 64);
        if let Some(bytes) = artwork(&format!("discord-{}-{hash}.png", source.id), "image/png", move || fetch(&url, "image/png", &DISCORD, 0)) {
            return Some((bytes.to_vec(), "image/png"));
        }
    }
    None
}

fn discord_icon_url(id: &str, hash: &str, size: u32) -> String {
    format!("https://cdn.discordapp.com/app-icons/{}/{}.png?size={size}", urlencoding::encode(id), urlencoding::encode(hash))
}

fn steam_icon_url(app_id: u32, hash: &str) -> String {
    format!("https://shared.fastly.steamstatic.com/community_assets/images/apps/{app_id}/{hash}.jpg")
}

// where the art of a game can be seen on the web, for the discord presence, which shows images by address only: the icon discord keeps for a catalog game, else the steam icon, read from the store page when the catalog has no hash for it; none when the art exists only on this pc. it may wait on the network, so only the presence thread calls it
pub fn public_url(game: Option<&Game>) -> Option<String> {
    let game = game?;
    if let Some(h) = &game.icon_hash {
        return Some(discord_icon_url(&game.id, h, 512));
    }
    let steam = if game.steam_app_id != 0 { game.steam_app_id } else { game_catalog::steam_app_id_for(&game.id) };
    let looked_up = if steam != 0 { game_catalog::by_steam_id(steam) } else { None };
    let source = looked_up.as_ref().unwrap_or(game);
    // a steam library game is a steam- id of its own, while the catalog entry with the same app id holds the discord icon
    if let Some(h) = &source.icon_hash {
        return Some(discord_icon_url(&source.id, h, 512));
    }
    // a game a launcher named a little differently from the catalog, or one the catalog only knows by name
    if looked_up.as_ref().is_none_or(|s| s.id == game.id)
        && let Some(twin) = game_catalog::art_twin(&game.name)
        && let Some(h) = &twin.icon_hash
    {
        return Some(discord_icon_url(&twin.id, h, 512));
    }
    if steam == 0 {
        return None;
    }
    let hash = source.steam_icon_hash.clone().or_else(|| scraped_steam_icon_hash(steam))?;
    Some(steam_icon_url(steam, &hash))
}

fn artwork(name: &str, kind: &'static str, download: impl FnOnce() -> Option<Vec<u8>>) -> Option<Arc<Vec<u8>>> {
    if !cache_name().is_match(name) {
        return None;
    }
    {
        let (m, cv) = pending();
        let mut busy = m.lock().unwrap_or_else(|e| e.into_inner());
        while busy.contains_key(name) {
            busy = cv.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        if let Some((bytes, expires)) = memory().lock().unwrap_or_else(|e| e.into_inner()).get(name)
            && *expires > Instant::now()
        {
            return bytes.clone();
        }
        busy.insert(name.to_string(), ());
    }
    let bytes = read_or_download(name, kind, download).map(Arc::new);
    {
        let mut cache = memory().lock().unwrap_or_else(|e| e.into_inner());
        if !cache.contains_key(name) && cache.len() >= CACHE_LIMIT
            && let Some(oldest) = cache.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
        let ttl = if bytes.is_none() { Duration::from_secs(120) } else { Duration::from_secs(720 * 60) };
        cache.insert(name.to_string(), (bytes.clone(), Instant::now() + ttl));
    }
    let (m, cv) = pending();
    m.lock().unwrap_or_else(|e| e.into_inner()).remove(name);
    cv.notify_all();
    bytes
}

fn plain_directory(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}

fn read_or_download(name: &str, kind: &str, download: impl FnOnce() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let icons = game_catalog::icon_dir();
    let directory = icons.join("catalog");
    let path = directory.join(name);
    {
        let _g = disk_gate().lock().unwrap_or_else(|e| e.into_inner());
        if plain_directory(&icons)
            && plain_directory(&directory)
            && let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && meta.len() as usize <= MAX_BYTES
            && meta.modified().is_ok_and(|m| SystemTime::now().duration_since(m).unwrap_or_default() <= Duration::from_secs(7 * 86400))
        {
            match std::fs::read(&path) {
                Ok(cached) if is_image(&cached, kind) => return Some(cached),
                Ok(_) => {}
                Err(e) => log::write(&format!("Catalog artwork cache read failed: {e}")),
            }
        }
    }
    {
        let (m, cv) = downloads();
        let guard = m.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, timeout) = cv.wait_timeout_while(guard, Duration::from_millis(750), |n| *n >= 4).unwrap_or_else(|e| e.into_inner());
        if timeout.timed_out() && *guard >= 4 {
            return None;
        }
        *guard += 1;
    }
    let bytes = download();
    {
        let (m, cv) = downloads();
        *m.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        cv.notify_one();
    }
    let bytes = bytes?;
    let write = || -> std::io::Result<()> {
        let _g = disk_gate().lock().unwrap_or_else(|e| e.into_inner());
        std::fs::create_dir_all(&icons)?;
        if !plain_directory(&icons) {
            return Ok(());
        }
        std::fs::create_dir_all(&directory)?;
        if !plain_directory(&directory) {
            return Ok(());
        }
        let exists = path.exists();
        if exists && std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0) {
            return Ok(());
        }
        let mut files: Vec<(String, SystemTime)> = std::fs::read_dir(&directory)?
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                let m = std::fs::symlink_metadata(e.path()).ok()?;
                (m.is_file() && cache_name().is_match(&n) && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
                    .then(|| (n, m.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
            })
            .collect();
        files.sort_by_key(|f| f.1);
        let excess = (files.len() + usize::from(!exists)).saturating_sub(DISK_LIMIT);
        for (n, _) in files.iter().filter(|f| f.0 != name).take(excess) {
            let _ = std::fs::remove_file(directory.join(n));
        }
        let temporary = directory.join(format!("{name}.{}.part", uuid::Uuid::new_v4().simple()));
        let result = std::fs::write(&temporary, &bytes).and_then(|_| crate::win32::move_file_replace(&temporary, &path));
        if temporary.exists() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    };
    if let Err(e) = write() {
        log::write(&format!("Catalog artwork cache write failed: {e}"));
    }
    Some(bytes)
}

fn is_image(bytes: &[u8], kind: &str) -> bool {
    if kind == "image/png" {
        return bytes.len() >= 24 && bytes[..8] == PNG_SIGNATURE;
    }
    bytes.len() >= 4 && bytes[0] == 255 && bytes[1] == 216 && bytes[2] == 255
}

fn steam_icon_hash(html: &str, app_id: u32) -> Option<String> {
    let c = steam_icon_re().captures(html)?;
    (c[1] == app_id.to_string()).then(|| c[2].to_string())
}

fn fetch_steam(app_id: u32, hash: Option<&str>) -> Option<Vec<u8>> {
    let hash = hash.map(ToOwned::to_owned).or_else(|| scraped_steam_icon_hash(app_id))?;
    fetch(&steam_icon_url(app_id, &hash), "image/jpeg", &STEAM, 0)
}

// the icon hash of a steam game the catalog has none for, read from its store page and then its community page; a found hash is kept for the session and a miss is asked again after a while
fn scraped_steam_icon_hash(app_id: u32) -> Option<String> {
    type ScrapeCache = HashMap<u32, (Option<String>, Instant)>;
    static SCRAPED: OnceLock<Mutex<ScrapeCache>> = OnceLock::new();
    let scraped = SCRAPED.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((hash, at)) = scraped.lock().unwrap_or_else(|e| e.into_inner()).get(&app_id)
        && (hash.is_some() || at.elapsed() < SCRAPE_RETRY)
    {
        return hash.clone();
    }
    let mut hash = fetch(&format!("https://store.steampowered.com/app/{app_id}/"), "text/html", &STEAM_STORE, 128 * 1024)
        .and_then(|page| steam_icon_hash(&String::from_utf8_lossy(&page), app_id));
    if hash.is_none() {
        hash = fetch(&format!("https://steamcommunity.com/app/{app_id}"), "text/html", &STEAM_COMMUNITY, 64 * 1024)
            .and_then(|page| steam_icon_hash(&String::from_utf8_lossy(&page), app_id));
    }
    scraped.lock().unwrap_or_else(|e| e.into_inner()).insert(app_id, (hash.clone(), Instant::now()));
    hash
}

fn fetch(url: &str, kind: &str, provider: &Provider, prefix_bytes: usize) -> Option<Vec<u8>> {
    if !provider.reserve() {
        return None;
    }
    let limit = if prefix_bytes == 0 { MAX_BYTES + 1 } else { prefix_bytes };
    let mut body: Vec<u8> = Vec::new();
    let mut accepted = false;
    let head = winhttp::request_with_head(
        "GET",
        url,
        &[],
        None,
        3000,
        false,
        |head| {
            if head.status == 429 || head.status == 503 {
                provider.cool_down(head.retry_after.as_deref());
                let host = url.split('/').nth(2).unwrap_or("");
                log::write(&format!("Catalog artwork cooling down {host} after HTTP {}", head.status));
            }
            let media = head.content_type.as_deref().unwrap_or("").split(';').next().unwrap_or("").trim().to_lowercase();
            accepted = (200..300).contains(&head.status) && media == kind && !(prefix_bytes == 0 && head.content_length.is_some_and(|l| l as usize > MAX_BYTES));
            accepted
        },
        |chunk| {
            // the app icon is near the top of the page, so the rest is skipped
            let room = limit - body.len();
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            Ok(body.len() < limit)
        },
    )
    .ok()?;
    let _ = head;
    if !accepted || (prefix_bytes == 0 && body.len() > MAX_BYTES) {
        return None;
    }
    (prefix_bytes != 0 || is_image(&body, kind)).then_some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_signatures_and_cache_names() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.resize(32, 0);
        assert!(is_image(&png, "image/png"));
        assert!(!is_image(&[1, 2, 3], "image/png"));
        assert!(is_image(&[255, 216, 255, 224], "image/jpeg"));
        assert!(!is_image(&[0, 0, 0, 0], "image/jpeg"));

        assert!(cache_name().is_match("steam-square-730.jpg"));
        assert!(cache_name().is_match("discord-123456-0123456789abcdef0123456789abcdef.png"));
        assert!(!cache_name().is_match("../evil.png"));
    }

    #[test]
    fn steam_icon_hash_extracts_matching_app_only() {
        let html = r#"<div class="apphub_AppIcon"><img src="https://shared.fastly.steamstatic.com/community_assets/images/apps/730/0123456789abcdef0123456789abcdef01234567.jpg"></div>"#;
        assert_eq!(steam_icon_hash(html, 730).as_deref(), Some("0123456789abcdef0123456789abcdef01234567"));
        assert!(steam_icon_hash(html, 570).is_none());
    }

    #[test]
    fn parse_retry_after_handles_seconds_and_http_date() {
        assert_eq!(parse_retry_after("45"), Some(Duration::from_secs(45)));
        assert!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT").is_some());
        assert!(parse_retry_after("invalid").is_none());
    }
}
