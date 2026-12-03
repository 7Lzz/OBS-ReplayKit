// HTTP response writers, HTML template injection pipeline, ranged video/audio streaming, and thumbnails
use crate::config;
use crate::fonts;
use crate::http::request::HttpRequest;
use crate::locales;
use crate::log;
use crate::state::{constants, state};
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub fn wants_keep_alive(req: &HttpRequest) -> bool {
    if state().is_shutdown() || crate::http::server::has_queued_work() {
        return false;
    }
    !req.header("connection")
        .is_some_and(|v| v.to_ascii_lowercase().contains("close"))
}

pub fn no_store_headers_ka(keep_alive: bool, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut map: Vec<(String, String)> = vec![
        ("Cache-Control".into(), "no-store".into()),
        ("X-Frame-Options".into(), "DENY".into()),
        ("Cross-Origin-Resource-Policy".into(), "same-origin".into()),
        ("X-Content-Type-Options".into(), "nosniff".into()),
        (
            "Connection".into(),
            if keep_alive { "keep-alive" } else { "close" }.into(),
        ),
    ];
    if keep_alive {
        map.push(("Keep-Alive".into(), "timeout=2, max=32".into()));
    }
    for &(k, v) in extra {
        if let Some(slot) = map.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            slot.1 = v.to_string();
        } else {
            map.push((k.to_string(), v.to_string()));
        }
    }
    map
}

pub fn no_store_headers(extra: &[(&str, &str)]) -> Vec<(String, String)> {
    no_store_headers_ka(false, extra)
}

pub fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

pub fn format_head(status: u16, reason: &str, headers: &[(String, String)], body_len: u64) -> Vec<u8> {
    let mut s = format!("HTTP/1.1 {status} {reason}\r\n");
    let mut has_cl = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("Content-Length") {
            has_cl = true;
        }
        s.push_str(k);
        s.push_str(": ");
        s.push_str(v);
        s.push_str("\r\n");
    }
    if !has_cl {
        s.push_str(&format!("Content-Length: {body_len}\r\n"));
    }
    s.push_str("\r\n");
    s.into_bytes()
}

pub fn send_bytes<W: Write>(stream: &mut W, status: u16, reason: &str, headers: &[(String, String)], body: &[u8]) {
    let head = format_head(status, reason, headers, body.len() as u64);
    let _ = stream.write_all(&head);
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

pub fn send_file<W: Write>(stream: &mut W, status: u16, reason: &str, headers: &[(String, String)], path: &Path) -> io::Result<()> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let head = format_head(status, reason, headers, len);
    stream.write_all(&head)?;
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        stream.write_all(&buf[..n])?;
    }
    stream.flush()
}

pub fn send_text<W: Write>(stream: &mut W, status: u16, reason: &str, text: &str, content_type: &str) {
    let h = no_store_headers(&[("Content-Type", content_type)]);
    send_bytes(stream, status, reason, &h, text.as_bytes());
}

pub fn send_text_ka<W: Write>(
    stream: &mut W,
    req: &HttpRequest,
    status: u16,
    reason: &str,
    text: &str,
    content_type: &str,
) -> bool {
    let ka = wants_keep_alive(req);
    let h = no_store_headers_ka(ka, &[("Content-Type", content_type)]);
    send_bytes(stream, status, reason, &h, text.as_bytes());
    ka
}

pub fn send_plain<W: Write>(stream: &mut W, status: u16, text: &str) {
    send_text(stream, status, status_text(status), text, "text/plain; charset=utf-8");
}

pub fn send_json<W: Write>(stream: &mut W, status: u16, data: &Value) {
    let json = serde_json::to_string(data).unwrap_or_else(|_| "null".into());
    send_text(stream, status, status_text(status), &json, "application/json; charset=utf-8");
}

pub fn send_json_ka<W: Write>(stream: &mut W, req: &HttpRequest, status: u16, data: &Value) -> bool {
    let json = serde_json::to_string(data).unwrap_or_else(|_| "null".into());
    send_text_ka(
        stream,
        req,
        status,
        status_text(status),
        &json,
        "application/json; charset=utf-8",
    )
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack.to_ascii_lowercase().find(&needle.to_ascii_lowercase())
}

