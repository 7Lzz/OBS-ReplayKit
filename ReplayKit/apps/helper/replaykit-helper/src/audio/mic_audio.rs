// wasapi microphone enumeration, live loopback monitor/playback and voiceover wav recorder
use crate::audio::mic_dsp::{MicChain, MicChainParams};
use crate::locales;
use crate::log;
use crate::shared_values::AUDIO_ENDPOINTS_SHARE_CABLE_NAME;
use crate::win32;
use regex::Regex;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVEFORMATEX, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::{GUID, PCWSTR};

pub const DEFAULT_MIC_ID: &str = "default";
pub const MAX_RUN_MINUTES: i32 = 2;
pub const MAX_RECORD_MINUTES: i32 = 15;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const CAPTURE_BUFFER_MS: i64 = 200;
const RENDER_BUFFER_MS: i64 = 100;
const CUSHION_MS: usize = 40;
const MAX_QUEUED_MS: usize = 250;
const IDLE_LIMIT_MS: u64 = 3000;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

#[derive(Clone, Debug)]
pub struct MicDeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MicLevel {
    pub peak: f64,
    pub gate_peak: f64,
    pub rms: f64,
}

fn endpoint_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\{0\.0\.1\.00000000\}\.\{[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}\}$")
            .unwrap()
    })
}

pub fn is_valid_mic_id(id: &str) -> bool {
    id == DEFAULT_MIC_ID || endpoint_id_re().is_match(id)
}

fn is_replaykit_cable(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(&AUDIO_ENDPOINTS_SHARE_CABLE_NAME.to_ascii_lowercase())
        || lower.starts_with("cable output")
        || lower.starts_with("cable out 16ch")
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn format_wasapi_err(hr: i32, action: &str) -> String {
    let code = hr as u32;
    let hex = format!("0x{code:08X}");
    log::write(&format!("Mic audio: could not {action}, {hex}"));
    match code {
        0x8007_0005 => locales::message("settings.micAccessBlocked", &[]),
        0x8889_000A => locales::message("settings.micDeviceExclusive", &[]),
        0x8889_0004 => locales::message("settings.micDeviceUnplugged", &[]),
        0x8889_0008 => locales::message("settings.micDeviceFormat", &[]),
        0x8007_0490 => locales::message("settings.micDeviceNotFound", &[]),
        _ => locales::message("settings.micDeviceError", &[("code", hex.clone())]),
    }
}

fn check_res<T>(res: windows::core::Result<T>, action: &str) -> Result<T, String> {
    res.map_err(|e| format_wasapi_err(e.code().0, action))
}

unsafe fn read_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut pv = unsafe { store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) }.ok()?;
    let out = unsafe {
        if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
            let pw = pv.Anonymous.Anonymous.Anonymous.pwszVal;
            if pw.is_null() { None } else { pw.to_string().ok() }
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    out
}

pub fn list_active_mics() -> Result<Vec<MicDeviceInfo>, String> {
    let _com = ComGuard::init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            check_res(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL), "list microphones")?;
        let devices = check_res(
            enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE),
            "list microphones",
        )?;
        let count = check_res(devices.GetCount(), "count microphones")?;
        let mut result = Vec::new();
        for i in 0..count {
            let Ok(device) = devices.Item(i) else {
                continue;
            };
            let Ok(pw) = device.GetId() else {
                continue;
            };
            let id = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as _));
            if id.is_empty() {
                continue;
            }
            let name = read_friendly_name(&device).unwrap_or_else(|| id.clone());
            if is_replaykit_cable(&name) {
                continue;
            }
            result.push(MicDeviceInfo { id, name });
        }
        result.sort_by_key(|a| a.name.to_ascii_lowercase());
        Ok(result)
    }
}

pub fn default_mic_name() -> Option<String> {
    let _com = ComGuard::init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eCommunications)
            .ok()?;
        read_friendly_name(&device)
    }
}

struct LevelAccum {
    peak: f32,
    gate_peak: f32,
    sum_squares: f64,
    sample_count: u64,
}

struct ReadyState {
    done: bool,
    start_error: Option<String>,
}

