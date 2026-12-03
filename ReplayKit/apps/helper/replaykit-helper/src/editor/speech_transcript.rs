// converts whisper.cpp token alignment json into source-timed word entries, grouping punctuation, flagging low-confidence stretches, and filtering repeated hallucinations
use crate::editor::speech_timings::SpeechTimings;
use crate::locales;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

// average log probability under which whisper counts a decode as failed
const UNSURE_LOG_PROB: f64 = -1.0;
// maximum word duration so the last word before a pause does not stretch across silence
const MAX_WORD_LENGTH: f64 = 1.5;

#[derive(Clone, Debug)]
struct Word {
    text: String,
    first: f64,
    last: f64,
    start: f64,
    end: f64,
    stretch: usize,
    log_sum: f64,
    log_count: usize,
    unsure: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SpeechTranscript {
    pub words: Vec<Value>,
    pub warning: Option<String>,
    pub unsure: usize,
    pub unsure_text: BTreeMap<usize, String>,
}

fn whitespace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn text_words_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\S+").unwrap())
}

fn sound_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(\[.*\]|\(.*\)|<\|.*\|>)$").unwrap())
}

fn han_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4E00}-\u{9FFF}\u{3400}-\u{4DBF}\u{F900}-\u{FAFF}]").unwrap())
}

fn collect_alnum_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut start = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            terms.push(text[s..idx].to_lowercase());
        }
    }
    if let Some(s) = start {
        terms.push(text[s..].to_lowercase());
    }
    terms
}

fn number(value: Option<&Value>) -> f64 {
    match value {
        Some(v) if v.is_number() => match v.as_f64() {
            Some(n) if n.is_finite() => n,
            _ => f64::NAN,
        },
        _ => f64::NAN,
    }
}

fn repeated(text: &str) -> bool {
    let terms = collect_alnum_terms(text);
    if terms.len() < 32 || text.encode_utf16().count() < 120 {
        return false;
    }
    for size in 1..=4 {
        let mut same = 0usize;
        for i in size..terms.len() {
            if terms[i] == terms[i - size] {
                same += 1;
            }
        }
        if (same as f64) >= (terms.len() - size) as f64 * 0.85 {
            return true;
        }
    }
    false
}

// extracts words from segment tokens timed by dtw alignment (t_dtw in centiseconds) clamped within segment bounds
fn timed_words(tokens: Option<&[Value]>, text: &str, from: f64, to: f64) -> Option<Vec<Word>> {
    let tokens = tokens?;
    if tokens.is_empty() {
        return None;
    }
    let mut words: Vec<Word> = Vec::new();
    let mut current_idx: Option<usize> = None;

    for token in tokens {
        let id = number(token.get("id"));
        if id.is_nan() || id >= 50257.0 {
            continue;
        }
        let piece = token.get("text").and_then(Value::as_str).unwrap_or("");
        if piece.is_empty() {
            continue;
        }
        if piece.chars().all(char::is_whitespace) {
            current_idx = None;
            continue;
        }
        if text_words_re().find_iter(piece).count() > 1 {
            return None;
        }
        // punctuation makes no sound so it joins the word before it and takes no part in its timing
        let silent = !piece.chars().any(char::is_alphanumeric);
        let mut heard = number(token.get("t_dtw")) / 100.0;
        if !silent && (heard.is_nan() || heard < 0.0) {
            return None;
        }
        heard = heard.max(from).min(to);
        for m in text_words_re().find_iter(piece) {
            let need_new = match current_idx {
                None => true,
                Some(idx) => {
                    m.start() > 0
                        || (!silent
                            && (han_re().is_match(m.as_str()) || han_re().is_match(&words[idx].text)))
                }
            };
            if need_new {
                words.push(Word {
                    text: String::new(),
                    first: f64::NAN,
                    last: f64::NAN,
                    start: 0.0,
                    end: 0.0,
                    stretch: 0,
                    log_sum: 0.0,
                    log_count: 0,
                    unsure: false,
                });
                current_idx = Some(words.len() - 1);
            }
            let cur = &mut words[current_idx.unwrap()];
            cur.text.push_str(m.as_str());
            if silent {
                continue;
            }
            if cur.first.is_nan() {
                cur.first = heard;
            }
            cur.last = if cur.last.is_nan() {
                heard
            } else {
                cur.last.max(heard)
            };
            let p = number(token.get("p"));
            if p > 0.0 && p <= 1.0 {
                cur.log_sum += p.ln();
                cur.log_count += 1;
            }
        }
        if piece.chars().last().is_some_and(char::is_whitespace) {
            current_idx = None;
        }
    }

    let joined: String = words.iter().map(|w| w.text.as_str()).collect();
    if whitespace_re().replace_all(&joined, "") != whitespace_re().replace_all(text, "") {
        return None;
    }
    // a lone mark with no word before it has nothing to be timed by
    words.retain(|w| !w.first.is_nan());
    Some(words)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round_ties_even() / 1000.0
}