fn head_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<head(\s[^>]*)?>").unwrap())
}

fn partial_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<!--#include ([a-z][a-z0-9-]{0,40})-->").unwrap())
}

fn js_include_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^[ \t]*//#include ([a-z][a-z0-9-]{0,40})[ \t]*\r?$").unwrap())
}

fn glyph_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{glyph(-quoted)?:((?:[a-z0-9-]+/)?[a-z0-9-]+)\}\}").unwrap())
}

fn limit_attr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-limit="([A-Za-z0-9_]+)""#).unwrap())
}

fn range_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^bytes=(\d*)-(\d*)$").unwrap())
}

// the error reporter of the page (_page-errors.html), then the language of OBS, its messages and the runtime that renders them (_i18n.html), first thing in <head> so every bound text the parser adds renders as it arrives
fn inject_locale(html: String) -> String {
    let Some(m) = head_open_re().find(&html) else {
        return html;
    };
    let code = locales::current();
    let code_json = serde_json::to_string(&code).unwrap_or_else(|_| "\"en-US\"".into());
    let inline = locales::inline_catalog(&code);
    let insert = format!(
        "<script>window.RK_LANG={code_json};window.RK_MESSAGES={inline};</script><!--#include page-errors--><!--#include i18n-->"
    );
    let mut out = String::with_capacity(html.len() + insert.len());
    out.push_str(&html[..m.end()]);
    out.push_str(&insert);
    out.push_str(&html[m.end()..]);
    out
}

// splice shared dock fragments in: every "<!--#include NAME-->" becomes the contents of obs-custom-dock/_NAME.html. loops up to 4 passes so partials may include sub-partials, running before theme/icon injection so nested data-i / RK_ICONS references still get picked up.
fn inject_partials(mut html: String) -> String {
    if !html.contains("<!--#include ") {
        return html;
    }
    let roots = [config::get_dock_dir(), config::get_default_dock_dir()];
    for _ in 0..4 {
        if !html.contains("<!--#include ") {
            break;
        }
        let next = partial_re()
            .replace_all(&html, |caps: &regex::Captures| {
                let name = &caps[1];
                let fname = format!("_{name}.html");
                for root in &roots {
                    let candidate = root.join(&fname);
                    if candidate.is_file()
                        && let Ok(text) = std::fs::read_to_string(&candidate)
                    {
                        return text;
                    }
                }
                // unknown partial -> drop the placeholder rather than ship a literal comment
                String::new()
            })
            .into_owned();
        if next == html {
            break;
        }
        html = next;
    }
    html
}

pub fn expand_glyphs(markup: &str) -> Result<String, String> {
    let mut cache: HashMap<String, String> = HashMap::new();
    let mut err: Option<String> = None;
    let icons_dir = constants::app_icons_dir();
    let replaced = glyph_re().replace_all(markup, |caps: &regex::Captures| {
        let quoted = caps.get(1).is_some();
        let name = &caps[2];
        let body = if let Some(b) = cache.get(name) {
            b.clone()
        } else {
            // a bare name is one of the glyph folder; folder/name is any icon of the set, so a page can inline the one shared icon instead of a copy of its own
            let path = if name.contains('/') {
                icons_dir.join(format!("{}.svg", name.replace('/', "\\")))
            } else {
                icons_dir.join("glyph").join(format!("{name}.svg"))
            };
            match std::fs::read_to_string(&path) {
                Ok(svg) => {
                    if let (Some(start), Some(end)) = (svg.find('>'), svg.rfind("</svg>"))
                        && start < end
                    {
                        let inner = svg[start + 1..end].to_string();
                        cache.insert(name.to_string(), inner.clone());
                        inner
                    } else {
                        err = Some(format!("Invalid SVG glyph: {name}"));
                        String::new()
                    }
                }
                Err(e) => {
                    err = Some(format!("Missing SVG glyph {name}: {e}"));
                    String::new()
                }
            }
        };
        if quoted {
            body.replace('"', "\\\"")
        } else {
            body
        }
    });
    if let Some(e) = err {
        Err(e)
    } else {
        Ok(replaced.into_owned())
    }
}

