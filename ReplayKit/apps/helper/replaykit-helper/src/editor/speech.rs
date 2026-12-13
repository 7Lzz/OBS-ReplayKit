// auto subtitles: whisper.cpp, a multilingual model picked by the accuracy setting and Silero speech detection, downloaded with pinned hashes; source-timed words are grouped into captions by the editor
use crate::editor::{job_coordinator, limits};
use crate::editor::speech_timings::SpeechTimings;
use crate::editor::speech_transcript::SpeechTranscript;
use crate::locales;
use crate::log;
use crate::shared_values::REPLAYKIT_FOLDER_SPEECH_FOLDER;
use crate::state::constants;
use crate::storage::compression;
use crate::storage::compression_output::{ChildKiller, DoneGuard};
use crate::storage::file_util;
use crate::win32;
use crate::winhttp;
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

// pinned versions and sha-256 digests so a changed or swapped file is refused instead of run
const ENGINE_TAG: &str = "b5454";
const ENGINE_URL: &str = "https://github.com/ggml-org/whisper.cpp/releases/download/b5454/whisper-bin-x64.zip";
const ENGINE_SHA256: &str = "6ba69e3482d7826214f90a6a9c84ca07782aec1e1d0c6a7c30c994fd5d816ccb";
const ENGINE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ENGINE_BYTES: i64 = 8 * 1024 * 1024;

const RETIRED_MODEL_NAME: &str = "ggml-base-q5_1.bin";
const VAD_NAME: &str = "ggml-silero-v5.1.2.bin";
const VAD_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";
const VAD_SHA256: &str = "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf";
const VAD_BYTES: i64 = 885_098;

const ENGINE_FILES: &[&str] = &[
    "whisper-cli.exe",
    "whisper-vad-speech-segments.exe",
    "whisper.dll",
    "ggml.dll",
    "ggml-base.dll",
];
const ENGINE_CPU_PREFIX: &str = "ggml-cpu-";

const MAX_ALTERNATIVE_RANGES: usize = 8;
const MAX_ALTERNATIVES: usize = 3;
const ALTERNATIVE_GAP: f64 = 1.0;
const ALTERNATIVE_PAD: f64 = 0.2;
const SPEECH_JOIN_GAP: f64 = 0.5;
const SPEECH_GAP: f64 = 2.0;
const PCM_RATE: i32 = 16_000;

// auto detects the language after non-speech audio has been removed
pub const LANGUAGE_ORDER: &[&str] = limits::SPEECH_LANGUAGES;

#[derive(Clone, Copy)]
struct Model {
    id: &'static str,
    name: &'static str,
    sha256: &'static str,
    bytes: i64,
    dtw: &'static str,
}

impl Model {
    fn url(&self) -> String {
        format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}", self.name)
    }
}

// fast is whisper small, accurate is large-v3-turbo; each downloads only when first used
const MODELS: &[Model] = &[
    Model {
        id: "fast",
        name: "ggml-small-q5_1.bin",
        sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
        bytes: 190_085_487,
        dtw: "small",
    },
    Model {
        id: "accurate",
        name: "ggml-large-v3-turbo-q5_0.bin",
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        bytes: 574_041_195,
        dtw: "large.v3.turbo",
    },
];

struct TranscribeSlot {
    busy: Mutex<bool>,
    cv: Condvar,
}

impl TranscribeSlot {
    fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) {
        let mut g = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *g {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g = true;
    }

    fn acquire_cancellable(&self, cancel: &AtomicBool) -> bool {
        let mut g = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *g {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let (next, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        *g = true;
        true
    }

    fn release(&self) {
        let mut g = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        *g = false;
        self.cv.notify_one();
    }
}

struct SpeechJob {
    state: String,
    percent: i32,
    error: Option<String>,
    language: Option<String>,
    warning: Option<String>,
    words: Option<Vec<Value>>,
    alternatives: Option<Value>,
    cancel: Arc<AtomicBool>,
    finished_at: Option<Instant>,
}

#[derive(Default)]
struct SpeechState {
    queued: HashSet<String>,
    install_queue: VecDeque<&'static Model>,
    install_worker_running: bool,
    install_errors: HashMap<String, String>,
    installing: Option<String>,
    jobs: HashMap<String, SpeechJob>,
}

static INSTALL_DONE: AtomicI64 = AtomicI64::new(0);
static INSTALL_TOTAL: AtomicI64 = AtomicI64::new(0);

fn gate() -> &'static Mutex<SpeechState> {
    static G: OnceLock<Mutex<SpeechState>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(SpeechState::default()))
}

fn engine_hash_gate() -> &'static Mutex<Option<HashMap<String, String>>> {
    static G: OnceLock<Mutex<Option<HashMap<String, String>>>> = OnceLock::new();
    G.get_or_init(|| Mutex::new(None))
}

fn transcribe_slot() -> &'static TranscribeSlot {
    static S: OnceLock<TranscribeSlot> = OnceLock::new();
    S.get_or_init(TranscribeSlot::new)
}

fn detected_speech_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^Speech segment \d+: start = ([0-9]+(?:\.[0-9]+)?), end = ([0-9]+(?:\.[0-9]+)?)$")
            .unwrap()
    })
}

fn speech_root() -> PathBuf {
    constants::user_state_dir().join(REPLAYKIT_FOLDER_SPEECH_FOLDER)
}

fn engine_dir() -> PathBuf {
    speech_root().join(format!("whisper-{ENGINE_TAG}"))
}

fn engine_archive() -> PathBuf {
    speech_root().join(format!("whisper-{ENGINE_TAG}.zip"))
}

fn model_path(model: &Model) -> PathBuf {
    speech_root().join(model.name)
}

fn vad_path() -> PathBuf {
    speech_root().join(VAD_NAME)
}

fn engine_exe() -> PathBuf {
    engine_dir().join("whisper-cli.exe")
}

fn detector_exe() -> PathBuf {
    engine_dir().join("whisper-vad-speech-segments.exe")
}

fn find_model(id: &str) -> Option<&'static Model> {
    MODELS.iter().find(|m| m.id == id)
}

fn is_language(lang: &str) -> bool {
    LANGUAGE_ORDER.contains(&lang)
}

fn digest_reader<R: Read>(mut reader: R) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02X}")).collect())
}

type VerifiedFileMap = HashMap<PathBuf, (u64, u64, String)>;

fn verified_file_cache() -> &'static Mutex<VerifiedFileMap> {
    static C: OnceLock<Mutex<VerifiedFileMap>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn evict_verified_file(path: &Path) {
    let mut cache = verified_file_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.remove(path);
}

