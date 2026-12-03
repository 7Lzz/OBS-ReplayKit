// The samples of what was captured, cut into the timed rows a clip keeps, and the summary that says which game a clip goes by
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

struct Sample {
    at: i64,
    until: i64,
    kind: String,
    id: String,
    name: String,
    // why a stretch has no game or desktop, and the program that was not recognised as a game
    why: String,
    app: String,
}

// the reasons a stretch of a clip can be unassigned, which the clips page puts into words
const REASONS: &[&str] = &[
    "no-visible-capture", "capture-not-live", "multiple-captures", "foreground-unavailable", "capture-target-not-focused",
    "display-not-found", "shown-window-unreadable", "not-recognised", "no-evidence",
];

const VIDEO_GAMES_KEY: &str = "videoGames";
// what a capture keeps about its game beside the timeline: the roblox experience and the icon the game had
pub const GAME_DETAIL_KEYS: &[&str] = &["experience", "gameIcon"];
const VIDEO_GAME_ORDER_KEY: &str = "manualVideoGameOrder";
// the seconds at the end of a clip that may pass without evidence, the time it takes to switch to obs and press clip, before the game focused last stops being the game the clip ends on
const END_SLACK: f64 = 10.0;

struct History {
    samples: Vec<Sample>,
    session: String,
}

fn history() -> &'static Mutex<History> {
    static H: OnceLock<Mutex<History>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(History { samples: Vec::new(), session: String::new() }))
}

pub fn count() -> usize {
    history().lock().unwrap_or_else(|e| e.into_inner()).samples.len()
}

fn known_reason(why: &str) -> bool {
    REASONS.contains(&why)
}

fn clean_why(kind: &str, why: &str) -> String {
    if kind == "unknown" && known_reason(why) { why.to_string() } else { String::new() }
}

// only the file name of a program, never its folder, and nothing a tooltip could not show
fn clean_app(app: &str) -> String {
    let normalized = app.replace('/', "\\");
    let name = normalized.rsplit(['\\', ':']).next().unwrap_or("");
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) { String::new() } else { name.to_string() }
}

pub fn observe(at: i64, key: &str, kind: &str, id: &str, name: &str, why: &str, app: &str) {
    let why = clean_why(kind, why);
    let app = if why == "not-recognised" { clean_app(app) } else { String::new() };
    let mut h = history().lock().unwrap_or_else(|e| e.into_inner());
    if key != h.session {
        h.samples.clear();
        h.session = key.to_string();
    }
    if let Some(last) = h.samples.last_mut() {
        if at <= last.until - 1500 {
            return;
        }
        if at <= last.until && last.kind == kind && last.id == id && last.name == name && last.why == why && last.app == app {
            last.until = at + 1500;
        } else {
            h.samples.push(Sample { at, until: at + 1500, kind: kind.into(), id: id.into(), name: name.into(), why, app });
        }
    } else {
        h.samples.push(Sample { at, until: at + 1500, kind: kind.into(), id: id.into(), name: name.into(), why, app });
    }
    h.samples.retain(|s| s.until >= at - 604_800_000);
    let len = h.samples.len();
    if len > 8192 {
        h.samples.drain(0..len - 8192);
    }
}

pub fn between(start: i64, end: i64) -> Map<String, Value> {
    let mut rows: Vec<Value> = Vec::new();
    if end <= start {
        return pack(0.0, rows, false);
    }
    {
        let h = history().lock().unwrap_or_else(|e| e.into_inner());
        for (i, sample) in h.samples.iter().enumerate() {
            let next = h.samples.get(i + 1).map(|s| s.at).unwrap_or(end);
            let until = next.min(sample.until);
            let left = start.max(sample.at);
            let right = end.min(until);
            if right <= left {
                continue;
            }
            add(&mut rows, (left - start) as f64 / 1000.0, (right - start) as f64 / 1000.0, &sample.kind, &sample.id, &sample.name, &sample.why, &sample.app);
        }
    }
    pack((end - start) as f64 / 1000.0, rows, false)
}