fn inject_before_head_close(html: String, tag: &str) -> String {
    if tag.is_empty() {
        return html;
    }
    let Some(idx) = find_ci(&html, "</head>") else {
        return html;
    };
    let mut out = String::with_capacity(html.len() + tag.len());
    out.push_str(&html[..idx]);
    out.push_str(tag);
    out.push_str(&html[idx..]);
    out
}

// splice the active theme's :root override in right before </head> so every dock page loads themed. no-op on the default theme and if the markup has no </head>.
fn inject_theme_style(html: String) -> String {
    let tag = crate::hooks::dock_theme_style_tag();
    inject_before_head_close(html, &tag)
}

// the shipped fonts and the font of the interface before </head>, after the :root of the page so its own --font and --font_family give way; a settings file that cannot be read still gets the faces, so a page naming a shipped font draws it
fn inject_font_style(html: String) -> String {
    if find_ci(&html, "</head>").is_none() {
        return html;
    }
    let mut rules = fonts::face_rules();
    match fonts::interface_rules(crate::hooks::ui_font_setting().as_deref().unwrap_or("")) {
        Ok(ir) => rules.push_str(&ir),
        Err(e) => log::write(&format!("HttpResponse.InjectFontStyle: {e}")),
    }
    let tag = format!("<style id=\"rk-font\">{rules}</style>");
    inject_before_head_close(html, &tag)
}

struct IconCache {
    stamp: String,
    tag: String,
}

fn icon_cache() -> &'static Mutex<IconCache> {
    static CACHE: OnceLock<Mutex<IconCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(IconCache {
            stamp: String::new(),
            tag: String::new(),
        })
    })
}

fn collect_svgs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_svgs(&p, out);
        } else if p.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("svg")) {
            out.push(p);
        }
    }
}

// splice the dock icon set in as window.RK_ICONS before </head> -- icons live as .svg files in subfolders of icons/ (player/, action/, nav/, ...) and the pages pull their inner markup from this map keyed by "<folder>/<name>"; rebuilt only when a file mtime changes; icons/user/ holds .ico only
fn dock_icon_tag() -> String {
    let dir = constants::app_icons_dir();
    if !dir.is_dir() {
        return String::new();
    }
    let mut files = Vec::new();
    collect_svgs(&dir, &mut files);
    if files.is_empty() {
        return String::new();
    }
    files.sort_by_key(|a| a.to_string_lossy().to_ascii_lowercase());
    let mut stamp = files.len().to_string();
    for f in &files {
        let ticks = std::fs::metadata(f)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        stamp.push('|');
        stamp.push_str(&f.to_string_lossy());
        stamp.push(':');
        stamp.push_str(&ticks.to_string());
    }
    let mut cache = icon_cache().lock().unwrap();
    if cache.stamp == stamp && !cache.tag.is_empty() {
        return cache.tag.clone();
    }
    let mut map = Map::new();
    let dir_str = dir.to_string_lossy().to_string();
    for f in &files {
        let f_str = f.to_string_lossy();
        let rel = f_str
            .strip_prefix(&dir_str)
            .unwrap_or(&f_str)
            .trim_start_matches(['\\', '/'])
            .replace('\\', "/");
        let key = rel
            .strip_suffix(".svg")
            .or_else(|| rel.strip_suffix(".SVG"))
            .unwrap_or(&rel);
        // css-only masks, served by /icons/, no js consumer
        if key.starts_with("ui/") || key.starts_with("glyph/") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(f) {
            map.insert(key.to_string(), Value::String(text.trim().to_string()));
        }
    }
    // escape < > so nothing in an svg can break out of the <script> block or be read as a tag
    let json = Value::Object(map)
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    let tag = format!("<script>window.RK_ICONS={json};</script>");
    cache.stamp = stamp;
    cache.tag = tag.clone();
    tag
}

