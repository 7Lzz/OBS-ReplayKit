// audio files the editor brings in from outside the clip: each one is turned into a small aac file that the page plays next to the clip and the saved copy mixes in, with a waveform of it; a file comes from the picker the helper opens or as the bytes of a drop
use crate::editor::job_coordinator;
use crate::http::{HttpRequest, connection};
use crate::locales;
use crate::log;
use crate::storage::compression;
use crate::storage::file_util::{self, CACHE_DONE_MARKER};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

pub const UPLOAD_PATH: &str = "/import-audio/upload";
pub const MAX_UPLOAD_BYTES: i64 = 512 * 1024 * 1024;
// every import is written at this rate, so the graph of a saved copy never has to line one up with the rest
pub const SAMPLE_RATE: i32 = 48000;
// a longer file is refused, since cutting it off without a word would hand over less than was asked for
const MAX_SECONDS: f64 = 3600.0;
const MIN_SECONDS: f64 = 0.1;
const AUDIO_NAME: &str = "audio.m4a";
const PEAKS_NAME: &str = "peaks.json";
const INFO_NAME: &str = "info.json";

// streaming SHA-1 (FIPS 180-4) for content-addressed import keys without buffering large uploads in memory
pub(crate) struct Sha1 {
    state: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 5], chunk: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) =
            (state[0], state[1], state[2], state[3], state[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                Self::compress(&mut self.state, &block);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            let chunk: &[u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, chunk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    pub(crate) fn finalize_hex16(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let block = self.block;
            Self::compress(&mut self.state, &block);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.block;
        Self::compress(&mut self.state, &block);
        format!("{:08x}{:08x}", self.state[0], self.state[1])
    }
}

pub(crate) fn sha1_file_hex16(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex16())
}

struct ImportJob {
    name: String,
    running: bool,
    error: Option<String>,
    finished_at: Instant,
}

struct Semaphore2 {
    count: Mutex<usize>,
    cv: Condvar,
}

impl Semaphore2 {
    fn new() -> Self {
        Self {
            count: Mutex::new(2),
            cv: Condvar::new(),
        }
    }
    fn acquire(&self) {
        let mut g = self.count.lock().unwrap();
        while *g == 0 {
            g = self.cv.wait(g).unwrap();
        }
        *g -= 1;
    }
    fn release(&self) {
        let mut g = self.count.lock().unwrap();
        *g += 1;
        self.cv.notify_one();
    }
}

fn slots() -> &'static Semaphore2 {
    static S: OnceLock<Semaphore2> = OnceLock::new();
    S.get_or_init(Semaphore2::new)
}

fn jobs() -> &'static Mutex<HashMap<String, ImportJob>> {
    static J: OnceLock<Mutex<HashMap<String, ImportJob>>> = OnceLock::new();
    J.get_or_init(|| Mutex::new(HashMap::new()))
}

fn root_dir() -> PathBuf {
    file_util::clip_cache_kind_dir("imports")
}

fn no_audio_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)matches no streams|does not contain any stream").unwrap())
}

fn ext_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.([A-Za-z0-9]{1,5})\z").unwrap())
}

pub fn is_id(id: &str) -> bool {
    file_util::clip_cache_is_valid_key(id)
}

pub fn is_usable_local_path(path: &str) -> bool {
    if path.trim().is_empty() {
        return false;
    }
    if path.starts_with(r"\\.\") || path.starts_with(r"\\?\") {
        return false;
    }
    let root = file_util::path_root(Path::new(path));
    root.len() >= 3
}

fn last_part(raw: &str) -> &str {
    let idx = raw.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
    &raw[idx..]
}

