// subtitles burned into a saved clip as an ASS v4+ script: stacked rows, rounded background boxes, soft shadow, active-word highlight, and karaoke fill
use crate::editor::limits;
use crate::fonts;
use crate::locales;
use crate::storage::file_util;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

const MAX_ROWS: usize = limits::SUBTITLE_ROWS_MAX;
const MAX_CUES: usize = limits::SUBTITLE_CUES_MAX;
const MAX_LINES: usize = limits::SUBTITLE_LINES_MAX;
const MAX_WORDS: usize = limits::SUBTITLE_WORDS_MAX;
pub const FILE_NAME: &str = "subs.ass";
const SHADOW_OFFSET: f64 = 6.0;
const SHADOW_BLUR: f64 = 6.0;
const SHADOW_ALPHA: &str = "&H33&";
const FONTS_FOLDER: &str = "fonts";

fn color_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A#[0-9a-f]{6}([0-9a-f]{2})?\z").unwrap())
}

#[derive(Clone, Debug)]
struct Style {
    font: String,
    size: i32,
    color: String,
    bold: bool,
    italic: bool,
    align: String,
    position: String,
    border_color: String,
    border_width: i32,
    background: String,
    radius: i32,
    pad_x: i32,
    pad_y: i32,
    rotate: i32,
    shadow: bool,
    word_on: bool,
    word_fx: String,
    word: String,
    x: f64,
    y: f64,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            font: "Arial".into(),
            size: 64,
            color: "#ffffff".into(),
            bold: true,
            italic: false,
            align: "center".into(),
            position: "bottom".into(),
            border_color: "#000000".into(),
            border_width: 4,
            background: "#00000000".into(),
            radius: 8,
            pad_x: 14,
            pad_y: 6,
            rotate: 0,
            shadow: false,
            word_on: true,
            word_fx: "word".into(),
            word: "#ffe500".into(),
            x: f64::NAN,
            y: f64::NAN,
        }
    }
}

impl Style {
    fn boxed(&self) -> bool {
        alpha(&self.background) > 0.0
    }
    fn placed(&self) -> bool {
        !self.x.is_nan()
    }
}

#[derive(Clone, Debug)]
struct Cue {
    start: f64,
    end: f64,
    lines: Vec<String>,
    max_width: f64,
    words: Option<Vec<f64>>,
    ends: Option<Vec<f64>>,
}

#[derive(Clone, Debug)]
struct Row {
    index: usize,
    style: Style,
    cell: f64,
    cues: Vec<Cue>,
}

#[derive(Clone, Debug, Default)]
pub struct SubtitleBurn {
    rows: Vec<Row>,
    has_fonts: bool,
}

fn number(t: Option<&Value>) -> f64 {
    match t.and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v,
        _ => f64::NAN,
    }
}

fn whole(t: Option<&Value>, min: i32, max: i32, fallback: i32) -> i32 {
    let v = number(t);
    if v.is_nan() {
        fallback
    } else {
        v.clamp(min as f64, max as f64).round_ties_even() as i32
    }
}

fn colour(t: Option<&Value>, fallback: &str) -> String {
    if let Some(s) = t.and_then(Value::as_str) {
        let lower = s.trim().to_ascii_lowercase();
        if color_re().is_match(&lower) {
            return lower;
        }
    }
    fallback.to_string()
}

fn flag(t: Option<&Value>, fallback: bool) -> bool {
    t.and_then(Value::as_bool).unwrap_or(fallback)
}

fn pick(val: Option<&str>, fallback: &str, allowed: &[&str]) -> String {
    match val {
        Some(v) if allowed.contains(&v) => v.to_string(),
        _ => fallback.to_string(),
    }
}