fn inject_dock_icons(html: String) -> String {
    // only pages that read the map or carry a data-i placeholder, which skips update_prompt and sign-in-loader
    if !html.contains("RK_ICONS") && !html.contains("data-i=") {
        return html;
    }
    let tag = dock_icon_tag();
    inject_before_head_close(html, &tag)
}

// the defaults of the settings schema, for pages that show a reset to default, so no page keeps a copy of its own; only pages that read the map get it
fn inject_setting_defaults(html: String) -> String {
    if !html.contains("RK_SETTING_DEFAULTS") {
        return html;
    }
    // escape < > so nothing in a value can break out of the <script> block
    let json = crate::hooks::default_settings_json()
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    inject_before_head_close(html, &format!("<script>window.RK_SETTING_DEFAULTS={json};</script>"))
}

fn limit_text(v: &Value) -> String {
    if let Some(n) = v.as_f64() {
        format!("{n}")
    } else {
        v.to_string()
    }
}

// the ranges of the settings schema: the map for pages that clamp with it, and the min and max of the setting on every input that names one with data-limit; a name the schema has no range for fails the page instead of leaving the input unbounded
fn inject_setting_limits(html: String) -> Result<String, String> {
    let named = html.contains("RK_SETTING_LIMITS");
    let marked = html.contains("data-limit=\"");
    if !named && !marked {
        return Ok(html);
    }
    let limits = crate::hooks::setting_limits_json();
    let mut out = html;
    if marked {
        let mut missing: Option<String> = None;
        out = limit_attr_re()
            .replace_all(&out, |caps: &regex::Captures| {
                let key = &caps[1];
                if let Some(range) = limits.get(key).and_then(Value::as_object)
                    && let (Some(min), Some(max)) = (range.get("min"), range.get("max"))
                {
                    return format!("{} min=\"{}\" max=\"{}\"", &caps[0], limit_text(min), limit_text(max));
                }
                missing = Some(format!("No setting limits for {key}."));
                caps[0].to_string()
            })
            .into_owned();
        if let Some(err) = missing {
            return Err(err);
        }
    }
    if named {
        out = inject_before_head_close(out, &format!("<script>window.RK_SETTING_LIMITS={limits};</script>"));
    }
    Ok(out)
}

// the limits of the clip editor, for pages that clamp with them; at the top of the head, since the editor partials read it while their scripts load
fn inject_editor_limits(html: String) -> String {
    if !html.contains("RK_EDITOR_LIMITS") {
        return html;
    }
    let Some(idx) = find_ci(&html, "<head>") else {
        return html;
    };
    let tag = format!("<script>window.RK_EDITOR_LIMITS={};</script>", crate::hooks::editor_limits_json());
    let mut out = String::with_capacity(html.len() + tag.len());
    out.push_str(&html[..idx + 6]);
    out.push_str(&tag);
    out.push_str(&html[idx + 6..]);
    out
}

// the fonts a picker offers, for pages that name the list, so no page keeps a copy of its own
fn inject_font_list(html: String) -> String {
    if !html.contains("RK_FONTS") {
        return html;
    }
    let json = serde_json::to_string(fonts::FAMILIES).unwrap_or_else(|_| "[]".into());
    inject_before_head_close(html, &format!("<script>window.RK_FONTS={json};</script>"))
}

// the languages a picker offers, for pages that name the list
fn inject_language_list(html: String) -> String {
    if !html.contains("RK_LANGUAGES") {
        return html;
    }
    let json = locales::to_json()
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    inject_before_head_close(html, &format!("<script>window.RK_LANGUAGES={json};</script>"))
}

// every page keeps Tab from walking the focus through its controls, which only lit up whatever it landed on in an app driven by the pointer and keybinds; the key still reaches the page, so a keybind field can record it, and the guard keeps a page that takes in the scripts of another (the editor) to one listener
const NO_TAB_TAG: &str = r#"<script>(function(){if(window.__rkNoTab)return;window.__rkNoTab=true;window.addEventListener("keydown",function(e){if(e.key==="Tab")e.preventDefault();},true);})();</script>"#;