fn matches_file(path: &Path, hash: &str, length: Option<u64>, max_bytes: u64, allow_cache: bool) -> bool {
    if !path.is_file() || file_util::is_reparse_point(path) {
        evict_verified_file(path);
        return false;
    }
    let Ok(file) = File::open(path) else {
        evict_verified_file(path);
        return false;
    };
    let Ok(meta) = file.metadata() else {
        evict_verified_file(path);
        return false;
    };
    let len = meta.len();
    if len > max_bytes || length.is_some_and(|expected| len != expected) {
        evict_verified_file(path);
        return false;
    }
    let mtime = meta.last_write_time();
    if allow_cache {
        let cache = verified_file_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((c_len, c_mtime, c_hash)) = cache.get(path)
            && *c_len == len
            && *c_mtime == mtime
            && c_hash.eq_ignore_ascii_case(hash)
        {
            return true;
        }
    }
    let ok = digest_reader(file)
        .map(|actual| actual.eq_ignore_ascii_case(hash))
        .unwrap_or(false);
    let mut cache = verified_file_cache().lock().unwrap_or_else(|e| e.into_inner());
    if ok {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (len, mtime, hash.to_ascii_uppercase()));
    } else {
        cache.remove(path);
    }
    ok
}

fn model_installed_cached(model: &Model, allow_cache: bool) -> bool {
    matches_file(&model_path(model), model.sha256, Some(model.bytes as u64), u64::MAX, allow_cache)
}

fn vad_installed_cached(allow_cache: bool) -> bool {
    matches_file(&vad_path(), VAD_SHA256, Some(VAD_BYTES as u64), u64::MAX, allow_cache)
}

fn model_installed(model: &Model) -> bool {
    model_installed_cached(model, true)
}

fn vad_installed() -> bool {
    vad_installed_cached(true)
}

fn zip_entry_name(full_name: &str) -> &str {
    let idx = full_name.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
    &full_name[idx..]
}

fn is_engine_entry(full_name: &str) -> bool {
    if full_name.contains("..") {
        return false;
    }
    let name = zip_entry_name(full_name);
    if name.is_empty() {
        return false;
    }
    if ENGINE_FILES.iter().any(|f| f.eq_ignore_ascii_case(name)) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    lower.starts_with(ENGINE_CPU_PREFIX) && lower.ends_with(".dll")
}

fn engine_hashes() -> Option<HashMap<String, String>> {
    let mut cache = engine_hash_gate().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref map) = *cache {
        return Some(map.clone());
    }
    let mut package = File::open(engine_archive()).ok()?;
    let len = package.metadata().ok()?.len();
    if len > ENGINE_MAX_BYTES {
        return None;
    }
    let pkg_hash = digest_reader(&mut package).ok()?;
    if !pkg_hash.eq_ignore_ascii_case(ENGINE_SHA256) {
        return None;
    }
    package.seek(SeekFrom::Start(0)).ok()?;
    let mut archive = zip::ZipArchive::new(package).ok()?;
    let mut trusted: HashMap<String, String> = HashMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).ok()?;
        let full_name = entry.name().to_string();
        if !is_engine_entry(&full_name) {
            continue;
        }
        let name = zip_entry_name(&full_name).to_string();
        let key = name.to_ascii_lowercase();
        if trusted.contains_key(&key) {
            return None;
        }
        let h = digest_reader(&mut entry).ok()?;
        trusted.insert(key, h);
    }
    if !ENGINE_FILES
        .iter()
        .all(|f| trusted.contains_key(&f.to_ascii_lowercase()))
    {
        return None;
    }
    *cache = Some(trusted.clone());
    Some(trusted)
}