struct LoopbackShared {
    playback: bool,
    origin: Instant,
    params: Arc<MicChainParams>,
    stop: AtomicBool,
    running: AtomicBool,
    gain_bits: AtomicU64,
    last_touch_ms: AtomicU64,
    recorded_frames: AtomicI64,
    frames_rendered: AtomicI64,
    underruns: AtomicI64,
    end_reason: Mutex<Option<String>>,
    level: Mutex<LevelAccum>,
    ready: (Mutex<ReadyState>, Condvar),
}

impl LoopbackShared {
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn touch(&self) {
        self.last_touch_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn gain(&self) -> f64 {
        f64::from_bits(self.gain_bits.load(Ordering::Relaxed))
    }

    fn set_gain(&self, g: f64) {
        self.gain_bits.store(g.to_bits(), Ordering::Relaxed);
    }

    fn signal_ready(&self, err: Option<String>) {
        let mut g = self.ready.0.lock().unwrap_or_else(|e| e.into_inner());
        if !g.done {
            g.start_error = err;
            g.done = true;
            self.ready.1.notify_all();
        }
    }
}

pub struct MicLoopback {
    shared: Arc<LoopbackShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl MicLoopback {
    pub fn start(
        device_id: &str,
        gain: f64,
        noise_suppression: bool,
        sensitivity_db: i32,
        playback: bool,
        record_path: Option<PathBuf>,
    ) -> Result<Arc<Self>, String> {
        let origin = Instant::now();
        let params = Arc::new(MicChainParams::new(noise_suppression, sensitivity_db));
        let shared = Arc::new(LoopbackShared {
            playback,
            origin,
            params: params.clone(),
            stop: AtomicBool::new(false),
            running: AtomicBool::new(false),
            gain_bits: AtomicU64::new(gain.to_bits()),
            last_touch_ms: AtomicU64::new(0),
            recorded_frames: AtomicI64::new(0),
            frames_rendered: AtomicI64::new(0),
            underruns: AtomicI64::new(0),
            end_reason: Mutex::new(None),
            level: Mutex::new(LevelAccum {
                peak: 0.0,
                gate_peak: 0.0,
                sum_squares: 0.0,
                sample_count: 0,
            }),
            ready: (
                Mutex::new(ReadyState {
                    done: false,
                    start_error: None,
                }),
                Condvar::new(),
            ),
        });

        let dev_id = device_id.to_string();
        let sh = shared.clone();
        let handle = std::thread::Builder::new()
            .name("ReplayKit mic test".into())
            .spawn(move || run_loopback(sh, dev_id, record_path))
            .map_err(|e| locales::message("settings.microphoneTestFailedError", &[("error", e.to_string())]))?;

        let (lock, cv) = &shared.ready;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, Duration::from_millis(4000), |s| !s.done)
            .unwrap_or_else(|e| e.into_inner());
        if guard.done && guard.start_error.is_none() {
            drop(guard);
            return Ok(Arc::new(Self {
                shared,
                thread: Mutex::new(Some(handle)),
            }));
        }
        let err = guard
            .start_error
            .clone()
            .unwrap_or_else(|| locales::message("settings.micDidNotStartInTime", &[]));
        drop(guard);
        shared.stop.store(true, Ordering::Relaxed);
        // ensure the worker exits and closes any recording file before returning failure
        let _ = std::thread::Builder::new()
            .name("mic-test-cleanup".into())
            .spawn(move || {
                let _ = handle.join();
            });
        Err(err)
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Relaxed)
    }

    pub fn playback(&self) -> bool {
        self.shared.playback
    }

    pub fn gain(&self) -> f64 {
        self.shared.gain()
    }

    pub fn noise_suppression(&self) -> bool {
        self.shared.params.noise_suppression()
    }

    pub fn sensitivity_db(&self) -> i32 {
        self.shared.params.sensitivity_db()
    }