pub fn clean_import_name(raw: &str, fallback: &str, max_len: usize) -> String {
    let mut name = last_part(raw);
    if let Some(dot) = name.rfind('.')
        && dot > 0
    {
        name = &name[..dot];
    }
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut trimmed: String = collapsed.chars().take(max_len).collect();
    trimmed = trimmed.trim().to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn name_from(raw: &str) -> String {
    clean_import_name(raw, &locales::message("common.audio", &[]), 60)
}

fn extension_from(raw: &str) -> String {
    ext_re()
        .captures(last_part(raw))
        .map(|c| format!(".{}", c[1].to_ascii_lowercase()))
        .unwrap_or_default()
}

fn fail(msg: String) -> Value {
    json!({ "ok": false, "message": msg })
}

fn state_json(id: &str, name: &str, st: &str) -> Value {
    json!({ "ok": true, "id": id, "name": name, "state": st })
}

fn skipped(name: &str, msg: String) -> Value {
    json!({ "ok": false, "name": name, "message": msg })
}

fn used(dir: &Path) {
    if let Ok(meta) = fs::metadata(dir)
        && let Ok(mtime) = meta.modified()
        && SystemTime::now().duration_since(mtime).unwrap_or_default() > Duration::from_secs(60)
    {
        file_util::clip_cache_touch(dir);
    }
}

fn read_info(dir: &Path) -> Value {
    fs::read_to_string(dir.join(INFO_NAME))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| json!({}))
}

pub fn describe(id: &str) -> Value {
    if !is_id(id) {
        return fail(locales::message("editor.unknownAudioImport", &[]));
    }
    let dir = root_dir().join(id);
    {
        let mut g = jobs().lock().unwrap();
        if let Some(job) = g.get(id) {
            if job.running {
                return state_json(id, &job.name, "working");
            }
            if let Some(ref err) = job.error {
                let mut v = state_json(id, &job.name, "failed");
                v.as_object_mut().unwrap().insert("message".into(), json!(err));
                return v;
            }
            g.remove(id);
        }
    }
    if !dir.join(CACHE_DONE_MARKER).is_file() {
        return fail(locales::message("editor.thisAudioIsNoLongerAvailable", &[]));
    }
    used(&dir);
    let info = read_info(&dir);
    let name = info.get("name").and_then(Value::as_str).unwrap_or("");
    let dur = info.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let mut ready = state_json(id, name, "ready");
    ready.as_object_mut().unwrap().insert("duration".into(), json!(dur));
    ready
}

pub fn path_for(id: &str) -> Option<PathBuf> {
    if !is_id(id) {
        return None;
    }
    let dir = root_dir().join(id);
    if !dir.join(CACHE_DONE_MARKER).is_file() {
        return None;
    }
    let path = dir.join(AUDIO_NAME);
    if !path.is_file() {
        return None;
    }
    used(&dir);
    Some(path)
}

pub fn peaks_path_for(id: &str) -> Option<PathBuf> {
    let audio = path_for(id)?;
    let peaks = audio.parent()?.join(PEAKS_NAME);
    peaks.is_file().then_some(peaks)
}

pub fn begin_from_path(path_str: &str) -> Value {
    let name = name_from(path_str);
    if !is_usable_local_path(path_str) {
        return skipped(&name, locales::message("editor.fileCannotBeUsed", &[]));
    }
    let path = file_util::full_path(Path::new(path_str));
    let Ok(meta) = fs::metadata(&path) else {
        return skipped(&name, locales::message("editor.fileWasNotFound", &[]));
    };
    if !path.is_file() {
        return skipped(&name, locales::message("editor.fileWasNotFound", &[]));
    }
    if meta.len() == 0 {
        return skipped(&name, locales::message("editor.thatFileIsEmpty", &[]));
    }
    let Some(id) = file_util::clip_cache_key_for(&path.to_string_lossy(), &path, "import") else {
        return skipped(&name, locales::message("editor.fileCouldNotBeOpened", &[]));
    };
    begin(id, name, path, None)
}

// a voiceover the helper recorded itself: the wav sits in a staging folder of its own, which goes once the import is made, like an upload
pub fn begin_from_recording(wav_path: PathBuf, staging: PathBuf, name: String) -> Value {
    let id = match sha1_file_hex16(&wav_path) {
        Ok(hex) => hex,
        Err(_) => Uuid::new_v4().simple().to_string()[..16].to_string(),
    };
    begin(id, name, wav_path, Some(staging))
}