fn inject_no_tab(html: String) -> String {
    inject_before_head_close(html, NO_TAB_TAG)
}

fn dock_script_path() -> Option<PathBuf> {
    for root in [config::get_dock_dir(), config::get_default_dock_dir()] {
        let p = root.join("clip-app.js");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn expand_js_includes(js: String) -> String {
    if !js.contains("//#include ") {
        return js;
    }
    let roots = [config::get_dock_dir(), config::get_default_dock_dir()];
    js_include_re()
        .replace_all(&js, |caps: &regex::Captures| {
            let name = &caps[1];
            let fname = format!("_{name}.js");
            for root in &roots {
                let candidate = root.join(&fname);
                if candidate.is_file()
                    && let Ok(text) = std::fs::read_to_string(&candidate)
                {
                    return text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string();
                }
            }
            String::new()
        })
        .into_owned()
}

fn dock_script_bytes() -> Result<Vec<u8>, String> {
    let path = dock_script_path()
        .ok_or_else(|| locales::message("helper.clipBrowserScriptWasNotFound", &[]))?;
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let spliced = expand_js_includes(clean.to_string());
    let expanded = expand_glyphs(&spliced)?;
    Ok(expanded.into_bytes())
}

// fragment: a page the clips page splices into itself (the editor) runs on the messages and error reporter that page already has, and its loader refuses any script tag with a src
pub fn serve_html<W: Write>(stream: &mut W, filename: &str, same_origin_frame: bool, fragment: bool) {
    let mut candidates = vec![
        config::get_dock_dir().join(filename),
        config::get_default_dock_dir().join(filename),
    ];
    if let Some(sd) = config::get_script_dir() {
        candidates.push(PathBuf::from(sd).join(filename));
    }
    for f in candidates {
        if !f.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&f) else {
            continue;
        };
        let mut source = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw).to_string();
        if !fragment {
            source = inject_locale(source);
        }
        let html = inject_partials(source);
        let html = match expand_glyphs(&html) {
            Ok(h) => h,
            Err(e) => {
                log::write(&format!("serve_html({filename}) glyphs: {e}"));
                continue;
            }
        };
        let html = inject_theme_style(html);
        let html = inject_font_style(html);
        let html = inject_dock_icons(html);
        let html = inject_setting_defaults(html);
        let html = match inject_setting_limits(html) {
            Ok(h) => h,
            Err(e) => {
                send_plain(stream, 500, &e);
                return;
            }
        };
        let html = inject_editor_limits(html);
        let html = inject_font_list(html);
        let html = inject_language_list(html);
        let mut html = inject_no_tab(html);
        if html.contains("__RK_CLIP_APP_VERSION__")
            && let Ok(bytes) = dock_script_bytes()
        {
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            let digest = hasher.finalize();
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            html = html.replace("__RK_CLIP_APP_VERSION__", &hex);
        }
        let mut h = no_store_headers(&[("Content-Type", "text/html; charset=utf-8")]);
        // only the pages the OBS window frames inside its own shell page get this, and it still refuses every other origin; everything else keeps DENY
        if same_origin_frame
            && let Some(slot) = h.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("X-Frame-Options"))
        {
            slot.1 = "SAMEORIGIN".into();
        }
        send_bytes(stream, 200, "OK", &h, html.as_bytes());
        return;
    }
    send_plain(stream, 404, &format!("{filename} not found"));
}

pub fn serve_dock_script<W: Write>(stream: &mut W) {
    match dock_script_bytes() {
        Ok(bytes) => {
            let h = no_store_headers(&[
                ("Content-Type", "application/javascript; charset=utf-8"),
                ("Cache-Control", "private, max-age=31536000, immutable"),
            ]);
            send_bytes(stream, 200, "OK", &h, &bytes);
        }
        Err(_) => send_plain(stream, 404, "Script not found"),
    }
}