pub fn pack(duration: f64, rows: Vec<Value>, manual: bool) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("v".into(), json!(1));
    m.insert("duration".into(), json!(duration));
    m.insert("intervals".into(), Value::Array(rows));
    m.insert("manual".into(), json!(manual));
    m
}

pub fn pieces(bounds: &[Value], lengths: &[f64], duration: f64) -> Map<String, Value> {
    let mut output: Vec<Map<String, Value>> = Vec::new();
    if !number(duration) || duration <= 0.0 || bounds.len() != lengths.len() {
        return pack(duration.max(0.0), Vec::new(), false);
    }
    let mut remaining = duration;
    let mut i = lengths.len();
    while i > 0 && remaining > 0.000001 {
        i -= 1;
        let length = lengths[i];
        if !number(length) || length <= 0.0 {
            return pack(duration, Vec::new(), false);
        }
        let used = remaining.min(length);
        let offset = remaining - used;
        let start = bounds[i].get("s").and_then(Value::as_i64).unwrap_or(0);
        let end = bounds[i].get("e").and_then(Value::as_i64).unwrap_or(0);
        if start > 0 && end > start && ((end - start) as f64 / 1000.0 - length).abs() <= 0.25 {
            let left = start + ((end - start) as f64 * ((length - used) / length)).round() as i64;
            let captured = between(left, end);
            let wall_length = captured.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
            if wall_length > 0.0 {
                for row in captured.get("intervals").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(mut mapped) = row.as_object().cloned() {
                        let s = read_number(row.get("s"));
                        let e = read_number(row.get("e"));
                        mapped.insert("s".into(), json!(offset + s * used / wall_length));
                        mapped.insert("e".into(), json!(offset + e * used / wall_length));
                        output.push(mapped);
                    }
                }
            }
        }
        remaining -= used;
    }
    output.sort_by(|a, b| read_number(a.get("s")).partial_cmp(&read_number(b.get("s"))).unwrap_or(std::cmp::Ordering::Equal));
    let mut intervals = Vec::new();
    for row in &output {
        let row = Value::Object(row.clone());
        add_row(&mut intervals, read_number(row.get("s")), read_number(row.get("e")), &row);
    }
    pack(duration, intervals, false)
}

pub fn number(n: f64) -> bool {
    n.is_finite()
}

pub fn read_number(token: Option<&Value>) -> f64 {
    token.filter(|t| t.is_number()).and_then(Value::as_f64).unwrap_or(f64::NAN)
}

pub fn read_text(token: Option<&Value>) -> String {
    token.and_then(Value::as_str).unwrap_or("").to_string()
}

fn known_game(id: &str, name: &str) -> bool {
    let (il, nl) = (id.chars().count(), name.chars().count());
    il > 0 && il <= 80 && nl > 0 && nl <= 160
}

pub fn has_video_games(capture: Option<&Map<String, Value>>) -> bool {
    capture.and_then(|c| c.get(VIDEO_GAMES_KEY)).is_some_and(Value::is_array)
}

pub fn set_video_games(capture: &mut Map<String, Value>, rows: Vec<Value>, keep_order: bool) {
    capture.insert(VIDEO_GAMES_KEY.into(), Value::Array(rows));
    if keep_order {
        capture.insert(VIDEO_GAME_ORDER_KEY.into(), json!(true));
    }
}

fn keep_video_game_order(capture: Option<&Map<String, Value>>) -> bool {
    capture.and_then(|c| c.get(VIDEO_GAME_ORDER_KEY)).and_then(Value::as_bool) == Some(true)
}