// starts the import of the bytes a page sent as the body of a request; the body is taken off the wire here, in the order it comes, into a file that is gone again once the import is made
pub fn begin_from_upload(req: &mut HttpRequest, file_name: &str) -> (u16, Value) {
    let name = name_from(file_name);
    if req.upload_reader.is_none() || req.upload_length <= 0 {
        return (400, fail(locales::message("editor.thatFileIsEmpty", &[])));
    }
    if req.upload_length > MAX_UPLOAD_BYTES {
        return (413, fail(locales::message("editor.thatFileIsLargerThan512", &[])));
    }
    let staging = root_dir().join(format!("u{}", Uuid::new_v4().simple()));
    let file_path = staging.join(format!("upload{}", extension_from(file_name)));
    let id = match (|| -> std::io::Result<String> {
        fs::create_dir_all(&staging)?;
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)?;
        connection::copy_upload_body(req, &mut f)?;
        drop(f);
        sha1_file_hex16(&file_path)
    })() {
        Ok(h) => h,
        Err(e) => {
            delete_staging(Some(&staging));
            log::write(&format!("AudioImports: upload of {name} failed: {e}"));
            return (400, fail(locales::message("editor.theFileCouldNotBeReceived", &[])));
        }
    };
    (200, begin(id, name, file_path, Some(staging)))
}

fn delete_staging(staging: Option<&Path>) {
    if let Some(dir) = staging
        && dir.exists()
    {
        let _ = fs::remove_dir_all(dir);
    }
}

fn begin(id: String, name: String, source: PathBuf, staging: Option<PathBuf>) -> Value {
    {
        let mut g = jobs().lock().unwrap();
        g.retain(|_, j| j.running || j.error.is_some());
        if g.len() > 63 {
            let mut finished: Vec<(String, Instant)> = g
                .iter()
                .filter(|(_, j)| !j.running)
                .map(|(k, j)| (k.clone(), j.finished_at))
                .collect();
            finished.sort_by_key(|(_, t)| *t);
            let drop_n = g.len().saturating_sub(63);
            for (k, _) in finished.into_iter().take(drop_n) {
                g.remove(&k);
            }
        }
        let dir = root_dir().join(&id);
        let done = dir.join(CACHE_DONE_MARKER).is_file();
        let running = g.get(&id).is_some_and(|j| j.running);
        if done || running {
            delete_staging(staging.as_deref());
        } else {
            g.insert(
                id.clone(),
                ImportJob {
                    name: name.clone(),
                    running: true,
                    error: None,
                    finished_at: Instant::now(),
                },
            );
            let id_bg = id.clone();
            let name_bg = name.clone();
            std::thread::spawn(move || run_bg(&id_bg, &name_bg, &source, staging.as_deref()));
        }
    }
    describe(&id)
}

fn run_bg(id: &str, name: &str, source: &Path, staging: Option<&Path>) {
    struct SlotGuard;
    impl Drop for SlotGuard {
        fn drop(&mut self) {
            slots().release();
        }
    }
    let dir = root_dir().join(id);
    slots().acquire();
    let _slot_guard = SlotGuard;
    let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        extract(name, source, &dir)
    })) {
        Ok(r) => r,
        Err(_) => {
            log::write_crash_report("audio_imports", "audio import worker panicked", false);
            Err("internal error".to_string())
        }
    };
    if let Err(ref e) = res {
        log::write(&format!("AudioImports: {name}: {e}"));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
    }
    delete_staging(staging);
    let mut g = jobs().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = g.get_mut(id) {
        job.running = false;
        job.error = res.err();
        job.finished_at = Instant::now();
    }
}