fn engine_installed_cached(allow_cache: bool) -> bool {
    let Some(expected) = engine_hashes() else {
        return false;
    };
    let dir = engine_dir();
    if !dir.is_dir() || file_util::is_reparse_point(&dir) {
        return false;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    if files.len() != expected.len() {
        return false;
    }
    expected
        .iter()
        .all(|(name, hash)| matches_file(&dir.join(name), hash, None, ENGINE_MAX_BYTES, allow_cache))
}

fn engine_installed() -> bool {
    engine_installed_cached(true)
}

fn missing_bytes(model: &Model) -> i64 {
    (if engine_installed() { 0 } else { ENGINE_BYTES })
        + (if model_installed(model) { 0 } else { model.bytes })
        + (if vad_installed() { 0 } else { VAD_BYTES })
}

fn installed(model: &Model) -> bool {
    engine_installed() && model_installed(model) && vad_installed()
}

fn installed_fresh(model: &Model) -> bool {
    engine_installed_cached(false)
        && model_installed_cached(model, false)
        && vad_installed_cached(false)
}

fn unknown_model() -> Value {
    json!({ "ok": false, "message": locales::message("editor.unknownSpeechModel", &[]) })
}

pub fn status(model_id: &str) -> Value {
    let Some(model) = find_model(model_id) else {
        return unknown_model();
    };
    // read queue state under gate(), then verify model files outside gate() so /speech/status never stalls /speech/job or /speech/cancel
    let (queued, active, total, saved_err) = {
        let st = gate().lock().unwrap_or_else(|e| e.into_inner());
        let queued = st.queued.contains(model.id);
        let total = INSTALL_TOTAL.load(Ordering::Relaxed);
        let active = st.installing.as_deref() == Some(model.id) && total > 0;
        let saved_err = st.install_errors.get(model.id).cloned();
        (queued, active, total, saved_err)
    };
    let missing = if queued {
        if active {
            total
        } else {
            ENGINE_BYTES + model.bytes + VAD_BYTES
        }
    } else {
        missing_bytes(model)
    };
    let is_installed = missing == 0;
    let error = if queued || is_installed {
        Value::Null
    } else {
        saved_err.map(Value::String).unwrap_or(Value::Null)
    };
    let percent = if active {
        (INSTALL_DONE.load(Ordering::Relaxed) * 100 / total).clamp(0, 99) as i32
    } else {
        0
    };
    json!({
        "ok": true,
        "installed": is_installed,
        "installing": queued,
        "percent": percent,
        "error": error,
        "downloadMb": (missing as f64 / 1_048_576.0).round_ties_even() as i32,
    })
}

// asking again for a model that is downloading or waiting its turn only reports on it
pub fn start_install(model_id: &str) -> Value {
    let Some(model) = find_model(model_id) else {
        return unknown_model();
    };
    let already = installed(model);
    if !already {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        if !st.queued.contains(model.id) {
            st.queued.insert(model.id.to_string());
            st.install_errors.remove(model.id);
            st.install_queue.push_back(model);
            if !st.install_worker_running {
                st.install_worker_running = true;
                std::thread::spawn(install_worker_loop);
            }
        }
    }
    status(model_id)
}

fn install_worker_loop() {
    struct InstallWorkerGuard;
    impl Drop for InstallWorkerGuard {
        fn drop(&mut self) {
            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
            st.install_worker_running = false;
            st.installing = None;
        }
    }
    let _guard = InstallWorkerGuard;
    struct InstallItemGuard(&'static str, bool);
    impl Drop for InstallItemGuard {
        fn drop(&mut self) {
            if !self.1 {
                let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
                st.installing = None;
                st.queued.remove(self.0);
                st.install_errors
                    .entry(self.0.to_string())
                    .or_insert_with(|| "internal error".into());
            }
        }
    }
    loop {
        let next = {
            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
            match st.install_queue.pop_front() {
                Some(m) => m,
                None => return,
            }
        };
        let mut item_guard = InstallItemGuard(next.id, false);
        // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| install_model(next))).is_err() {
            log::write_crash_report("speech_install", "speech model installer panicked", false);
            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
            st.installing = None;
            st.queued.remove(next.id);
            st.install_errors
                .insert(next.id.to_string(), "internal error".into());
        }
        item_guard.1 = true;
    }
}

fn install_model(model: &Model) {
    let root = speech_root();
    let staging = root.join(format!("staging-{}", Uuid::new_v4().simple()));

    let res = (|| -> Result<(), String> {
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        {
            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
            st.installing = Some(model.id.to_string());
            INSTALL_DONE.store(0, Ordering::Relaxed);
            INSTALL_TOTAL.store(missing_bytes(model), Ordering::Relaxed);
        }
        fs::create_dir_all(&staging).map_err(|e| e.to_string())?;

        if !engine_installed() {
            let archive = engine_archive();
            let mut zip_path = archive.clone();
            if !matches_file(&zip_path, ENGINE_SHA256, None, ENGINE_MAX_BYTES, false) {
                zip_path = staging.join("engine.zip");
                download_file(ENGINE_URL, &zip_path, ENGINE_MAX_BYTES, ENGINE_SHA256)?;
            }
            let unpacked = staging.join("engine");
            fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
            {
                let mut package = File::open(&zip_path).map_err(|e| e.to_string())?;
                let len = package.metadata().map_err(|e| e.to_string())?.len();
                let hash = digest_reader(&mut package).map_err(|e| e.to_string())?;
                if len > ENGINE_MAX_BYTES || !hash.eq_ignore_ascii_case(ENGINE_SHA256) {
                    return Err(locales::message("editor.theDownloadedFileDidNotMatch", &[]));
                }
                package.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                let mut zip_arch = zip::ZipArchive::new(package).map_err(|e| e.to_string())?;
                for i in 0..zip_arch.len() {
                    let mut entry = zip_arch.by_index(i).map_err(|e| e.to_string())?;
                    let full_name = entry.name().to_string();
                    if !is_engine_entry(&full_name) {
                        continue;
                    }
                    let out_path = unpacked.join(zip_entry_name(&full_name));
                    let mut out = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&out_path)
                        .map_err(|e| e.to_string())?;
                    std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
                    out.flush().map_err(|e| e.to_string())?;
                }
            }
            if ENGINE_FILES.iter().any(|f| !unpacked.join(f).is_file()) {
                return Err(locales::message("editor.theSpeechEngineDownloadIsMissing", &[]));
            }
            transcribe_slot().acquire();
            let swap_res = (|| -> Result<(), String> {
                let target_dir = engine_dir();
                if target_dir.exists() {
                    fs::remove_dir_all(&target_dir).map_err(|e| e.to_string())?;
                }
                fs::rename(&unpacked, &target_dir).map_err(|e| e.to_string())?;
                if zip_path != archive {
                    win32::move_file_replace(&zip_path, &archive).map_err(|e| e.to_string())?;
                }
                Ok(())
            })();
            transcribe_slot().release();
            swap_res?;
        }

        if !model_installed(model) {
            let downloaded = staging.join(model.name);
            download_file(&model.url(), &downloaded, model.bytes as u64, model.sha256)?;
            let target = model_path(model);
            if target.exists() {
                fs::remove_file(&target).map_err(|e| e.to_string())?;
            }
            fs::rename(&downloaded, &target).map_err(|e| e.to_string())?;
        }

        if !vad_installed() {
            let vad_dl = staging.join(VAD_NAME);
            download_file(VAD_URL, &vad_dl, VAD_BYTES as u64, VAD_SHA256)?;
            let target = vad_path();
            if target.exists() {
                fs::remove_file(&target).map_err(|e| e.to_string())?;
            }
            fs::rename(&vad_dl, &target).map_err(|e| e.to_string())?;
        }

        let retired = root.join(RETIRED_MODEL_NAME);
        if retired.is_file() {
            let _ = fs::remove_file(&retired);
        }
        log::write(&format!("Speech: engine {ENGINE_TAG} and {} installed", model.name));
        Ok(())
    })();

    if let Err(err) = res {
        log::write(&format!("Speech install of {} failed: {err}", model.name));
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        st.install_errors.insert(model.id.to_string(), err);
    }

    {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        st.queued.remove(model.id);
        st.installing = None;
        INSTALL_TOTAL.store(0, Ordering::Relaxed);
    }
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
}

// https only, bounded by max_bytes, verified by sha-256 against pinned hashes
fn download_file(url: &str, dest: &Path, max_bytes: u64, sha256: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(locales::message("editor.theDownloadLeftHttps", &[]));
    }
    let mut prev = 0u64;
    let (status, total) = match winhttp::download_to_file(
        url,
        dest,
        &[],
        30_000,
        max_bytes,
        |cum| {
            let delta = cum.saturating_sub(prev);
            prev = cum;
            INSTALL_DONE.fetch_add(delta as i64, Ordering::Relaxed);
        },
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let lower = e.to_ascii_lowercase();
            if lower.contains("exceeded limit") {
                return Err(locales::message("editor.theDownloadIsLargerThanExpected", &[]));
            }
            if lower.contains("timeout") || lower.contains("timed out") {
                return Err(locales::message("editor.speechModelTimedOut", &[]));
            }
            if lower.contains("secure") || lower.contains("tls") || lower.contains("ssl") || lower.contains("cert") {
                return Err(locales::message("editor.speechModelNoSecureConnection", &[]));
            }
            return Err(locales::message("editor.speechModelCouldNotConnect", &[]));
        }
    };
    if !(200..300).contains(&status) {
        return Err(locales::message(
            "editor.speechModelServerHttp",
            &[("status", status.to_string())],
        ));
    }
    if total > max_bytes {
        return Err(locales::message("editor.theDownloadIsLargerThanExpected", &[]));
    }
    let file = File::open(dest).map_err(|e| e.to_string())?;
    let actual = digest_reader(file).map_err(|e| e.to_string())?;
    if !actual.eq_ignore_ascii_case(sha256) {
        return Err(locales::message("editor.theDownloadedFileDidNotMatch", &[]));
    }
    Ok(())
}