    pub fn end_reason(&self) -> Option<String> {
        self.shared.end_reason.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn frames_rendered(&self) -> i64 {
        self.shared.frames_rendered.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> i64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    pub fn recorded_seconds(&self) -> f64 {
        self.shared.recorded_frames.load(Ordering::Relaxed) as f64 / SAMPLE_RATE as f64
    }

    pub fn set_params(&self, gain: f64, noise_suppression: bool, sensitivity_db: i32) {
        self.shared.set_gain(gain);
        self.shared.params.set_noise_suppression(noise_suppression);
        self.shared.params.set_sensitivity(sensitivity_db);
        self.shared.touch();
    }

    pub fn touch(&self) {
        self.shared.touch();
    }

    pub fn read_level(&self) -> MicLevel {
        self.shared.touch();
        let mut g = self.shared.level.lock().unwrap_or_else(|e| e.into_inner());
        let rms = if g.sample_count > 0 {
            (g.sum_squares / g.sample_count as f64).sqrt()
        } else {
            0.0
        };
        let level = MicLevel {
            peak: g.peak as f64,
            gate_peak: g.gate_peak as f64,
            rms,
        };
        g.peak = 0.0;
        g.gate_peak = 0.0;
        g.sum_squares = 0.0;
        g.sample_count = 0;
        level
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle
            && h.thread().id() != std::thread::current().id()
        {
            let _ = h.join();
        }
    }
}

fn hns_from_ms(ms: i64) -> i64 {
    ms * 10_000
}

fn float_format(sample_rate: u32, channels: usize) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: channels as u16,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * (channels as u32) * 4,
        nBlockAlign: (channels as u16) * 4,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

unsafe fn open_capture_device(enumerator: &IMMDeviceEnumerator, device_id: &str) -> Result<IMMDevice, String> {
    if device_id == DEFAULT_MIC_ID {
        check_res(
            unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications) },
            "find the default microphone",
        )
    } else {
        let wide = win32::to_wide(device_id);
        check_res(
            unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) },
            "find the microphone",
        )
    }
}

fn run_loopback(shared: Arc<LoopbackShared>, device_id: String, record_path: Option<PathBuf>) {
    let _com = ComGuard::init();
    let mut record_file: Option<File> = None;

    let res = (|| -> Result<(), String> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                check_res(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL), "open the audio device")?;
            let capture_device = open_capture_device(&enumerator, &device_id)?;
            let render_device = if shared.playback {
                Some(check_res(
                    enumerator.GetDefaultAudioEndpoint(eRender, eConsole),
                    "find the playback device",
                )?)
            } else {
                None
            };

            let fmt = float_format(SAMPLE_RATE, CHANNELS);
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            let capture_client: IAudioClient =
                check_res(capture_device.Activate(CLSCTX_ALL, None), "open the audio device")?;
            check_res(
                capture_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    hns_from_ms(CAPTURE_BUFFER_MS),
                    0,
                    &fmt,
                    None,
                ),
                "open the microphone",
            )?;
            let capture: IAudioCaptureClient =
                check_res(capture_client.GetService(), "open the audio stream")?;

            let mut render_client: Option<IAudioClient> = None;
            let mut render: Option<IAudioRenderClient> = None;
            let mut render_frames = 0u32;

            if let Some(ref rd) = render_device {
                let rc: IAudioClient = check_res(rd.Activate(CLSCTX_ALL, None), "open the audio device")?;
                check_res(
                    rc.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        hns_from_ms(RENDER_BUFFER_MS),
                        0,
                        &fmt,
                        None,
                    ),
                    "open the playback device",
                )?;
                render_frames = check_res(rc.GetBufferSize(), "size the playback buffer")?;
                let r: IAudioRenderClient = check_res(rc.GetService(), "open the audio stream")?;

                // silent prefill gives the render side a cushion before the first captured packet lands
                let cushion_frames = (SAMPLE_RATE as usize * CUSHION_MS / 1000) as u32;
                let _ = check_res(r.GetBuffer(cushion_frames), "prime the playback buffer")?;
                check_res(
                    r.ReleaseBuffer(cushion_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32),
                    "prime the playback buffer",
                )?;
                render_client = Some(rc);
                render = Some(r);
            }

            if let Some(ref path) = record_path {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map_err(|e| locales::message("settings.microphoneTestFailedError", &[("error", e.to_string())]))?;
                write_wav_header(&mut f, 0)
                    .map_err(|e| locales::message("settings.microphoneTestFailedError", &[("error", e.to_string())]))?;
                record_file = Some(f);
            }

            check_res(capture_client.Start(), "start the microphone")?;
            if let Some(ref rc) = render_client {
                check_res(rc.Start(), "start playback")?;
            }

            shared.touch();
            shared.running.store(true, Ordering::Relaxed);
            shared.signal_ready(None);

            let mut chain = MicChain::new(SAMPLE_RATE, CHANNELS, shared.params.clone());
            let loop_res = loop_until_done(
                &shared,
                &mut chain,
                &capture,
                render.as_ref(),
                render_client.as_ref(),
                render_frames,
                record_file.as_mut(),
            );

            let _ = capture_client.Stop();
            if let Some(ref rc) = render_client {
                let _ = rc.Stop();
            }
            loop_res
        }
    })();

    let was_running = shared.running.swap(false, Ordering::Relaxed);
    if let Err(msg) = res {
        log::write(&format!("MicLoopback: {msg}"));
        if !was_running {
            shared.signal_ready(Some(msg));
        } else {
            *shared.end_reason.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        }
    } else {
        shared.signal_ready(None);
    }

    {
        let mut reason = shared.end_reason.lock().unwrap_or_else(|e| e.into_inner());
        if reason.is_none() {
            *reason = Some(if shared.stop.load(Ordering::Relaxed) {
                "stopped".into()
            } else {
                "ended".into()
            });
        }
    }

    if let Some(mut f) = record_file {
        let frames = shared.recorded_frames.load(Ordering::Relaxed).max(0) as u64;
        if let Err(e) = f.seek(SeekFrom::Start(0)).and_then(|_| write_wav_header(&mut f, frames)).and_then(|_| f.sync_all()) {
            log::write(&format!("MicLoopback record close: {e}"));
        }
    }
}