#[allow(clippy::too_many_arguments)]
pub fn add(rows: &mut Vec<Value>, start: f64, end: f64, kind: &str, id: &str, name: &str, why: &str, app: &str) {
    if !number(start) || !number(end) || start < 0.0 || end <= start || rows.len() >= 8192 {
        return;
    }
    let why = clean_why(kind, why);
    let app = if why == "not-recognised" { clean_app(app) } else { String::new() };
    if let Some(previous) = rows.last_mut().and_then(Value::as_object_mut)
        && previous.get("kind").and_then(Value::as_str) == Some(kind)
        && previous.get("id").and_then(Value::as_str) == Some(id)
        && read_text(previous.get("why")) == why
        && read_text(previous.get("app")) == app
        && (read_number(previous.get("e")) - start).abs() < 0.002
    {
        previous.insert("e".into(), json!(end));
        return;
    }
    let mut row = Map::new();
    row.insert("s".into(), json!(start));
    row.insert("e".into(), json!(end));
    row.insert("kind".into(), json!(kind));
    row.insert("id".into(), json!(id));
    row.insert("name".into(), json!(name));
    if !why.is_empty() {
        row.insert("why".into(), json!(why));
    }
    if !app.is_empty() {
        row.insert("app".into(), json!(app));
    }
    rows.push(Value::Object(row));
}

// a stored row copied onto a new place in time, keeping what it says and why
pub fn add_row(rows: &mut Vec<Value>, start: f64, end: f64, row: &Value) {
    add(
        rows,
        start,
        end,
        &read_text(row.get("kind")),
        &read_text(row.get("id")),
        &read_text(row.get("name")),
        &read_text(row.get("why")),
        &read_text(row.get("app")),
    );
}

pub fn cut(capture: Option<&Map<String, Value>>, start: f64, end: f64, rate: f64) -> Map<String, Value> {
    if !number(start) || !number(end) || !number(rate) || start < 0.0 || end <= start || rate <= 0.0 {
        return pack(0.0, Vec::new(), false);
    }
    let rows = cut_rows(capture.and_then(|c| c.get("intervals")).and_then(Value::as_array), start, end, rate);
    let manual = capture.and_then(|c| c.get("manual")).and_then(Value::as_bool).unwrap_or(false);
    let mut result = pack((end - start) / rate, rows, manual);
    if let Some(games) = capture.and_then(|c| c.get(VIDEO_GAMES_KEY)).and_then(Value::as_array) {
        let cut_games = cut_rows(Some(games), start, end, rate);
        set_video_games(&mut result, cut_games, keep_video_game_order(capture));
    }
    if let Some(original) = capture.and_then(|c| c.get("original")).and_then(Value::as_object) {
        let mut source = original.clone();
        source.remove("original");
        let mut cut_original = cut(Some(&source), start, end, rate);
        for key in GAME_DETAIL_KEYS {
            if let Some(detail) = source.get(*key).filter(|d| d.is_object()) {
                cut_original.insert((*key).into(), detail.clone());
            }
        }
        result.insert("original".into(), Value::Object(cut_original));
    }
    result
}

fn cut_rows(source: Option<&Vec<Value>>, start: f64, end: f64, rate: f64) -> Vec<Value> {
    let mut rows = Vec::new();
    for row in source.into_iter().flatten().filter(|r| r.is_object()) {
        let left = start.max(read_number(row.get("s")));
        let right = end.min(read_number(row.get("e")));
        if right > left {
            add_row(&mut rows, (left - start) / rate, (right - start) / rate, row);
        }
    }
    rows
}

// the game a clip goes by: its main game, or the one game it holds part of
pub fn main_game_id(summary: Option<&Map<String, Value>>) -> Option<String> {
    let summary = summary?;
    let id = if read_text(summary.get("kind")) == "game" {
        read_text(summary.get("id"))
    } else {
        read_text(summary.get("partial").and_then(|p| p.get("id")))
    };
    if id.is_empty() { None } else { Some(id) }
}

// normal footage contributes the game it goes by; previously edited footage keeps its timed labels
pub fn place_video_games(target: &mut Vec<Value>, cut: &Map<String, Value>, summary: &Map<String, Value>, at: f64) {
    if let Some(edited) = cut.get(VIDEO_GAMES_KEY).and_then(Value::as_array) {
        for row in edited.iter().filter(|r| r.is_object()) {
            add_row(target, at + read_number(row.get("s")), at + read_number(row.get("e")), row);
        }
        return;
    }
    let game = main_game_id(Some(summary)).unwrap_or_default();
    let mut ids: HashSet<String> = HashSet::new();
    if !game.is_empty() {
        ids.insert(game);
    } else if read_text(summary.get("kind")) == "mixed" {
        for row in summary.get("games").and_then(Value::as_array).into_iter().flatten() {
            ids.insert(read_text(row.get("id")));
        }
    }
    if ids.is_empty() {
        return;
    }
    for row in cut.get("intervals").and_then(Value::as_array).into_iter().flatten().filter(|r| r.is_object()) {
        if read_text(row.get("kind")) == "game" && ids.contains(&read_text(row.get("id"))) {
            add_row(target, at + read_number(row.get("s")), at + read_number(row.get("e")), row);
        }
    }
}