// scrubbing fires a burst of overlapping range requests that each abort the last, so a slot usually frees within milliseconds and a short wait clears almost all of them; the check and the claim happen under one lock so a burst can never pass the cap together
fn try_take_preview_slot() -> Result<usize, (u64, usize)> {
    let mut waited = 0u64;
    loop {
        {
            let _g = state().preview_lock.lock().unwrap_or_else(|e| e.into_inner());
            let active = state().active_previews.load(Ordering::Relaxed);
            if active < constants::MAX_PREVIEW_STREAM {
                let next = active + 1;
                state().active_previews.store(next, Ordering::Relaxed);
                return Ok(next);
            }
            if waited >= 300 {
                return Err((waited, active));
            }
        }
        std::thread::sleep(Duration::from_millis(15));
        waited += 15;
    }
}

struct PreviewSlotGuard;

impl Drop for PreviewSlotGuard {
    fn drop(&mut self) {
        let _g = state().preview_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cur = state().active_previews.load(Ordering::Relaxed);
        state().active_previews.store(cur.saturating_sub(1), Ordering::Relaxed);
    }
}

// serves one range chunk of a clip and reports whether the connection is worth keeping open -- playback at high speed multipliers needs a new chunk far more often than realtime, and a fresh TCP handshake per chunk couldn't keep up and showed up as buffering; returning true lets handle_connection reuse the socket for the next range request.
pub fn serve_preview<W: Write>(stream: &mut W, req: &HttpRequest, raw_name: &str) -> bool {
    let selected = crate::hooks::resolve_editor_source(raw_name);
    serve_preview_path(stream, req, selected)
}