fn clean(text: &str) -> String {
    let filtered: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(limits::SUBTITLE_TEXT_MAX)
        .collect();
    filtered.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_text(text: &str) -> String {
    text.replace('\\', "\\\u{2060}")
        .replace('{', "\\{")
        .replace('}', "\\}")
}

fn count_words(lines: &[String]) -> usize {
    lines.iter().map(|l| l.split(' ').count()).sum()
}

fn alpha(hex: &str) -> f64 {
    if hex.len() == 9 {
        u8::from_str_radix(&hex[7..9], 16).unwrap_or(255) as f64 / 255.0
    } else {
        1.0
    }
}

fn bgr(hex: &str) -> String {
    format!(
        "&H{}{}{}&",
        hex[5..7].to_ascii_uppercase(),
        hex[3..5].to_ascii_uppercase(),
        hex[1..3].to_ascii_uppercase()
    )
}

fn ass_alpha(hex: &str) -> String {
    let inv = 255 - (alpha(hex) * 255.0).round_ties_even() as i32;
    format!("&H{:02X}&", inv.clamp(0, 255))
}

// a colour of a style line is &HAABBGGRR
fn style_colour(hex: &str) -> String {
    let inv = 255 - (alpha(hex) * 255.0).round_ties_even() as i32;
    let b = bgr(hex);
    format!("&H{:02X}{}", inv.clamp(0, 255), &b[2..8])
}

fn n(v: f64) -> String {
    let rounded = (v * 10.0).round_ties_even() / 10.0;
    file_util::fmt_num(rounded, 1)
}

fn fmt_time(s: f64) -> String {
    let cs = (s.max(0.0) * 100.0).round_ties_even() as i64;
    format!(
        "{}:{:02}:{:02}.{:02}",
        cs / 360_000,
        (cs / 6_000) % 60,
        (cs / 100) % 60,
        cs % 100
    )
}

fn rounded_rect(w: f64, h: f64, r_in: f64) -> String {
    let r = r_in.clamp(0.0, w.min(h) / 2.0);
    if r < 0.5 {
        return format!("m 0 0 l {} 0 l {} {} l 0 {}", n(w), n(w), n(h), n(h));
    }
    let k = r * 0.5523;
    format!(
        "m {} 0 l {} 0 b {} 0 {} {} {} {} l {} {} b {} {} {} {} {} {} l {} {} b {} {} 0 {} 0 {} l 0 {} b 0 {} {} 0 {} 0",
        n(r), n(w - r),
        n(w - r + k), n(w), n(r - k), n(w), n(r),
        n(w), n(h - r),
        n(w), n(h - r + k), n(w - r + k), n(h), n(w - r), n(h),
        n(r), n(h),
        n(r - k), n(h), n(h - r + k), n(h - r),
        n(r),
        n(r - k), n(r - k), n(r)
    )
}

fn render_text(cue: &Cue, style: &Style, lit: i32) -> String {
    let mut sb = String::new();
    let mut word = 0i32;
    for (i, line) in cue.lines.iter().enumerate() {
        if i > 0 {
            sb.push_str("\\N");
        }
        for (j, part) in line.split(' ').enumerate() {
            if j > 0 {
                sb.push(' ');
            }
            if word == lit {
                sb.push_str("{\\1c");
                sb.push_str(&bgr(&style.word));
                sb.push_str("\\1a");
                sb.push_str(&ass_alpha(&style.word));
                sb.push('}');
                sb.push_str(&escape_text(part));
                // restore only primary color/alpha instead of {\r} so line-level rotation (\org/\frz) survives highlighted words
                sb.push_str("{\\1c");
                sb.push_str(&bgr(&style.color));
                sb.push_str("\\1a");
                sb.push_str(&ass_alpha(&style.color));
                sb.push('}');
            } else {
                sb.push_str(&escape_text(part));
            }
            word += 1;
        }
    }
    sb
}

fn fill_text(cue: &Cue, style: &Style, a: f64) -> String {
    let words = cue.words.as_ref().unwrap();
    let ends = cue.ends.as_ref().unwrap();
    let mut sb = format!(
        "{{\\1c{}\\1a{}\\2c{}\\2a{}}}",
        bgr(&style.word),
        ass_alpha(&style.word),
        bgr(&style.color),
        ass_alpha(&style.color)
    );
    let mut spent: i64 = 0;
    let mut word = 0usize;
    for (i, line) in cue.lines.iter().enumerate() {
        for (j, part) in line.split(' ').enumerate() {
            let gap = if i > 0 && j == 0 {
                "\\N"
            } else if j > 0 {
                " "
            } else {
                ""
            };
            let from = words[word];
            let to = ends[word];
            if to <= a + 1e-6 {
                sb.push_str(gap);
                sb.push_str(&escape_text(part));
                word += 1;
                continue;
            }
            let wait = spent.max(((from.max(a) - a) * 100.0).round_ties_even() as i64);
            let done = wait.max(((to - a) * 100.0).round_ties_even() as i64);
            sb.push_str(&format!("{{\\k{}}}{gap}{{\\kf{}}}{}", wait - spent, done - wait, escape_text(part)));
            spent = done;
            word += 1;
        }
    }
    sb
}

fn parse_style(s: &Map<String, Value>) -> Option<Style> {
    let mut style = Style::default();
    let font = s.get("font")?.as_str()?;
    if !fonts::is_known(font) {
        return None;
    }
    style.font = font.to_string();
    style.size = whole(s.get("size"), 16, 200, style.size);
    style.border_width = whole(s.get("borderWidth"), 0, 20, style.border_width);
    style.radius = whole(s.get("radius"), 0, 60, style.radius);
    style.pad_x = whole(s.get("padX"), 0, 80, style.pad_x);
    style.pad_y = whole(s.get("padY"), 0, 60, style.pad_y);
    style.rotate = whole(s.get("rotate"), -180, 180, 0);
    style.color = colour(s.get("color"), &style.color);
    style.border_color = colour(s.get("borderColor"), &style.border_color);
    style.background = colour(s.get("bg"), &style.background);
    style.word = colour(s.get("word"), &style.word);
    style.bold = flag(s.get("bold"), style.bold);
    style.italic = flag(s.get("italic"), style.italic);
    style.shadow = flag(s.get("shadow"), style.shadow);
    style.word_on = flag(s.get("wordOn"), style.word_on);
    style.word_fx = pick(s.get("wordFx").and_then(Value::as_str), "word", &["word", "fill"]);
    style.align = pick(s.get("align").and_then(Value::as_str), "center", &["left", "center", "right"]);
    style.position = pick(s.get("position").and_then(Value::as_str), "bottom", &["bottom", "middle", "top"]);
    let x = number(s.get("x"));
    let y = number(s.get("y"));
    if !x.is_nan() && !y.is_nan() {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return None;
        }
        style.x = x;
        style.y = y;
    }
    Some(style)
}