// listens to selected audio streams of a clip from start to end and returns word timings in clip seconds
pub fn start_transcribe(
    clip_name: &str,
    start: f64,
    end: f64,
    tracks: Vec<i32>,
    language: &str,
    model_id: &str,
) -> Value {
    start_transcribe_with(
        clip_name,
        start,
        end,
        tracks,
        language,
        model_id,
        installed,
        installed_fresh,
        |name| file_util::resolve_safe_clip_path(name, None).map(|s| s.full),
        file_util::file_version,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_transcribe_with<FC, FF, RC, FV>(
    clip_name: &str,
    start: f64,
    end: f64,
    tracks: Vec<i32>,
    language: &str,
    model_id: &str,
    fast_check: FC,
    fresh_check: FF,
    resolve_clip: RC,
    version_fn: FV,
) -> Value
where
    FC: FnOnce(&Model) -> bool,
    FF: FnOnce(&Model) -> bool + Send + 'static,
    RC: FnOnce(&str) -> Option<PathBuf>,
    FV: FnOnce(&Path) -> Option<String>,
{
    let Some(model) = find_model(model_id) else {
        return unknown_model();
    };
    if !fast_check(model) {
        return json!({ "ok": false, "message": locales::message("editor.autoSubtitlesAreNotSetUp", &[]) });
    }
    if !is_language(language) {
        return json!({ "ok": false, "message": locales::message("common.unknownLanguage", &[]) });
    }
    let Some(clip_path) = resolve_clip(clip_name) else {
        return json!({ "ok": false, "message": locales::message("editor.theClipWasNotFound", &[]) });
    };
    if !clip_path.is_file() {
        return json!({ "ok": false, "message": locales::message("editor.theClipWasNotFound", &[]) });
    }
    let Some(source_version) = version_fn(&clip_path) else {
        return json!({ "ok": false, "message": locales::message("storage.theSelectedClipChangedSelectIt", &[]) });
    };
    if !end.is_finite() || !start.is_finite() || end <= start || start < 0.0 || end - start > 3.0 * 60.0 * 60.0 {
        return json!({ "ok": false, "message": locales::message("editor.nothingToListenToInThat", &[]) });
    }
    let distinct: HashSet<i32> = tracks.iter().copied().collect();
    // stream 0 is the mix of all others so it is only ever listened to alone
    if tracks.is_empty()
        || tracks.len() > limits::AUDIO_ROWS_MAX
        || tracks.iter().any(|&t| !(0..=31).contains(&t))
        || distinct.len() != tracks.len()
        || (tracks.contains(&0) && tracks.len() > 1)
    {
        return json!({ "ok": false, "message": locales::message("editor.thoseAudioTracksCannotBeListened", &[]) });
    }

    let id = Uuid::new_v4().simple().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        st.jobs.retain(|_, j| {
            j.finished_at
                .is_none_or(|t| now.saturating_duration_since(t) <= Duration::from_secs(600))
        });
        st.jobs.insert(
            id.clone(),
            SpeechJob {
                state: "queued".into(),
                percent: 0,
                error: None,
                language: None,
                warning: None,
                words: None,
                alternatives: None,
                cancel: cancel.clone(),
                finished_at: None,
            },
        );
    }

    let job_id = id.clone();
    let lang = language.to_string();
    std::thread::spawn(move || {
        run_job_with(
            &job_id,
            &cancel,
            &clip_path,
            &source_version,
            start,
            end,
            &tracks,
            &lang,
            model,
            fresh_check,
        );
    });
    json!({ "ok": true, "id": id })
}

pub fn job_status(id: &str) -> Value {
    let st = gate().lock().unwrap_or_else(|e| e.into_inner());
    let Some(job) = st.jobs.get(id) else {
        return json!({ "ok": false, "message": locales::message("editor.unknownJob", &[]) });
    };
    let done = job.state == "done";
    json!({
        "ok": true,
        "state": job.state,
        "percent": job.percent,
        "message": job.error,
        "warning": job.warning,
        "language": job.language,
        "words": if done { job.words.as_ref().map(|w| Value::Array(w.clone())).unwrap_or(Value::Null) } else { Value::Null },
        "alternatives": if done { job.alternatives.clone().unwrap_or(Value::Null) } else { Value::Null },
    })
}

pub fn cancel(id: &str) -> Value {
    let st = gate().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = st.jobs.get(id)
        && job.state != "done"
        && job.state != "error"
    {
        job.cancel.store(true, Ordering::Relaxed);
    }
    json!({ "ok": true })
}

fn set_job_state(job_id: &str, state: &str) {
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = st.jobs.get_mut(job_id) {
        job.state = state.to_string();
    }
}

fn finish_job(job_id: &str, state: &str, error: Option<String>) {
    let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = st.jobs.get_mut(job_id) {
        job.state = state.to_string();
        job.error = error;
        job.finished_at = Some(Instant::now());
    }
}

#[allow(clippy::too_many_arguments)]
fn run_job_with<FF>(
    job_id: &str,
    cancel: &Arc<AtomicBool>,
    clip_path: &Path,
    source_version: &str,
    start: f64,
    end: f64,
    tracks: &[i32],
    language: &str,
    model: &Model,
    fresh_check: FF,
) where
    FF: FnOnce(&Model) -> bool,
{
    if !fresh_check(model) {
        finish_job(
            job_id,
            "error",
            Some(locales::message("editor.autoSubtitlesAreNotSetUp", &[])),
        );
        return;
    }
    let work = constants::scratch_dir().join(format!("speech-{job_id}"));
    // one at a time: two at once would share the processor and take twice as long
    if !transcribe_slot().acquire_cancellable(cancel) {
        finish_job(job_id, "error", Some("Cancelled".into()));
        return;
    }

    struct RunJobGuard<'a> {
        job_id: &'a str,
        work: &'a Path,
        finished: bool,
    }
    impl Drop for RunJobGuard<'_> {
        fn drop(&mut self) {
            if !self.finished {
                finish_job(self.job_id, "error", Some("internal error".into()));
            }
            transcribe_slot().release();
            if self.work.exists() {
                let _ = fs::remove_dir_all(self.work);
            }
        }
    }
    let mut job_guard = RunJobGuard {
        job_id,
        work: &work,
        finished: false,
    };

    let res_fn = || -> Result<(), String> {
        if !installed(model) {
            return Err(locales::message("editor.autoSubtitlesAreNotSetUp", &[]));
        }
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        set_job_state(job_id, "preparing");

        let wav = work.join("audio.wav");
        let ffmpeg = compression::ffmpeg_exe()
            .filter(|p| p.is_file())
            .ok_or_else(|| locales::message("editor.theVideoToolsAreMissingRun", &[]))?;
        let ffmpeg_str = ffmpeg.to_string_lossy().to_string();
        let clip_str = clip_path.to_string_lossy().to_string();
        let wav_str = wav.to_string_lossy().to_string();
        let start_s = file_util::fmt_num(start, 3);
        let dur_s = file_util::fmt_num(end - start, 3);

        let mut extract_owned: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-ss".into(),
            start_s,
            "-i".into(),
            clip_str,
            "-t".into(),
            dur_s,
        ];
        // several tracks are summed rather than averaged so a voice on one keeps its level
        if tracks.len() == 1 {
            extract_owned.extend(["-map".into(), format!("0:a:{}", tracks[0])]);
        } else {
            let inputs: String = tracks.iter().map(|t| format!("[0:a:{t}]")).collect();
            extract_owned.extend([
                "-filter_complex".into(),
                format!("{inputs}amix=inputs={}:duration=longest:normalize=0[voices]", tracks.len()),
                "-map".into(),
                "[voices]".into(),
            ]);
        }
        extract_owned.extend([
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "16000".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
            "-y".into(),
            wav_str,
        ]);
        let extract_refs: Vec<&str> = extract_owned.iter().map(String::as_str).collect();

        let extracted = {
            let _reader = job_coordinator::read_source(clip_path);
            // hold a read-only handle sharing only reads (FILE_SHARE_READ = 1) so no writer can replace or modify the clip while ffmpeg extracts audio
            let _source_lock = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(clip_path)
                .map_err(|e| e.to_string())?;
            if file_util::file_version(clip_path).as_deref() != Some(source_version) {
                return Err(locales::message("storage.theSelectedClipChangedSelectIt", &[]));
            }
            compression::invoke_native_capture(
                &ffmpeg_str,
                &extract_refs,
                Some(cancel),
                10 * 60 * 1000,
                true,
                None,
            )?
        };
        if extracted.exit_code != 0 || !wav.is_file() {
            return Err(locales::message("editor.theAudioOfTheClipCould", &[]));
        }

        set_job_state(job_id, "listening");
        let procs = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let threads = (procs / 2).clamp(1, 8);
        let joined = work.join("speech.wav");
        let timings = join_speech(job_id, cancel, &wav, &joined, threads)?;
        if timings.count() == 0 {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".into());
            }
            {
                let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(job) = st.jobs.get_mut(job_id) {
                    job.words = Some(Vec::new());
                    job.percent = 100;
                }
            }
            finish_job(job_id, "done", None);
            return Ok(());
        }

        let out_base = work.join("words");
        let args = vec![
            "-m".into(),
            model_path(model).to_string_lossy().into_owned(),
            "-f".into(),
            joined.to_string_lossy().into_owned(),
            "-l".into(),
            language.to_string(),
            "-t".into(),
            threads.to_string(),
            "-ojf".into(),
            "-of".into(),
            out_base.to_string_lossy().into_owned(),
            "-pp".into(),
            "-sns".into(),
            "-mc".into(),
            "0".into(),
            "-bs".into(),
            "5".into(),
            "-bo".into(),
            "5".into(),
            "-nfa".into(),
            "-dtw".into(),
            model.dtw.to_string(),
        ];
        run_tool(job_id, cancel, &engine_exe(), &args, end - start)?;

        let json_path = work.join("words.json");
        let meta = fs::metadata(&json_path)
            .map_err(|_| locales::message("editor.theSpeechEngineGaveNoResult", &[]))?;
        if meta.len() > 32 * 1024 * 1024 {
            return Err(locales::message("editor.theSpeechEngineResultIsToo", &[]));
        }
        let raw_json = fs::read_to_string(&json_path).map_err(|e| e.to_string())?;
        let data: Value = serde_json::from_str(&raw_json).map_err(|e| e.to_string())?;
        let transcript = SpeechTranscript::parse(&data, start, end, &timings)?;
        let heard = data
            .get("result")
            .and_then(|r| r.get("language"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let alts = if !transcript.unsure_text.is_empty() {
            set_job_state(job_id, "checking");
            let alt_lang = heard
                .as_deref()
                .filter(|h| is_language(h))
                .unwrap_or(language);
            alternatives(
                job_id,
                cancel,
                &wav,
                alt_lang,
                model,
                &timings,
                &transcript.unsure_text,
                &work,
                threads,
            )?
        } else {
            None
        };

        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        {
            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = st.jobs.get_mut(job_id) {
                job.words = Some(transcript.words);
                job.alternatives = alts;
                job.warning = transcript.warning;
                job.language = heard;
                job.percent = 100;
            }
        }
        finish_job(job_id, "done", None);
        Ok(())
    };
    // catch_unwind only fires in dev/test builds; release/dist builds use panic = "abort"
    let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(res_fn)) {
        Ok(r) => r,
        Err(_) => {
            log::write_crash_report("speech_transcribe", "speech transcribe worker panicked", false);
            Err("internal error".into())
        }
    };

    if let Err(err) = res {
        if cancel.load(Ordering::Relaxed) || err == "Cancelled" {
            finish_job(job_id, "error", Some("Cancelled".into()));
        } else {
            log::write(&format!("Speech transcribe failed: {err}"));
            finish_job(job_id, "error", Some(err));
        }
    }
    job_guard.finished = true;
}