pub fn serve_preview_path<W: Write>(
    stream: &mut W,
    req: &HttpRequest,
    selected: Option<(String, PathBuf)>,
) -> bool {
    // req_id lets start/end/error log lines for the same call be matched up
    let req_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let sw = Instant::now();
    let Some((name, full)) = selected else {
        log::write(&format!("Serve-Preview[{req_id}] BAD-FILENAME"));
        send_plain(stream, 400, "Bad filename");
        return false;
    };
    let Ok(meta) = std::fs::metadata(&full) else {
        log::write(&format!("Serve-Preview[{req_id}] NOT-FOUND name={name}"));
        send_plain(stream, 404, "Clip not found");
        return false;
    };
    let file_size = meta.len();
    if file_size == 0 {
        send_plain(stream, 416, "");
        return false;
    }
    let mut start = 0u64;
    let mut end = file_size - 1;
    let range = req.header("range").unwrap_or("");
    if !range.is_empty()
        && let Some(caps) = range_re().captures(range)
    {
        let lo = &caps[1];
        let hi = &caps[2];
        let parsed = if lo.is_empty() {
            match hi.parse::<u64>() {
                Ok(suffix) if suffix > 0 => {
                    start = file_size.saturating_sub(suffix);
                    true
                }
                _ => false,
            }
        } else {
            match lo.parse::<u64>() {
                Ok(s) => {
                    start = s;
                    if hi.is_empty() {
                        true
                    } else if let Ok(e) = hi.parse::<u64>() {
                        end = e;
                        true
                    } else {
                        false
                    }
                }
                Err(_) => false,
            }
        };
        if !parsed {
            send_plain(stream, 416, "");
            return false;
        }
    }
    if start >= file_size || end < start {
        send_plain(stream, 416, "");
        return false;
    }
    end = end.min(file_size - 1).min(start + constants::PREVIEW_CHUNK - 1);
    let length = end - start + 1;
    // honor an explicit client close request even on a successful chunk -- no point offering keep-alive to a socket the caller already said it was done with
    let client_wants_close = req
        .header("connection")
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("close");

    let active = match try_take_preview_slot() {
        Ok(a) => a,
        Err((waited, a)) => {
            log::write(&format!(
                "Serve-Preview[{req_id}] BUSY name={name} active={a} cap={} waitedMs={waited}",
                constants::MAX_PREVIEW_STREAM
            ));
            send_plain(stream, 503, "Preview busy");
            return false;
        }
    };
    let _slot_guard = PreviewSlotGuard;
    log::write(&format!(
        "Serve-Preview[{req_id}] START name={name} range={range} start={start} end={end} length={length} keepAliveReq={} active={active}",
        !client_wants_close
    ));

    let ext = Path::new(&name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    let ctype = constants::content_type_for_ext(&ext);
    let crange = format!("bytes {start}-{end}/{file_size}");
    let h = no_store_headers(&[
        ("Content-Type", ctype),
        ("Accept-Ranges", "bytes"),
        ("Content-Range", &crange),
        ("Connection", if client_wants_close { "close" } else { "keep-alive" }),
    ]);

    // open and seek before writing 206 headers so a concurrent delete returns 404 instead of a truncated stream
    let mut f = match File::open(&full) {
        Ok(f) => f,
        Err(_) => {
            drop(_slot_guard);
            send_plain(stream, 404, "Clip not found");
            return false;
        }
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        drop(_slot_guard);
        send_plain(stream, 416, "");
        return false;
    }

    let mut sent_fully = false;
    let res = (|| -> io::Result<()> {
        let head = format_head(206, "Partial Content", &h, length);
        stream.write_all(&head)?;
        let mut buf = [0u8; 65536];
        let mut remaining = length;
        while remaining > 0 {
            let chunk = (buf.len() as u64).min(remaining) as usize;
            let n = f.read(&mut buf[..chunk])?;
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
        sent_fully = remaining == 0;
        stream.flush()
    })();

    drop(_slot_guard);
    if let Err(e) = res {
        log::write(&format!(
            "Serve-Preview[{req_id}] EXCEPTION after {}ms name={name}: {e}",
            sw.elapsed().as_millis()
        ));
        return false;
    }
    log::write(&format!(
        "Serve-Preview[{req_id}] DONE name={name} sentFully={sent_fully} elapsedMs={} keepAliveResp={}",
        sw.elapsed().as_millis(),
        sent_fully && !client_wants_close
    ));
    // a short read already broke the promised Content-Length, so the stream is out of sync for whatever request would come next on this connection -- close instead of pretending it's reusable
    sent_fully && !client_wants_close
}

// a small file this helper made, with byte ranges so an audio or video element can seek and loop it; None is a file that is not there
pub fn serve_ranged_file<W: Write>(
    stream: &mut W,
    req: &HttpRequest,
    path: Option<&Path>,
    content_type: &str,
) -> bool {
    let Some(path) = path else {
        send_plain(stream, 404, "File not found");
        return false;
    };
    let Ok(meta) = std::fs::metadata(path) else {
        send_plain(stream, 404, "File not found");
        return false;
    };
    let size = meta.len();
    if size == 0 {
        send_plain(stream, 416, "");
        return false;
    }
    let mut start = 0u64;
    let mut end = size - 1;
    let mut partial = false;
    if let Some(range) = req.header("range")
        && let Some(caps) = range_re().captures(range)
    {
        let lo = &caps[1];
        let hi = &caps[2];
        if !lo.is_empty() || !hi.is_empty() {
            partial = true;
            let parsed = if lo.is_empty() {
                match hi.parse::<u64>() {
                    Ok(suffix) if suffix > 0 => {
                        start = size.saturating_sub(suffix);
                        true
                    }
                    _ => false,
                }
            } else {
                match lo.parse::<u64>() {
                    Ok(s) => {
                        start = s;
                        if hi.is_empty() {
                            true
                        } else if let Ok(e) = hi.parse::<u64>() {
                            end = e;
                            true
                        } else {
                            false
                        }
                    }
                    Err(_) => false,
                }
            };
            if !parsed {
                send_plain(stream, 416, "");
                return false;
            }
        }
    }
    if start >= size || end < start {
        send_plain(stream, 416, "");
        return false;
    }
    end = end.min(size - 1);
    let length = end - start + 1;
    let crange = format!("bytes {start}-{end}/{size}");
    let mut extra = vec![
        ("Content-Type", content_type),
        ("Accept-Ranges", "bytes"),
        ("Connection", "close"),
    ];
    if partial {
        extra.push(("Content-Range", &crange));
    }
    let headers = no_store_headers(&extra);
    let (status, reason) = if partial {
        (206, "Partial Content")
    } else {
        (200, "OK")
    };
    let Ok(mut f) = File::open(path) else {
        send_plain(stream, 404, "File not found");
        return false;
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        send_plain(stream, 416, "");
        return false;
    }
    let head = format_head(status, reason, &headers, length);
    if stream.write_all(&head).is_err() {
        return false;
    }
    let mut buf = [0u8; 65536];
    let mut remaining = length;
    while remaining > 0 {
        let chunk = (buf.len() as u64).min(remaining) as usize;
        let Ok(n) = f.read(&mut buf[..chunk]) else { break; };
        if n == 0 {
            break;
        }
        if stream.write_all(&buf[..n]).is_err() {
            break;
        }
        remaining -= n as u64;
    }
    let _ = stream.flush();
    false
}

// any audio file the cache made, an imported one included; None is a file that is not there
pub fn serve_audio_file<W: Write>(stream: &mut W, req: &HttpRequest, path: Option<&Path>) -> bool {
    serve_ranged_file(stream, req, path, "audio/mp4")
}

// one cut-out audio track for the editor, with byte ranges so the audio element can seek; the files are small and made by this helper
pub fn serve_audio_track<W: Write>(stream: &mut W, req: &HttpRequest, key: &str, index: &str) -> bool {
    let p = crate::hooks::audio_track_path(key, index);
    serve_audio_file(stream, req, p.as_deref())
}

pub fn serve_thumbnail<W: Write>(stream: &mut W, raw_name: &str) {
    let Some((name, full)) = crate::hooks::resolve_editor_source(raw_name) else {
        let h = no_store_headers(&[("Content-Type", "image/svg+xml")]);
        send_bytes(stream, 200, "OK", &h, &crate::hooks::placeholder_thumbnail_bytes());
        return;
    };
    let Ok(meta) = std::fs::metadata(&full) else {
        let h = no_store_headers(&[("Content-Type", "image/svg+xml")]);
        send_bytes(stream, 200, "OK", &h, &crate::hooks::placeholder_thumbnail_bytes());
        return;
    };
    if let Some(thumb) = crate::hooks::cached_thumbnail(&name, &full) {
        let h = vec![
            ("Cache-Control".into(), "public, max-age=31536000, immutable".into()),
            ("Content-Type".into(), "image/jpeg".into()),
            ("Connection".into(), "close".into()),
        ];
        if send_file(stream, 200, "OK", &h, &thumb).is_ok() {
            return;
        }
    }
    // a clip that was written a moment ago may still be being finished by OBS and has no picture yet: the page is told to ask again, and shows the clip as processing, instead of getting the grey tile
    if let Ok(mtime) = meta.modified()
        && SystemTime::now().duration_since(mtime).unwrap_or_default() < Duration::from_secs(180)
    {
        send_plain(stream, 404, "Thumbnail not ready");
        return;
    }
    let h = no_store_headers(&[("Content-Type", "image/svg+xml")]);
    send_bytes(stream, 200, "OK", &h, &crate::hooks::placeholder_thumbnail_bytes());
}

pub fn serve_obs_icon<W: Write>(stream: &mut W) {
    if let Some(p) = crate::hooks::obs_icon_ico_path()
        && let Ok(bytes) = std::fs::read(&p)
    {
        let h = no_store_headers(&[("Content-Type", "image/x-icon")]);
        send_bytes(stream, 200, "OK", &h, &bytes);
        return;
    }
    let h = no_store_headers(&[("Content-Type", "image/svg+xml")]);
    send_bytes(stream, 200, "OK", &h, &crate::hooks::obs_icon_svg_bytes());
}