impl SpeechTranscript {
    // start and end are the listened range in clip seconds; timings pieces are in seconds relative to start
    pub fn parse(
        data: &Value,
        start: f64,
        end: f64,
        timings: &SpeechTimings,
    ) -> Result<Self, String> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
            return Err(locales::message("editor.invalidSubtitleRange", &[]));
        }
        if timings.count() == 0 {
            return Err(locales::message("editor.thereIsNoSpeechMapTo", &[]));
        }
        let Some(segments) = data.get("transcription").and_then(Value::as_array) else {
            return Err(locales::message("editor.theSpeechEngineReturnedAnInvalid", &[]));
        };

        let mut result = Self::default();
        let mut words: Vec<Word> = Vec::new();
        let mut rejected = 0usize;

        for segment in segments {
            let Some(seg) = segment.as_object() else {
                return Err(locales::message("editor.theSpeechEngineReturnedAnInvalid2", &[]));
            };
            let Some(raw_text) = seg.get("text").and_then(Value::as_str) else {
                return Err(locales::message("editor.theSpeechEngineReturnedInvalidSubtitle", &[]));
            };
            let text = raw_text.trim();
            if text.is_empty() || sound_re().is_match(text) {
                continue;
            }
            if repeated(text) {
                rejected += 1;
                continue;
            }
            let offsets = seg.get("offsets");
            let from = number(offsets.and_then(|o| o.get("from"))) / 1000.0;
            let to = number(offsets.and_then(|o| o.get("to"))) / 1000.0;
            if from.is_nan() || to.is_nan() || from < 0.0 || to < from {
                return Err(locales::message("editor.theSpeechEngineReturnedInvalidSegment", &[]));
            }
            let tokens = seg.get("tokens").and_then(Value::as_array).map(Vec::as_slice);
            let Some(timed) = timed_words(tokens, text, from, to) else {
                return Err(locales::message("editor.theSpeechEngineDidNotProvide", &[]));
            };
            for mut word in timed {
                word.stretch = timings.piece_at((word.first + word.last) / 2.0)?;
                word.start = (start + timings.to_source(word.stretch, word.first))
                    .max(start)
                    .min(end);
                words.push(word);
                if words.len() > 20_000 {
                    return Err(locales::message("editor.theTranscriptHasTooManyWords", &[]));
                }
            }
        }

        words.sort_by(|a, b| a.start.total_cmp(&b.start));
        for i in 0..words.len() {
            let (_, piece_end) = timings.source_range(words[i].stretch)?;
            let mut until = end.min(start + piece_end);
            if i + 1 < words.len() && words[i + 1].stretch == words[i].stretch {
                until = until.min(words[i + 1].start);
            }
            words[i].end = words[i].start.max(until.min(words[i].start + MAX_WORD_LENGTH));
        }

        // mark entire speech stretches whose average token log probability falls below threshold
        let mut stretch_stats: HashMap<usize, (f64, usize)> = HashMap::new();
        for w in &words {
            let entry = stretch_stats.entry(w.stretch).or_insert((0.0, 0));
            entry.0 += w.log_sum;
            entry.1 += w.log_count;
        }
        for w in &mut words {
            if let Some(&(sum, count)) = stretch_stats.get(&w.stretch)
                && count > 0
                && sum / (count as f64) < UNSURE_LOG_PROB
            {
                w.unsure = true;
            }
        }

        let mut unsure = 0usize;
        for word in words {
            let mut item = vec![json!(round3(word.start)), json!(round3(word.end)), json!(word.text)];
            if word.unsure {
                item.push(json!(word.stretch + 1));
                unsure += 1;
                result
                    .unsure_text
                    .entry(word.stretch)
                    .and_modify(|existing| {
                        existing.push(' ');
                        existing.push_str(&word.text);
                    })
                    .or_insert_with(|| word.text.clone());
            }
            result.words.push(Value::Array(item));
        }
        result.unsure = unsure;

        if rejected > 0 && result.words.is_empty() {
            return Err(locales::message("editor.theSpeechEngineReturnedRepeatedText", &[]));
        }
        if rejected > 0 {
            result.warning = Some(locales::message("editor.unreliablePassagesSkipped", &[]));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_words_punctuation_and_unsure_stretches() {
        let mut timings = SpeechTimings::new();
        timings.add(2.0, 5.0, 0.0, 3.0).unwrap();
        timings.add(10.0, 12.0, 5.0, 7.0).unwrap();

        let data = json!({
            "transcription": [
                {
                    "text": " [MUSIC] ",
                    "offsets": { "from": 0, "to": 500 },
                    "tokens": []
                },
                {
                    "text": " Hello, world!",
                    "offsets": { "from": 0, "to": 3000 },
                    "tokens": [
                        { "id": 100, "text": " Hello", "t_dtw": 50, "p": 0.9 },
                        { "id": 11, "text": ",", "t_dtw": -1, "p": 0.9 },
                        { "id": 200, "text": " world", "t_dtw": 120, "p": 0.85 },
                        { "id": 0, "text": "!", "t_dtw": -1, "p": 0.85 },
                        { "id": 50257, "text": "[_EOT_]", "t_dtw": 300, "p": 1.0 }
                    ]
                },
                {
                    "text": " huh",
                    "offsets": { "from": 5000, "to": 7000 },
                    "tokens": [
                        { "id": 300, "text": " huh", "t_dtw": 550, "p": 0.1 }
                    ]
                }
            ]
        });

        let tr = SpeechTranscript::parse(&data, 1.0, 20.0, &timings).unwrap();
        assert_eq!(tr.words.len(), 3);
        assert_eq!(tr.words[0], json!([3.5, 4.2, "Hello,"]));
        assert_eq!(tr.words[1], json!([4.2, 5.7, "world!"]));
        assert_eq!(tr.words[2], json!([11.5, 13.0, "huh", 2]));
        assert_eq!(tr.unsure, 1);
        assert_eq!(tr.unsure_text.get(&1).map(String::as_str), Some("huh"));
        assert!(tr.warning.is_none());
    }

    #[test]
    fn skips_repeated_hallucinations_and_sets_warning() {
        let mut timings = SpeechTimings::new();
        timings.add(0.0, 10.0, 0.0, 10.0).unwrap();

        let spam = "hello world ".repeat(20);
        let data = json!({
            "transcription": [
                {
                    "text": spam,
                    "offsets": { "from": 0, "to": 5000 },
                    "tokens": []
                },
                {
                    "text": " ok",
                    "offsets": { "from": 6000, "to": 7000 },
                    "tokens": [
                        { "id": 100, "text": " ok", "t_dtw": 650, "p": 0.95 }
                    ]
                }
            ]
        });

        let tr = SpeechTranscript::parse(&data, 0.0, 10.0, &timings).unwrap();
        assert_eq!(tr.words.len(), 1);
        assert!(tr.warning.is_some());
    }

    #[test]
    fn splits_han_characters_into_separate_words() {
        let mut timings = SpeechTimings::new();
        timings.add(0.0, 5.0, 0.0, 5.0).unwrap();
        let data = json!({
            "transcription": [
                {
                    "text": "你好",
                    "offsets": { "from": 0, "to": 2000 },
                    "tokens": [
                        { "id": 10, "text": "你", "t_dtw": 50, "p": 0.9 },
                        { "id": 11, "text": "好", "t_dtw": 100, "p": 0.9 }
                    ]
                }
            ]
        });
        let tr = SpeechTranscript::parse(&data, 0.0, 5.0, &timings).unwrap();
        assert_eq!(tr.words.len(), 2);
        assert_eq!(tr.words[0][2], "你");
        assert_eq!(tr.words[1][2], "好");
    }
}