// second listen on unsure stretches combined into one file so the model loads once
#[allow(clippy::too_many_arguments)]
fn alternatives(
    job_id: &str,
    cancel: &Arc<AtomicBool>,
    wav: &Path,
    language: &str,
    model: &Model,
    timings: &SpeechTimings,
    unsure: &BTreeMap<usize, String>,
    work: &Path,
    threads: usize,
) -> Result<Option<Value>, String> {
    let stretches: Vec<usize> = unsure.keys().copied().take(MAX_ALTERNATIVE_RANGES).collect();
    let mut asked: Vec<[f64; 2]> = Vec::with_capacity(stretches.len());
    for &index in &stretches {
        let (from, to) = timings.source_range(index)?;
        asked.push([from - ALTERNATIVE_PAD, to + ALTERNATIVE_PAD]);
    }
    let unsure_wav = work.join("unsure.wav");
    let pieces = write_pieces(wav, &unsure_wav, &asked, ALTERNATIVE_GAP)?;
    if pieces.iter().all(Option::is_none) {
        return Ok(None);
    }
    let mut heard: HashMap<usize, Vec<String>> = stretches
        .iter()
        .map(|&idx| (idx, Vec::new()))
        .collect();
    let mut passes: Vec<(&Model, &[&str])> = vec![(model, &["-tp", "0.4", "-bo", "5"])];
    if let Some(other) = MODELS.iter().find(|m| m.id != model.id && model_installed(m)) {
        passes.push((other, &["-bs", "5", "-bo", "5"]));
    }

    for (p, (pass_model, extra)) in passes.into_iter().enumerate() {
        let out_base = work.join(format!("unsure{p}"));
        let mut args = vec![
            "-m".into(),
            model_path(pass_model).to_string_lossy().into_owned(),
            "-f".into(),
            unsure_wav.to_string_lossy().into_owned(),
            "-l".into(),
            language.to_string(),
            "-t".into(),
            threads.to_string(),
            "-ml".into(),
            "1".into(),
            "-sow".into(),
            "-ojf".into(),
            "-of".into(),
            out_base.to_string_lossy().into_owned(),
            "-sns".into(),
            "-mc".into(),
            "0".into(),
        ];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        run_tool(job_id, cancel, &engine_exe(), &args, 0.0)?;

        let json_path = work.join(format!("unsure{p}.json"));
        let len = fs::metadata(&json_path).map(|m| m.len()).unwrap_or(u64::MAX);
        if !json_path.is_file() || len > 4 * 1024 * 1024 {
            return Err(locales::message("editor.theSpeechEngineGaveNoResult2", &[]));
        }
        let raw = fs::read_to_string(&json_path).map_err(|e| e.to_string())?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let mut texts: Vec<Option<String>> = vec![None; stretches.len()];
        if let Some(segs) = parsed.get("transcription").and_then(Value::as_array) {
            for seg in segs {
                let text = seg
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let from = seg
                    .get("offsets")
                    .and_then(|o| o.get("from"))
                    .and_then(Value::as_f64)
                    .unwrap_or(-1.0)
                    / 1000.0;
                let to = seg
                    .get("offsets")
                    .and_then(|o| o.get("to"))
                    .and_then(Value::as_f64)
                    .unwrap_or(-1.0)
                    / 1000.0;
                if text.is_empty()
                    || from < 0.0
                    || to < from
                    || (text.starts_with('[') && text.ends_with(']'))
                {
                    continue;
                }
                let middle = (from + to) / 2.0;
                for (i, piece) in pieces.iter().enumerate() {
                    if let Some(p_bounds) = piece
                        && middle >= p_bounds[2]
                        && middle < p_bounds[3]
                    {
                        match texts[i] {
                            Some(ref mut s) => {
                                s.push(' ');
                                s.push_str(text);
                            }
                            None => texts[i] = Some(text.to_string()),
                        }
                    }
                }
            }
        }
        for (i, txt) in texts.into_iter().enumerate() {
            if let Some(t) = txt
                && !t.trim().is_empty()
                && let Some(slot) = heard.get_mut(&stretches[i])
            {
                slot.push(t);
            }
        }
    }

    let mut result = Map::new();
    for index in stretches {
        let mut seen = HashSet::new();
        if let Some(orig) = unsure.get(&index) {
            seen.insert(plain(orig));
        }
        let mut offers: Vec<Value> = Vec::new();
        if let Some(list) = heard.get(&index) {
            for text in list {
                let norm = plain(text);
                if offers.len() < MAX_ALTERNATIVES && !norm.is_empty() && seen.insert(norm) {
                    let capped: String = text.chars().take(300).collect();
                    offers.push(Value::String(capped));
                }
            }
        }
        result.insert((index + 1).to_string(), Value::Array(offers));
    }
    Ok(Some(Value::Object(result)))
}