unsafe fn loop_until_done(
    shared: &LoopbackShared,
    chain: &mut MicChain,
    capture: &IAudioCaptureClient,
    render: Option<&IAudioRenderClient>,
    render_client: Option<&IAudioClient>,
    render_frames: u32,
    mut record: Option<&mut File>,
) -> Result<(), String> {
    let playback = render.is_some();
    let max_queued = (SAMPLE_RATE as usize * MAX_QUEUED_MS / 1000) * CHANNELS;
    let mut queue = if playback { vec![0.0f32; max_queued] } else { Vec::new() };
    let mut queued = 0usize;
    let mut scratch = vec![0.0f32; SAMPLE_RATE as usize * CHANNELS];
    let mut record_bytes: Vec<u8> = Vec::new();
    let mut applied_gain = shared.gain();
    shared.touch();
    let started_ms = shared.now_ms();

    while !shared.stop.load(Ordering::Relaxed) {
        let now = shared.now_ms();
        let last_touch = shared.last_touch_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last_touch) > IDLE_LIMIT_MS {
            *shared.end_reason.lock().unwrap_or_else(|e| e.into_inner()) = Some("idle".into());
            return Ok(());
        }
        if playback && now.saturating_sub(started_ms) > (MAX_RUN_MINUTES as u64) * 60 * 1000 {
            *shared.end_reason.lock().unwrap_or_else(|e| e.into_inner()) = Some("time limit".into());
            return Ok(());
        }
        if record.is_some() && now.saturating_sub(started_ms) > (MAX_RECORD_MINUTES as u64) * 60 * 1000 {
            *shared.end_reason.lock().unwrap_or_else(|e| e.into_inner()) = Some("time limit".into());
            return Ok(());
        }

        let target_gain = shared.gain();
        loop {
            let packet_frames = check_res(unsafe { capture.GetNextPacketSize() }, "read the microphone")?;
            if packet_frames == 0 {
                break;
            }
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut buffer_flags = 0u32;
            check_res(
                unsafe { capture.GetBuffer(&mut data_ptr, &mut frames, &mut buffer_flags, None, None) },
                "read the microphone",
            )?;
            let samples = frames as usize * CHANNELS;
            if samples > scratch.len() {
                scratch.resize(samples, 0.0);
            }
            if (buffer_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                scratch[..samples].fill(0.0);
            } else {
                let src = unsafe { std::slice::from_raw_parts(data_ptr as *const f32, samples) };
                scratch[..samples].copy_from_slice(src);
            }
            check_res(unsafe { capture.ReleaseBuffer(frames) }, "read the microphone")?;

            let (gate_peak, peak, sum_squares) =
                chain.process(&mut scratch[..samples], frames as usize, applied_gain, target_gain);
            applied_gain = target_gain;
            {
                let mut lvl = shared.level.lock().unwrap_or_else(|e| e.into_inner());
                if peak > lvl.peak {
                    lvl.peak = peak;
                }
                if gate_peak > lvl.gate_peak {
                    lvl.gate_peak = gate_peak;
                }
                lvl.sum_squares += sum_squares;
                lvl.sample_count += samples as u64;
            }

            if let Some(f) = record.as_deref_mut() {
                write_recorded(f, &mut record_bytes, &scratch[..samples], frames as usize, &shared.recorded_frames)
                    .map_err(|e| locales::message("settings.microphoneTestFailedError", &[("error", e.to_string())]))?;
            }
            if !playback {
                continue;
            }

            let add = samples.min(max_queued);
            let overflow = (queued + add).saturating_sub(max_queued);
            if overflow > 0 {
                queue.copy_within(overflow..queued, 0);
                queued -= overflow;
            }
            queue[queued..queued + add].copy_from_slice(&scratch[samples - add..samples]);
            queued += add;
        }

        if let (Some(r), Some(rc)) = (render, render_client) {
            let padding = check_res(unsafe { rc.GetCurrentPadding() }, "write playback")?;
            if padding == 0 {
                shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
            let avail = render_frames.saturating_sub(padding);
            let writable = avail.min((queued / CHANNELS) as u32);
            if writable > 0 {
                let write_samples = writable as usize * CHANNELS;
                let dest = check_res(unsafe { r.GetBuffer(writable) }, "write playback")?;
                let dst_slice = unsafe { std::slice::from_raw_parts_mut(dest as *mut f32, write_samples) };
                dst_slice.copy_from_slice(&queue[..write_samples]);
                check_res(unsafe { r.ReleaseBuffer(writable, 0) }, "write playback")?;
                queue.copy_within(write_samples..queued, 0);
                queued -= write_samples;
                shared.frames_rendered.fetch_add(writable as i64, Ordering::Relaxed);
            }
        }

        std::thread::sleep(Duration::from_millis(10));
    }

    Ok(())
}