fn video_game_labels(capture: Option<&Map<String, Value>>, duration: f64) -> Vec<Value> {
    let mut labels = Vec::new();
    let Some(rows) = capture.and_then(|c| c.get(VIDEO_GAMES_KEY)).and_then(Value::as_array) else { return labels };
    if rows.len() > 8192 {
        return labels;
    }
    // groups keep the order their first span appeared in
    type GameSpanGroup = (String, String, Vec<(f64, f64)>);
    let mut groups: Vec<GameSpanGroup> = Vec::new();
    for row in rows.iter().filter(|r| r.is_object() && read_text(r.get("kind")) == "game") {
        let (start, end) = (read_number(row.get("s")), read_number(row.get("e")));
        let (id, name) = (read_text(row.get("id")), read_text(row.get("name")));
        if !(start >= 0.0 && end > start && end <= duration + 0.05 && known_game(&id, &name)) {
            continue;
        }
        match groups.iter_mut().find(|g| g.0 == id) {
            Some(g) => g.2.push((start, end)),
            None => groups.push((id, name, vec![(start, end)])),
        }
    }
    if !keep_video_game_order(capture) {
        groups.sort_by(|a, b| {
            let (ca, cb) = (covered_duration(&a.2), covered_duration(&b.2));
            cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal).then_with(|| {
                let ma = a.2.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
                let mb = b.2.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
                ma.partial_cmp(&mb).unwrap_or(std::cmp::Ordering::Equal)
            })
        });
    }
    for (id, name, _) in groups {
        labels.push(json!({ "id": id, "name": name }));
    }
    labels
}

fn covered_duration(spans: &[(f64, f64)]) -> f64 {
    let mut sorted = spans.to_vec();
    sorted.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let (mut duration, mut end) = (0.0, 0.0);
    for (s, e) in sorted {
        if e <= end {
            continue;
        }
        duration += e - end.max(s);
        end = e;
    }
    duration
}

fn bump(list: &mut Vec<(String, f64)>, key: &str, amount: f64) {
    match list.iter_mut().find(|p| p.0 == key) {
        Some(p) => p.1 += amount,
        None => list.push((key.to_string(), amount)),
    }
}

fn ranked_desc(list: &[(String, f64)]) -> Vec<(String, f64)> {
    let mut v = list.to_vec();
    // stable sort keeps insertion order among equal totals
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}