fn extract(name: &str, source: &Path, dir: &Path) -> Result<(), String> {
    let ffmpeg = compression::ffmpeg_exe()
        .filter(|p| p.is_file())
        .ok_or_else(|| locales::message("common.ffmpegWasNotFound", &[]))?;
    let ffmpeg_str = ffmpeg.to_string_lossy().to_string();
    file_util::clip_cache_prune(dir);
    if dir.exists() {
        let _ = fs::remove_dir_all(dir);
    }
    fs::create_dir_all(dir).map_err(|_| locales::message("editor.audioCouldNotBeImported", &[]))?;
    let audio = dir.join(AUDIO_NAME);
    let raw = dir.join("audio.raw");

    // aac that is already at the rate and the channels every import is written with is copied as it is, which takes a fraction of a second where encoding it again takes seconds on a long clip
    let first_audio = file_util::mp4_read_tracks(source)
        .and_then(|t| t.into_iter().find(|tr| tr.audio));
    let copy = first_audio
        .as_ref()
        .is_some_and(|t| t.sample_entry == "mp4a" && t.timescale == SAMPLE_RATE as u32 && t.channels == 2);

    let run = {
        let _reader = job_coordinator::read_source(source);
        let mut r = run_extract(&ffmpeg_str, source, &audio, &raw, copy).map_err(|e| {
            log::write(&format!("AudioImports: {name}: {e}"));
            locales::message("editor.audioCouldNotBeImported", &[])
        })?;
        if copy && r.exit_code != 0 {
            log::write(&format!("AudioImports: copy failed for {name}, encoding it instead"));
            r = run_extract(&ffmpeg_str, source, &audio, &raw, false).map_err(|e| {
                log::write(&format!("AudioImports: {name}: {e}"));
                locales::message("editor.audioCouldNotBeImported", &[])
            })?;
        }
        r
    };
    if run.exit_code != 0 {
        let text = run.output.join(" ");
        let trimmed = text.trim();
        let short: String = trimmed.chars().take(300).collect();
        log::write(&format!("AudioImports: ffmpeg exit {} for {name}: {short}", run.exit_code));
        return Err(if no_audio_re().is_match(trimmed) {
            locales::message("editor.thatFileHasNoAudio", &[])
        } else {
            locales::message("editor.thatFileCouldNotBeReadAsAudio", &[])
        });
    }
    let audio_len = fs::metadata(&audio).map(|m| m.len()).unwrap_or(0);
    if audio_len == 0 || !raw.is_file() {
        return Err(locales::message("editor.thatFileHasNoAudio", &[]));
    }
    let duration = file_util::write_peaks_from_raw(&raw, &dir.join(PEAKS_NAME))
        .map_err(|_| locales::message("editor.audioCouldNotBeImported", &[]))?;
    let _ = fs::remove_file(&raw);
    if duration < MIN_SECONDS {
        return Err(locales::message("editor.thatAudioIsTooShortTo", &[]));
    }
    if duration > MAX_SECONDS {
        return Err(locales::message("editor.thatAudioIsLongerThanAn", &[]));
    }
    let info = json!({
        "name": name,
        "duration": (duration * 1000.0).round_ties_even() / 1000.0,
    });
    fs::write(dir.join(INFO_NAME), info.to_string())
        .map_err(|_| locales::message("editor.audioCouldNotBeImported", &[]))?;
    fs::write(dir.join(CACHE_DONE_MARKER), "ok")
        .map_err(|_| locales::message("editor.audioCouldNotBeImported", &[]))?;
    Ok(())
}

fn run_extract(
    ffmpeg: &str,
    source: &Path,
    audio: &Path,
    raw: &Path,
    copy: bool,
) -> Result<compression::NativeCaptureResult, String> {
    let limit = format!("{}", (MAX_SECONDS + 1.0) as i64);
    let src_s = source.to_string_lossy().to_string();
    let audio_s = audio.to_string_lossy().to_string();
    let raw_s = raw.to_string_lossy().to_string();
    let sr_s = SAMPLE_RATE.to_string();
    let mut args: Vec<&str> = vec![
        "-y", "-hide_banner", "-loglevel", "error", "-nostdin",
        "-protocol_whitelist", "file",
        "-i", &src_s,
        "-map", "0:a:0", "-t", &limit,
    ];
    if copy {
        args.extend(["-c:a", "copy"]);
    } else {
        args.extend(["-c:a", "aac", "-b:a", "192k", "-ar", &sr_s, "-ac", "2"]);
    }
    args.extend([
        "-movflags", "+faststart", &audio_s,
        "-map", "0:a:0", "-t", &limit,
        "-ac", "1", "-ar", "8000", "-f", "s16le", &raw_s,
    ]);
    compression::invoke_native_capture(ffmpeg, &args, None, 10 * 60 * 1000, true, None)
}