fn write_recorded(
    file: &mut File,
    record_bytes: &mut Vec<u8>,
    samples: &[f32],
    frames: usize,
    recorded_frames: &AtomicI64,
) -> std::io::Result<()> {
    let count = frames * CHANNELS;
    if record_bytes.len() < count * 2 {
        record_bytes.resize(count * 2, 0);
    }
    for (i, &s) in samples.iter().take(count).enumerate() {
        let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i32;
        record_bytes[i * 2] = (v & 0xFF) as u8;
        record_bytes[i * 2 + 1] = ((v >> 8) & 0xFF) as u8;
    }
    file.write_all(&record_bytes[..count * 2])?;
    recorded_frames.fetch_add(frames as i64, Ordering::Relaxed);
    Ok(())
}

fn write_wav_header(file: &mut File, frames: u64) -> std::io::Result<()> {
    let data_bytes = frames * CHANNELS as u64 * 2;
    let riff_size = (36u64 + data_bytes).min(u32::MAX as u64) as u32;
    let data_size = data_bytes.min(u32::MAX as u64) as u32;
    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..16].copy_from_slice(b"WAVEfmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes());
    hdr[22..24].copy_from_slice(&(CHANNELS as u16).to_le_bytes());
    hdr[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    hdr[28..32].copy_from_slice(&(SAMPLE_RATE * CHANNELS as u32 * 2).to_le_bytes());
    hdr[32..34].copy_from_slice(&((CHANNELS as u16) * 2).to_le_bytes());
    hdr[34..36].copy_from_slice(&16u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_size.to_le_bytes());
    file.write_all(&hdr)
}

// helper kept for callers passing a Path directly
pub fn is_valid_record_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mic_ids() {
        assert!(is_valid_mic_id("default"));
        assert!(is_valid_mic_id("{0.0.1.00000000}.{12345678-abcd-ef01-2345-6789abcdef01}"));
        assert!(!is_valid_mic_id(""));
        assert!(!is_valid_mic_id("{0.0.0.00000000}.{12345678-abcd-ef01-2345-6789abcdef01}"));
        assert!(!is_valid_mic_id("not-an-id"));
    }

    #[test]
    fn filters_replaykit_cable_names() {
        assert!(is_replaykit_cable("OBS Stream Audio (VB-Audio Virtual Cable)"));
        assert!(is_replaykit_cable("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(is_replaykit_cable("CABLE Out 16ch"));
        assert!(!is_replaykit_cable("Blue Yeti Stereo Microphone"));
    }
}