pub fn describe(capture: Option<&Map<String, Value>>) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("kind".into(), json!("unknown"));
    result.insert("name".into(), json!("Unassigned"));
    result.insert("games".into(), json!([]));
    let duration = read_number(capture.and_then(|c| c.get("duration")));
    if !number(duration) || duration <= 0.0 || duration > 604800.0 {
        return result;
    }
    let mut totals: Vec<(String, f64)> = Vec::new();
    let mut names: Vec<(String, String)> = Vec::new();
    let (mut last, mut covered) = (0.0f64, 0.0f64);
    // the time each reason for having no game covers, keyed by reason and program
    let mut unknown: Vec<(String, f64)> = Vec::new();
    let (mut end_kind, mut end_key, mut end_at) = (String::new(), String::new(), 0.0f64);
    let Some(intervals) = capture.and_then(|c| c.get("intervals")).and_then(Value::as_array) else { return result };
    if intervals.len() > 8192 {
        return result;
    }
    for row in intervals {
        if !row.is_object() {
            return result;
        }
        let (start, end) = (read_number(row.get("s")), read_number(row.get("e")));
        if !number(start) || !number(end) || start < last - 0.002 || end <= start || end > duration + 0.05 {
            return result;
        }
        last = end;
        covered += end - start;
        let (kind, id, name) = (read_text(row.get("kind")), read_text(row.get("id")), read_text(row.get("name")));
        if kind == "unknown" {
            let why = read_text(row.get("why"));
            if known_reason(&why) {
                let app = if why == "not-recognised" { clean_app(&read_text(row.get("app"))) } else { String::new() };
                bump(&mut unknown, &format!("{why}|{app}"), end - start);
            }
        }
        if kind != "desktop" && (kind != "game" || !known_game(&id, &name)) {
            continue;
        }
        let key = if kind == "desktop" { "desktop".to_string() } else { id };
        bump(&mut totals, &key, end - start);
        let shown = if kind == "desktop" { "Desktop".to_string() } else { name };
        match names.iter_mut().find(|n| n.0 == key) {
            Some(n) => n.1 = shown,
            None => names.push((key.clone(), shown)),
        }
        end_kind = kind;
        end_key = key;
        end_at = end;
    }
    let name_of = |id: &str| names.iter().find(|n| n.0 == id).map(|n| n.1.clone()).unwrap_or_default();
    let label = |id: &str| json!({ "id": id, "name": name_of(id) });
    let mut games: Vec<Value> = totals.iter().filter(|p| p.0 != "desktop" && p.1 >= 2f64.min(duration * 0.1)).map(|p| label(&p.0)).collect();
    let ranked = ranked_desc(&totals);
    let dominant = ranked.first().cloned();
    let edited = video_game_labels(capture, duration);
    if !edited.is_empty() {
        games = edited.clone();
        result.insert("kind".into(), json!(if edited.len() == 1 { "game" } else { "mixed" }));
        if edited.len() == 1 {
            result.insert("id".into(), edited[0].get("id").cloned().unwrap_or(Value::Null));
        }
        let name = if edited.len() == 1 {
            read_text(edited[0].get("name"))
        } else {
            format!("Mixed: {}", edited.iter().map(|g| read_text(g.get("name"))).collect::<Vec<_>>().join(" · "))
        };
        result.insert("name".into(), json!(name));
    } else if end_kind == "game" && end_at >= duration - END_SLACK && games.iter().any(|g| g.get("id").and_then(Value::as_str) == Some(end_key.as_str())) {
        // the game focused last before the clip was saved is what was clipped, however much else the clip holds
        result.insert("kind".into(), json!("game"));
        result.insert("id".into(), json!(end_key));
        result.insert("name".into(), json!(name_of(&end_key)));
    } else if let Some(d) = dominant.as_ref().filter(|d| !totals.is_empty() && d.1 >= duration * (0.7 - 1e-9)) {
        result.insert("kind".into(), json!(if d.0 == "desktop" { "desktop" } else { "game" }));
        result.insert("id".into(), json!(d.0));
        result.insert("name".into(), json!(name_of(&d.0)));
    } else if totals.iter().map(|p| p.1).sum::<f64>() >= duration * (0.7 - 1e-9) && totals.len() > 1 {
        result.insert("kind".into(), json!("mixed"));
        result.insert("name".into(), json!(format!("Mixed: {}", ranked.iter().map(|p| name_of(&p.0)).collect::<Vec<_>>().join(" · "))));
        // the mix lists the same games that contributed to its classification
        games = ranked.iter().filter(|p| p.0 != "desktop").map(|p| label(&p.0)).collect();
    }
    let kind = read_text(result.get("kind"));
    // the one game a clip without a main game holds is the game it goes by (name, folder, section) only when that game fills at least as much of it as the desktop does, so seconds of a game passing by do not take over a desktop clip
    if kind == "unknown" && games.len() == 1 {
        let gid = read_text(games[0].get("id"));
        let game_total = totals.iter().find(|p| p.0 == gid).map(|p| p.1).unwrap_or(0.0);
        let desktop = totals.iter().find(|p| p.0 == "desktop").map(|p| p.1).unwrap_or(0.0);
        if game_total >= desktop {
            result.insert("partial".into(), games[0].clone());
        }
    }
    // a clip without a game says why, by the reason that covers most of it; time nothing was recorded for is time replaykit was not watching
    if kind == "unknown" {
        let gap = duration - covered;
        if gap > 0.5 {
            bump(&mut unknown, "no-evidence|", gap);
        }
        if let Some(top) = ranked_desc(&unknown).first() {
            let mut parts = top.0.splitn(2, '|');
            result.insert("why".into(), json!(parts.next().unwrap_or("")));
            if let Some(app) = parts.next().filter(|a| !a.is_empty()) {
                result.insert("app".into(), json!(app));
            }
        }
    }
    result.insert("games".into(), Value::Array(games));
    result.insert("manual".into(), json!(capture.and_then(|c| c.get("manual")).and_then(Value::as_bool) == Some(true)));
    result
}