fn block_height(row: &Row, cue: &Cue, k: f64) -> f64 {
    cue.lines.len() as f64 * row.style.size as f64 * k * row.cell
        + if row.style.boxed() {
            2.0 * row.style.pad_y as f64 * k
        } else {
            0.0
        }
}

impl SubtitleBurn {
    pub fn count(&self) -> usize {
        self.rows.iter().map(|r| r.cues.len()).sum()
    }

    pub fn filter(&self) -> String {
        if self.has_fonts {
            format!("ass={FILE_NAME}:fontsdir={FONTS_FOLDER}")
        } else {
            format!("ass={FILE_NAME}")
        }
    }

    pub fn parse(edit: &Value, out_duration: f64) -> Result<Self, String> {
        let bad = || locales::message("editor.badSubtitles", &[]);
        let obj = edit.as_object().ok_or_else(bad)?;
        let rows_arr = obj.get("rows").and_then(Value::as_array).ok_or_else(bad)?;
        if rows_arr.len() > MAX_ROWS {
            return Err(bad());
        }
        let mut burn = Self::default();
        let mut cue_count = 0usize;
        let mut word_count = 0usize;
        for row_tok in rows_arr {
            let r = row_tok.as_object().ok_or_else(bad)?;
            let cues_arr = r.get("cues").and_then(Value::as_array).ok_or_else(bad)?;
            let style = r
                .get("style")
                .and_then(Value::as_object)
                .and_then(parse_style)
                .ok_or_else(bad)?;
            let cell = number(r.get("cell"));
            if cell.is_nan() || !(0.5..=3.0).contains(&cell) {
                return Err(bad());
            }
            cue_count += cues_arr.len();
            if cue_count > MAX_CUES {
                return Err(locales::message("editor.tooManySubtitles", &[]));
            }
            let mut row = Row {
                index: burn.rows.len(),
                style,
                cell,
                cues: Vec::new(),
            };
            for tok in cues_arr {
                let c = tok.as_object().ok_or_else(bad)?;
                let lines_arr = c.get("lines").and_then(Value::as_array).ok_or_else(bad)?;
                let widths_arr = c.get("widths").and_then(Value::as_array).ok_or_else(bad)?;
                let mut start = number(c.get("start"));
                let mut end = number(c.get("end"));
                if start.is_nan()
                    || end.is_nan()
                    || lines_arr.is_empty()
                    || lines_arr.len() > MAX_LINES
                    || widths_arr.len() != lines_arr.len()
                {
                    return Err(bad());
                }
                let mut kept = Vec::new();
                let mut max_width = 0.0_f64;
                let mut total_len = 0usize;
                for i in 0..lines_arr.len() {
                    let Some(line_raw) = lines_arr[i].as_str() else {
                        return Err(bad());
                    };
                    let width = number(Some(&widths_arr[i]));
                    if width.is_nan() || !(0.0..=200.0).contains(&width) {
                        return Err(bad());
                    }
                    let line = clean(line_raw);
                    total_len += line.chars().count();
                    if line.is_empty() || total_len > limits::SUBTITLE_TEXT_MAX {
                        continue;
                    }
                    kept.push(line);
                    max_width = max_width.max(width);
                }
                let mut words: Option<Vec<f64>> = None;
                let mut ends: Option<Vec<f64>> = None;
                if let Some(w_tok) = c.get("words")
                    && !w_tok.is_null()
                {
                    let list = w_tok.as_array().ok_or_else(bad)?;
                    if list.len() > limits::SUBTITLE_TEXT_MAX {
                        return Err(bad());
                    }
                    word_count += list.len();
                    if word_count > MAX_WORDS {
                        return Err(locales::message("editor.tooManySubtitles", &[]));
                    }
                    let mut ws = Vec::with_capacity(list.len());
                    let mut es = Vec::with_capacity(list.len());
                    for w in list {
                        let pair = w.as_array().ok_or_else(bad)?;
                        if pair.len() != 2 {
                            return Err(bad());
                        }
                        let at = number(Some(&pair[0]));
                        let to = number(Some(&pair[1]));
                        if at.is_nan() || to.is_nan() || to < at {
                            return Err(bad());
                        }
                        ws.push(at);
                        es.push(to);
                    }
                    words = Some(ws);
                    ends = Some(es);
                }
                start = start.max(0.0);
                end = end.min(out_duration);
                if kept.is_empty() || end - start < 0.05 {
                    continue;
                }
                if words.as_ref().is_some_and(|w| w.len() != count_words(&kept)) {
                    words = None;
                    ends = None;
                }
                row.cues.push(Cue {
                    start,
                    end,
                    lines: kept,
                    max_width,
                    words,
                    ends,
                });
            }
            if !row.cues.is_empty() {
                burn.rows.push(row);
            }
        }
        Ok(burn)
    }