fn join_speech(
    job_id: &str,
    cancel: &Arc<AtomicBool>,
    wav: &Path,
    joined: &Path,
    threads: usize,
) -> Result<SpeechTimings, String> {
    let args = vec![
        "-f".into(),
        wav.to_string_lossy().into_owned(),
        "-vm".into(),
        vad_path().to_string_lossy().into_owned(),
        "-t".into(),
        threads.to_string(),
        "-vsd".into(),
        "300".into(),
        "-vp".into(),
        "200".into(),
        "-vmsd".into(),
        "30".into(),
        "-np".into(),
    ];
    let found = run_tool(job_id, cancel, &detector_exe(), &args, 0.0)?;
    let length = {
        let mut file = File::open(wav).map_err(|e| e.to_string())?;
        let (_, bytes) = find_pcm(&mut file)?;
        bytes as f64 / 2.0 / PCM_RATE as f64
    };
    let mut pieces: Vec<[f64; 2]> = Vec::new();
    for line in found.split('\n') {
        let Some(caps) = detected_speech_re().captures(line.trim()) else {
            continue;
        };
        // the detector writes centiseconds
        let from = (caps[1].parse::<f64>().unwrap_or(0.0) / 100.0).max(0.0);
        let to = (caps[2].parse::<f64>().unwrap_or(0.0) / 100.0).min(length);
        if to <= from {
            continue;
        }
        if let Some(last) = pieces.last_mut() {
            if from < last[0] {
                return Err(locales::message("editor.theSpeechDetectorReturnedSpeechOut", &[]));
            }
            if from - last[1] < SPEECH_JOIN_GAP {
                last[1] = last[1].max(to);
                continue;
            }
        }
        pieces.push([from, to]);
    }
    let mut timings = SpeechTimings::new();
    if pieces.is_empty() {
        return Ok(timings);
    }
    for p in write_pieces(wav, joined, &pieces, SPEECH_GAP)?.into_iter().flatten() {
        timings.add(p[0], p[1], p[2], p[3])?;
    }
    Ok(timings)
}

fn read_u16_le<R: Read>(r: &mut R) -> Result<u16, String> {
    let mut b = [0u8; 2];
    r.read_exact(&mut b).map_err(|_| locales::message("editor.theClipAudioCouldNotBe", &[]))?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32, String> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).map_err(|_| locales::message("editor.theClipAudioCouldNotBe", &[]))?;
    Ok(u32::from_le_bytes(b))
}

// locates the pcm data chunk of a 16 khz mono 16-bit wav file
fn find_pcm(file: &mut File) -> Result<(u64, u64), String> {
    let bad = || locales::message("editor.theClipAudioCouldNotBe", &[]);
    let file_len = file.metadata().map_err(|_| bad())?.len();
    file.seek(SeekFrom::Start(0)).map_err(|_| bad())?;
    let mut header = [0u8; 12];
    if file_len < 12 || file.read_exact(&mut header).is_err() {
        return Err(bad());
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return Err(bad());
    }
    let mut format_ok = false;
    loop {
        let pos = file.stream_position().map_err(|_| bad())?;
        if pos + 8 > file_len {
            break;
        }
        let mut id = [0u8; 4];
        file.read_exact(&mut id).map_err(|_| bad())?;
        let mut size = read_u32_le(file)? as u64;
        let body = pos + 8;
        if body + size > file_len {
            size = file_len - body;
        }
        if &id == b"fmt " && size >= 16 {
            let kind = read_u16_le(file)?;
            let channels = read_u16_le(file)?;
            let rate = read_u32_le(file)? as i32;
            let _byte_rate = read_u32_le(file)?;
            let _block_align = read_u16_le(file)?;
            let bits = read_u16_le(file)?;
            format_ok = kind == 1 && channels == 1 && rate == PCM_RATE && bits == 16;
        }
        if &id == b"data" {
            if !format_ok {
                break;
            }
            return Ok((body, size & !1u64));
        }
        let next = body + size + (size & 1);
        file.seek(SeekFrom::Start(next)).map_err(|_| bad())?;
    }
    Err(bad())
}