pub fn game_name(capture: Option<&Map<String, Value>>) -> String {
    let summary = describe(capture);
    if read_text(summary.get("kind")) == "game" {
        return read_text(summary.get("name"));
    }
    summary.get("partial").map(|p| read_text(p.get("name"))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_history_lock() -> std::sync::MutexGuard<'static, ()> {
        static L: OnceLock<Mutex<()>> = OnceLock::new();
        L.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn observe_and_between_merge_contiguous_and_split_changes() {
        let _guard = test_history_lock();
        observe(10_000, "sess-a", "game", "100", "Halo", "", "");
        observe(11_000, "sess-a", "game", "100", "Halo", "", "");
        observe(12_000, "sess-a", "desktop", "", "", "", "");
        // out of order sample older than last.until - 1500 is ignored
        observe(10_500, "sess-a", "unknown", "", "", "no-visible-capture", "");

        let cap = between(10_000, 13_000);
        assert_eq!(cap["duration"].as_f64(), Some(3.0));
        let intervals = cap["intervals"].as_array().unwrap();
        assert_eq!(intervals.len(), 2);
        assert_eq!(intervals[0]["kind"].as_str(), Some("game"));
        assert_eq!(intervals[0]["s"].as_f64(), Some(0.0));
        assert_eq!(intervals[0]["e"].as_f64(), Some(2.0));
        assert_eq!(intervals[1]["kind"].as_str(), Some("desktop"));
        assert_eq!(intervals[1]["s"].as_f64(), Some(2.0));
        assert_eq!(intervals[1]["e"].as_f64(), Some(3.0));

        // switching session clears previous history
        observe(20_000, "sess-b", "game", "200", "Valorant", "", "");
        let old = between(10_000, 13_000);
        assert!(old["intervals"].as_array().unwrap().is_empty());
    }

    #[test]
    fn pieces_maps_disk_buffer_segments_and_skips_mismatched_wall_time() {
        let _guard = test_history_lock();
        observe(50_000, "sess-pieces", "game", "100", "Halo", "", "");
        observe(51_000, "sess-pieces", "game", "100", "Halo", "", "");
        observe(52_000, "sess-pieces", "game", "100", "Halo", "", "");
        observe(53_000, "sess-pieces", "game", "200", "Minecraft", "", "");
        observe(54_000, "sess-pieces", "game", "200", "Minecraft", "", "");
        observe(55_000, "sess-pieces", "game", "200", "Minecraft", "", "");

        let bounds = vec![
            json!({ "path": "a.mp4", "s": 50_000, "e": 53_000 }),
            json!({ "path": "b.mp4", "s": 53_000, "e": 56_000 }),
        ];
        let cap = pieces(&bounds, &[3.0, 3.0], 5.0);
        assert_eq!(cap["duration"].as_f64(), Some(5.0));
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("game"));
        assert_eq!(summary["id"].as_str(), Some("200"));
        assert_eq!(summary["name"].as_str(), Some("Minecraft"));
    }

    #[test]
    fn describe_classifies_end_slack_dominant_mixed_partial_and_unknown_reasons() {
        // last focused game within END_SLACK wins even if earlier portion was desktop
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 20.0, "desktop", "", "", "", "");
        add(&mut rows, 20.0, 25.0, "game", "730", "CS2", "", "");
        let cap = pack(30.0, rows, false);
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("game"));
        assert_eq!(summary["id"].as_str(), Some("730"));
        assert_eq!(game_name(Some(&cap)), "CS2");

        // dominant desktop (>= 70%)
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 25.0, "desktop", "", "", "", "");
        let cap = pack(30.0, rows, false);
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("desktop"));
        assert_eq!(summary["name"].as_str(), Some("Desktop"));
        assert_eq!(main_game_id(Some(&summary)), None);

        // mixed across two games when neither is dominant and last game ended before END_SLACK
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 12.0, "game", "1", "Alpha", "", "");
        add(&mut rows, 12.0, 24.0, "game", "2", "Beta", "", "");
        let cap = pack(40.0, rows, false);
        let summary = describe(Some(&cap));
        // 24/40 = 60% < 70%, so unassigned with two games
        assert_eq!(summary["kind"].as_str(), Some("unknown"));
        assert_eq!(summary["why"].as_str(), Some("no-evidence"));

        // 15s + 15s = 30s out of 40s (75% >= 70%) with neither >= 70%, last game ends at 30 < 40-10? wait 30 == 30 hits END_SLACK, so make duration 41
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 15.0, "game", "1", "Alpha", "", "");
        add(&mut rows, 15.0, 30.0, "game", "2", "Beta", "", "");
        let cap = pack(41.0, rows, false);
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("mixed"));
        assert_eq!(summary["name"].as_str(), Some("Mixed: Alpha · Beta"));

        // partial game when unassigned, single game >= desktop
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 10.0, "game", "99", "Hades", "", "");
        add(&mut rows, 10.0, 15.0, "desktop", "", "", "", "");
        let cap = pack(30.0, rows, false);
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("unknown"));
        assert_eq!(main_game_id(Some(&summary)).as_deref(), Some("99"));
        assert_eq!(game_name(Some(&cap)), "Hades");

        // unknown reason not-recognised strips folder from app path
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 10.0, "unknown", "", "", "not-recognised", r"C:\Apps\SecretGame.exe");
        let cap = pack(10.0, rows, false);
        let summary = describe(Some(&cap));
        assert_eq!(summary["kind"].as_str(), Some("unknown"));
        assert_eq!(summary["why"].as_str(), Some("not-recognised"));
        assert_eq!(summary["app"].as_str(), Some("SecretGame.exe"));
    }

    #[test]
    fn cut_scales_intervals_and_preserves_video_games_and_original() {
        let mut rows = Vec::new();
        add(&mut rows, 0.0, 10.0, "game", "1", "Alpha", "", "");
        add(&mut rows, 10.0, 20.0, "game", "2", "Beta", "", "");
        let mut cap = pack(20.0, rows.clone(), true);
        let mut vg = Vec::new();
        add(&mut vg, 0.0, 10.0, "game", "1", "Alpha", "", "");
        add(&mut vg, 10.0, 20.0, "game", "2", "Beta", "", "");
        set_video_games(&mut cap, vg, true);
        let mut orig = pack(20.0, rows, false);
        orig.insert("gameIcon".into(), json!({ "id": "1", "version": "0123456789abcdef" }));
        cap.insert("original".into(), Value::Object(orig));

        let sliced = cut(Some(&cap), 5.0, 15.0, 2.0);
        assert_eq!(sliced["duration"].as_f64(), Some(5.0));
        assert_eq!(sliced["manual"].as_bool(), Some(true));
        assert!(has_video_games(Some(&sliced)));
        let summary = describe(Some(&sliced));
        assert_eq!(summary["kind"].as_str(), Some("mixed"));
        assert_eq!(summary["name"].as_str(), Some("Mixed: Alpha · Beta"));
        assert!(sliced["original"]["gameIcon"].is_object());
    }

    #[test]
    fn covered_duration_merges_overlapping_spans() {
        assert!((covered_duration(&[(0.0, 5.0), (3.0, 8.0), (10.0, 12.0)]) - 10.0).abs() < 1e-9);
    }
}