    pub fn build_ass(&self, mut width: i32, mut height: i32, offset: f64) -> String {
        if width <= 0 || height <= 0 {
            width = 1920;
            height = 1080;
        }
        let k = height as f64 / 1080.0;
        let mut sb = String::new();
        sb.push_str(&format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: {width}\nPlayResY: {height}\nWrapStyle: 2\nScaledBorderAndShadow: yes\n\n"
        ));
        sb.push_str("[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n");
        for row in &self.rows {
            let s = &row.style;
            sb.push_str(&format!(
                "Style: R{},{},{},{},{},{},&H80000000,{},{},0,0,100,100,0,0,1,{},0,7,0,0,0,1\n",
                row.index,
                s.font,
                n(s.size as f64 * k * row.cell),
                style_colour(&s.color),
                style_colour(&s.color),
                style_colour(&s.border_color),
                if s.bold { -1 } else { 0 },
                if s.italic { -1 } else { 0 },
                n(s.border_width as f64 * k),
            ));
        }
        sb.push_str("Style: Box,Arial,20,&H00000000,&H00000000,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n");
        sb.push_str("[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n");

        // the times where anything on screen changes: a cue coming or going, or a word lighting up
        let mut cuts: BTreeSet<i64> = BTreeSet::new();
        for row in &self.rows {
            for cue in &row.cues {
                cuts.insert((cue.start * 1000.0).round_ties_even() as i64);
                cuts.insert((cue.end * 1000.0).round_ties_even() as i64);
                // a fill animates within one stretch by itself, so only the word that lights up needs a cut of its own
                if let Some(ref ws) = cue.words
                    && row.style.word_on
                    && row.style.word_fx == "word"
                {
                    for &w in ws {
                        if w > cue.start && w < cue.end {
                            cuts.insert((w * 1000.0).round_ties_even() as i64);
                        }
                    }
                }
            }
        }
        let times: Vec<f64> = cuts.into_iter().map(|ms| ms as f64 / 1000.0).collect();
        for t in 0..times.len().saturating_sub(1) {
            let a = times[t];
            let b = times[t + 1];
            if b - a < 0.01 {
                continue;
            }
            self.write_slice(&mut sb, a, b, width, height, k, offset);
        }
        sb
    }

    pub fn write(&mut self, dir: &Path, width: i32, height: i32, offset: f64) -> Result<(), String> {
        let ass = self.build_ass(width, height, offset);
        let mut with_bom = Vec::with_capacity(3 + ass.len());
        with_bom.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        with_bom.extend_from_slice(ass.as_bytes());
        fs::write(dir.join(FILE_NAME), with_bom).map_err(|e| e.to_string())?;
        self.copy_bundled_fonts(dir)?;
        Ok(())
    }

    fn copy_bundled_fonts(&mut self, dir: &Path) -> Result<(), String> {
        for row in &self.rows {
            let Some(file) = fonts::bundled_file(&row.style.font) else {
                continue;
            };
            let Some(from) = fonts::bundled_path(&row.style.font) else {
                continue;
            };
            if !from.is_file() {
                return Err(locales::message(
                    "editor.theFontFontIsMissingRun",
                    &[("font", row.style.font.clone())],
                ));
            }
            let fonts_dir = dir.join(FONTS_FOLDER);
            fs::create_dir_all(&fonts_dir).map_err(|e| e.to_string())?;
            let to = fonts_dir.join(file);
            if !to.is_file() {
                fs::copy(&from, &to).map_err(|e| e.to_string())?;
            }
            self.has_fonts = true;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_slice(&self, sb: &mut String, a: f64, b: f64, width: i32, height: i32, k: f64, offset: f64) {
        let margin_x = width as f64 * 0.05;
        let margin_v = height as f64 * 0.07;
        let gap = height as f64 * 0.01;
        let mut top_group: Vec<(&Row, &Cue)> = Vec::new();
        let mut mid_group: Vec<(&Row, &Cue)> = Vec::new();
        let mut bot_group: Vec<(&Row, &Cue)> = Vec::new();

        for row in &self.rows {
            let mut shown: Option<&Cue> = None;
            for cue in &row.cues {
                if cue.start <= a + 1e-6 && cue.end >= b - 1e-6 {
                    shown = Some(cue);
                }
            }
            let Some(cue) = shown else { continue };
            if row.style.placed() {
                let h = block_height(row, cue, k);
                write_block(
                    sb,
                    row,
                    cue,
                    row.style.y * height as f64 - h / 2.0,
                    h,
                    a,
                    b,
                    width,
                    k,
                    margin_x,
                    offset,
                    row.style.x * width as f64,
                );
            } else {
                match row.style.position.as_str() {
                    "top" => top_group.push((row, cue)),
                    "middle" => mid_group.push((row, cue)),
                    _ => bot_group.push((row, cue)),
                }
            }
        }

        for (pos, list) in [("top", top_group), ("middle", mid_group), ("bottom", bot_group)] {
            if list.is_empty() {
                continue;
            }
            let heights: Vec<f64> = list.iter().map(|(r, c)| block_height(r, c, k)).collect();
            let total: f64 = heights.iter().sum::<f64>() + gap * (list.len() - 1) as f64;
            let mut y = match pos {
                "top" => margin_v,
                "middle" => height as f64 / 2.0 - total / 2.0,
                _ => height as f64 - margin_v - total,
            };
            for (i, (row, cue)) in list.iter().enumerate() {
                write_block(sb, row, cue, y, heights[i], a, b, width, k, margin_x, offset, f64::NAN);
                y += heights[i] + gap;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_block(
    sb: &mut String,
    row: &Row,
    cue: &Cue,
    top: f64,
    block_h: f64,
    a: f64,
    b: f64,
    width: i32,
    k: f64,
    margin_x: f64,
    offset: f64,
    centre_x: f64,
) {
    let s = &row.style;
    let pad_x = if s.boxed() { s.pad_x as f64 * k } else { 0.0 };
    let pad_y = if s.boxed() { s.pad_y as f64 * k } else { 0.0 };
    let block_w = cue.max_width * s.size as f64 * k + 2.0 * pad_x;
    let box_left = if !centre_x.is_nan() {
        centre_x - block_w / 2.0
    } else if s.align == "left" {
        margin_x
    } else if s.align == "right" {
        width as f64 - margin_x - block_w
    } else {
        width as f64 / 2.0 - block_w / 2.0
    };
    let text_x = if s.align == "left" {
        box_left + pad_x
    } else if s.align == "right" {
        box_left + block_w - pad_x
    } else {
        box_left + block_w / 2.0
    };
    let an = if s.align == "left" {
        7
    } else if s.align == "right" {
        9
    } else {
        8
    };
    let turn = if s.rotate == 0 {
        String::new()
    } else {
        format!(
            "\\org({},{})\\frz{}",
            n(box_left + block_w / 2.0),
            n(top + block_h / 2.0),
            n(-s.rotate as f64)
        )
    };
    let start = fmt_time(a + offset);
    let end = fmt_time(b + offset);
    if s.boxed() {
        sb.push_str(&format!(
            "Dialogue: 0,{start},{end},Box,,0,0,0,,{{{turn}\\an7\\pos({},{})\\bord0\\shad0\\1c{}\\1a{}\\p1}}{}{{\\p0}}\n",
            n(box_left),
            n(top),
            bgr(&s.background),
            ass_alpha(&s.background),
            rounded_rect(block_w, block_h, s.radius as f64 * k)
        ));
    }
    let mut lit = -1i32;
    if s.word_on
        && let Some(ref ws) = cue.words
    {
        for (i, &w) in ws.iter().enumerate() {
            if w <= a + 1e-6 {
                lit = i as i32;
            }
        }
    }
    if s.shadow {
        sb.push_str(&format!(
            "Dialogue: 1,{start},{end},R{},,0,0,0,,{{{turn}\\an{an}\\pos({},{})\\1c&H000000&\\3c&H000000&\\1a{SHADOW_ALPHA}\\3a{SHADOW_ALPHA}\\blur{}}}{}\n",
            row.index,
            n(text_x + SHADOW_OFFSET * k),
            n(top + pad_y + SHADOW_OFFSET * k),
            n(SHADOW_BLUR * k),
            render_text(cue, s, -1)
        ));
    }
    let is_fill = s.word_on && s.word_fx == "fill" && cue.words.is_some() && cue.ends.is_some();
    let body = if is_fill {
        fill_text(cue, s, a)
    } else {
        render_text(cue, s, lit)
    };
    sb.push_str(&format!(
        "Dialogue: 2,{start},{end},R{},,0,0,0,,{{{turn}\\an{an}\\pos({},{})}}{body}\n",
        row.index,
        n(text_x),
        n(top + pad_y)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generates_ass_with_box_shadow_and_word_highlight() {
        let edit = json!({
            "rows": [{
                "cell": 1.2,
                "style": {
                    "font": "Arial",
                    "size": 60,
                    "color": "#ffffff",
                    "bold": true,
                    "italic": false,
                    "align": "center",
                    "position": "bottom",
                    "borderColor": "#000000",
                    "borderWidth": 4,
                    "bg": "#112233cc",
                    "radius": 8,
                    "padX": 12,
                    "padY": 6,
                    "rotate": 0,
                    "shadow": true,
                    "wordOn": true,
                    "wordFx": "word",
                    "word": "#ffe500"
                },
                "cues": [{
                    "start": 0.5,
                    "end": 2.0,
                    "lines": ["Hello world"],
                    "widths": [6.0],
                    "words": [[0.5, 1.1], [1.1, 2.0]]
                }]
            }]
        });
        let burn = SubtitleBurn::parse(&edit, 10.0).unwrap();
        assert_eq!(burn.count(), 1);
        let ass = burn.build_ass(1920, 1080, 0.0);
        assert!(ass.contains("[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080"));
        assert!(ass.contains("Style: R0,Arial,72,&H00FFFFFF,&H00FFFFFF,&H00000000,&H80000000,-1,0,0,0,100,100,0,0,1,4,0,7,0,0,0,1"));
        assert!(ass.contains("Dialogue: 0,0:00:00.50,0:00:01.10,Box"));
        assert!(ass.contains("Dialogue: 1,0:00:00.50,0:00:01.10,R0"));
        assert!(ass.contains("{\\1c&H00E5FF&\\1a&H00&}Hello{\\1c&HFFFFFF&\\1a&H00&} world"));
        assert!(ass.contains("Hello {\\1c&H00E5FF&\\1a&H00&}world{\\1c&HFFFFFF&\\1a&H00&}"));
        assert!(!ass.contains("{\\r}"), "must not emit {{\\r}} which resets \\frz rotation");
    }

    #[test]
    fn rotated_word_highlight_preserves_rotation_without_reset_tag() {
        let edit = json!({
            "rows": [{
                "cell": 1.0,
                "style": {
                    "font": "Arial",
                    "color": "#aabbcc",
                    "rotate": 15,
                    "wordOn": true,
                    "wordFx": "word",
                    "word": "#ffe500"
                },
                "cues": [{
                    "start": 0.0,
                    "end": 2.0,
                    "lines": ["first second"],
                    "widths": [6.0],
                    "words": [[0.0, 1.0], [1.0, 2.0]]
                }]
            }]
        });
        let burn = SubtitleBurn::parse(&edit, 5.0).unwrap();
        let ass = burn.build_ass(1920, 1080, 0.0);
        assert!(ass.contains("\\frz-15"));
        assert!(ass.contains("{\\1c&H00E5FF&\\1a&H00&}first{\\1c&HCCBBAA&\\1a&H00&} second"));
        assert!(!ass.contains("{\\r}"));
    }

    #[test]
    fn generates_karaoke_fill_tags() {
        let edit = json!({
            "rows": [{
                "cell": 1.0,
                "style": {
                    "font": "Arial",
                    "wordOn": true,
                    "wordFx": "fill",
                    "word": "#00ff00"
                },
                "cues": [{
                    "start": 1.0,
                    "end": 3.0,
                    "lines": ["one two"],
                    "widths": [4.0],
                    "words": [[1.0, 1.5], [1.6, 2.5]]
                }]
            }]
        });
        let burn = SubtitleBurn::parse(&edit, 10.0).unwrap();
        let ass = burn.build_ass(1920, 1080, 0.0);
        assert!(ass.contains("{\\k0}{\\kf50}one{\\k10} {\\kf90}two"));
    }
}