// streams selected ranges from source wav into target wav separated by gap seconds of silence
fn write_pieces(
    source: &Path,
    target: &Path,
    pieces: &[[f64; 2]],
    gap: f64,
) -> Result<Vec<Option<[f64; 4]>>, String> {
    let mut placed: Vec<Option<[f64; 4]>> = Vec::with_capacity(pieces.len());
    let mut buf = vec![0u8; 64 * 1024];
    let silence = vec![0u8; ((gap * PCM_RATE as f64) as usize) * 2];

    let mut input = File::open(source).map_err(|e| e.to_string())?;
    let (offset, length) = find_pcm(&mut input)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|e| e.to_string())?;

    // placeholder sizes filled in once all samples are written
    output.write_all(b"RIFF").map_err(|e| e.to_string())?;
    output.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(b"WAVEfmt ").map_err(|e| e.to_string())?;
    output.write_all(&16u32.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&1u16.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&(PCM_RATE as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&((PCM_RATE * 2) as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&2u16.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(&16u16.to_le_bytes()).map_err(|e| e.to_string())?;
    output.write_all(b"data").map_err(|e| e.to_string())?;
    output.write_all(&0u32.to_le_bytes()).map_err(|e| e.to_string())?;

    let mut written = 0u64;
    for piece in pieces {
        let a = ((piece[0] * PCM_RATE as f64) as i64).max(0) as u64 * 2;
        let b_raw = ((piece[1] * PCM_RATE as f64) as i64).max(0) as u64 * 2;
        let b = b_raw.min(length);
        if b <= a {
            placed.push(None);
            continue;
        }
        if written > 0 {
            output.write_all(&silence).map_err(|e| e.to_string())?;
            written += silence.len() as u64;
        }
        let at = written as f64 / 2.0 / PCM_RATE as f64;
        input.seek(SeekFrom::Start(offset + a)).map_err(|e| e.to_string())?;
        let mut left = b - a;
        while left > 0 {
            let chunk = (buf.len() as u64).min(left) as usize;
            let n = input.read(&mut buf[..chunk]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(locales::message("editor.theClipAudioEndedEarly", &[]));
            }
            output.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            left -= n as u64;
            written += n as u64;
        }
        placed.push(Some([
            a as f64 / 2.0 / PCM_RATE as f64,
            b as f64 / 2.0 / PCM_RATE as f64,
            at,
            written as f64 / 2.0 / PCM_RATE as f64,
        ]));
    }

    if written > (i32::MAX as u64) - 36 {
        return Err(locales::message("editor.theAudioIsTooLong", &[]));
    }
    output.seek(SeekFrom::Start(4)).map_err(|e| e.to_string())?;
    output
        .write_all(&((36 + written) as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    output.seek(SeekFrom::Start(40)).map_err(|e| e.to_string())?;
    output
        .write_all(&(written as u32).to_le_bytes())
        .map_err(|e| e.to_string())?;
    output.flush().map_err(|e| e.to_string())?;
    Ok(placed)
}

// two guesses count as the same when they differ only in case, spacing and punctuation
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

// runs whisper-cli or silero detector at below normal priority with progress parsing and deadline enforcement
fn run_tool(
    job_id: &str,
    cancel: &Arc<AtomicBool>,
    exe: &Path,
    args: &[String],
    audio_seconds: f64,
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let mut child = Command::new(exe)
        .args(args)
        .current_dir(engine_dir())
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    let killer = ChildKiller::from_child(&child);
    let done = Arc::new(AtomicBool::new(false));
    let _done_guard = DoneGuard(done.clone());
    let timed_out = Arc::new(AtomicBool::new(false));
    let done_w = done.clone();
    let timed_w = timed_out.clone();
    let cancel_w = cancel.clone();
    let killer_w = killer.clone();
    let limit = Duration::from_secs(30 * 60 + audio_seconds.max(0.0) as u64);

    let watchdog = std::thread::spawn(move || {
        let start = Instant::now();
        while !done_w.load(Ordering::Acquire) {
            if cancel_w.load(Ordering::Relaxed) {
                killer_w.kill();
                break;
            }
            if start.elapsed() >= limit {
                timed_w.store(true, Ordering::Relaxed);
                killer_w.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });

    let stdout_pipe = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_string(&mut s);
        }
        s
    });

    let mut tail = String::new();
    if let Some(stderr_pipe) = child.stderr.take() {
        let mut br = BufReader::new(stderr_pipe);
        let mut line = String::new();
        loop {
            line.clear();
            match br.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if let Some(at) = trimmed.find("progress =") {
                        let num = trimmed[at + 10..].trim().trim_end_matches('%');
                        if let Ok(pct) = num.parse::<i32>() {
                            let mut st = gate().lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(job) = st.jobs.get_mut(job_id) {
                                job.percent = pct.clamp(0, 99);
                            }
                        }
                    } else if tail.len() < 2000 {
                        tail.push_str(trimmed);
                        tail.push('\n');
                    }
                }
            }
        }
    }

    let status_res = child.wait().map_err(|e| e.to_string());
    done.store(true, Ordering::Release);
    let _ = watchdog.join();
    let output = stdout_thread.join().unwrap_or_default();
    let status = status_res?;

    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if timed_out.load(Ordering::Relaxed) {
        return Err(locales::message("editor.theSpeechEngineTookTooLong", &[]));
    }
    let code = status.code().unwrap_or(-1);
    if code != 0 {
        log::write(&format!("Speech engine exit {code}: {tail}"));
        return Err(locales::message(
            "editor.speechEngineFailed",
            &[("code", code.to_string())],
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_entry_filter_and_plain_normalize() {
        assert!(is_engine_entry("Release/whisper-cli.exe"));
        assert!(is_engine_entry("ggml-cpu-haswell.dll"));
        assert!(!is_engine_entry("../whisper-cli.exe"));
        assert!(!is_engine_entry("readme.txt"));
        assert_eq!(plain("Hello, World!"), "helloworld");
    }

    #[test]
    fn write_and_read_pcm_pieces_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rk_speech_test_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.wav");
        let dst = dir.join("dst.wav");
        // build 1 second of 16khz mono 16-bit pcm (32000 bytes)
        let data_len = 32_000u32;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0x11);
        fs::write(&src, &wav).unwrap();

        let placed = write_pieces(&src, &dst, &[[0.1, 0.3], [0.5, 0.8]], 0.5).unwrap();
        assert_eq!(placed.len(), 2);
        let p0 = placed[0].unwrap();
        let p1 = placed[1].unwrap();
        assert!((p0[0] - 0.1).abs() < 1e-6);
        assert!((p0[1] - 0.3).abs() < 1e-6);
        assert!((p0[2] - 0.0).abs() < 1e-6);
        assert!((p0[3] - 0.2).abs() < 1e-6);
        assert!((p1[2] - 0.7).abs() < 1e-6);
        assert!((p1[3] - 1.0).abs() < 1e-6);

        let mut f = File::open(&dst).unwrap();
        let (off, len) = find_pcm(&mut f).unwrap();
        assert_eq!(off, 44);
        assert_eq!(len, 32_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_transcribe_defers_fresh_hash_off_caller_thread() {
        let dir = std::env::temp_dir().join(format!("rk_speech_perf_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let big_model = dir.join("synthetic_model.bin");
        let clip_file = dir.join("clip.mp4");
        fs::write(&clip_file, b"synthetic-mp4-header").unwrap();

        // 64 MB synthetic model file to measure SHA-256 cost
        let buf = vec![0xA5u8; 64 * 1024 * 1024];
        fs::write(&big_model, &buf).unwrap();
        drop(buf);
        let digest = digest_reader(File::open(&big_model).unwrap()).unwrap();

        // Baseline: synchronous full SHA-256 verification (allow_cache = false)
        let sync_t0 = Instant::now();
        assert!(matches_file(&big_model, &digest, Some(64 * 1024 * 1024), u64::MAX, false));
        let sync_elapsed = sync_t0.elapsed();

        // Now test start_transcribe_with: fast_check uses allow_cache = true (cached metadata hit),
        // fresh_check runs allow_cache = false with wrong hash inside background thread.
        let model_for_fast = big_model.clone();
        let digest_fast = digest.clone();
        let model_for_fresh = big_model.clone();
        let clip_for_resolve = clip_file.clone();

        let call_t0 = Instant::now();
        let res = start_transcribe_with(
            "clip.mp4",
            0.0,
            5.0,
            vec![0],
            "auto",
            "fast",
            move |_| matches_file(&model_for_fast, &digest_fast, Some(64 * 1024 * 1024), u64::MAX, true),
            move |_| matches_file(&model_for_fresh, "0000", Some(64 * 1024 * 1024), u64::MAX, false),
            move |_| Some(clip_for_resolve),
            |p| Some(format!("v-{}", p.file_name()?.to_string_lossy())),
        );
        let call_elapsed = call_t0.elapsed();
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(true));
        let id = res.get("id").and_then(Value::as_str).unwrap().to_string();
        assert!(
            call_elapsed < Duration::from_millis(15),
            "start_transcribe blocked caller thread for {call_elapsed:?} (sync hash took {sync_elapsed:?})"
        );
        eprintln!(
            "[bench] speech::start_transcribe sync_64MB_hash={:.2}ms caller_return={:.3}ms",
            sync_elapsed.as_secs_f64() * 1000.0,
            call_elapsed.as_secs_f64() * 1000.0
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let final_state = loop {
            let st = job_status(&id);
            let s = st.get("state").and_then(Value::as_str).unwrap_or("");
            if s == "error" || s == "done" {
                break st;
            }
            assert!(Instant::now() < deadline, "background fresh check timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(final_state.get("state").and_then(Value::as_str), Some("error"));
        assert_eq!(
            final_state.get("message").and_then(Value::as_str),
            Some(locales::message("editor.autoSubtitlesAreNotSetUp", &[]).as_str())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_transcribe_missing_model_fast_fails_without_spawning_fresh_check() {
        let dir = std::env::temp_dir().join(format!("rk_speech_fastfail_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let clip_file = dir.join("clip.mp4");
        fs::write(&clip_file, b"clip").unwrap();
        let fresh_called = Arc::new(AtomicBool::new(false));
        let fresh_called_c = Arc::clone(&fresh_called);

        let res = start_transcribe_with(
            "clip.mp4",
            0.0,
            5.0,
            vec![0],
            "auto",
            "fast",
            |_| false,
            move |_| {
                fresh_called_c.store(true, Ordering::SeqCst);
                true
            },
            move |_| Some(clip_file),
            |_| Some("v1".into()),
        );
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(
            res.get("message").and_then(Value::as_str),
            Some(locales::message("editor.autoSubtitlesAreNotSetUp", &[]).as_str())
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(!fresh_called.load(Ordering::SeqCst));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn matches_file_fresh_check_evicts_stale_cache_when_corrupted_with_same_len_and_mtime() {
        let dir = std::env::temp_dir().join(format!("rk_speech_evict_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let model_file = dir.join("model.bin");
        fs::write(&model_file, b"valid-model-bytes-1234").unwrap();
        let mtime = fs::metadata(&model_file).unwrap().modified().unwrap();
        let digest = digest_reader(File::open(&model_file).unwrap()).unwrap();

        assert!(matches_file(&model_file, &digest, Some(22), u64::MAX, true));

        // Corrupt contents with identical length and preserved mtime
        fs::write(&model_file, b"BAD!!-model-bytes-1234").unwrap();
        OpenOptions::new()
            .write(true)
            .open(&model_file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();

        // Fresh check detects corruption
        assert!(!matches_file(&model_file, &digest, Some(22), u64::MAX, false));
        // Cached check afterwards must NOT return stale `true`
        assert!(
            !matches_file(&model_file, &digest, Some(22), u64::MAX, true),
            "stale verified_file_cache entry survived failed fresh check"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_while_transcribe_slot_busy_transitions_to_error_without_leaking_slot() {
        let dir = std::env::temp_dir().join(format!("rk_speech_cancel_{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let clip_file = dir.join("clip.mp4");
        fs::write(&clip_file, b"clip").unwrap();

        struct SlotGuard;
        impl Drop for SlotGuard {
            fn drop(&mut self) {
                transcribe_slot().release();
            }
        }
        transcribe_slot().acquire();
        let _hold = SlotGuard;

        let res = start_transcribe_with(
            "clip.mp4",
            0.0,
            5.0,
            vec![0],
            "auto",
            "fast",
            |_| true,
            |_| true,
            move |_| Some(clip_file),
            |_| Some("v1".into()),
        );
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(true));
        let id = res.get("id").and_then(Value::as_str).unwrap().to_string();

        let _ = cancel(&id);
        let deadline = Instant::now() + Duration::from_secs(5);
        let final_state = loop {
            let st = job_status(&id);
            let s = st.get("state").and_then(Value::as_str).unwrap_or("");
            if s == "error" || s == "done" {
                break st;
            }
            assert!(Instant::now() < deadline, "cancelled job did not finish");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(final_state.get("state").and_then(Value::as_str), Some("error"));
        assert_eq!(final_state.get("message").and_then(Value::as_str), Some("Cancelled"));
        let _ = fs::remove_dir_all(&dir);
    }
}
