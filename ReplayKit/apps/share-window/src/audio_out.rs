// plays the share audio from the window process, since discord takes the sound of a window share from the process that owns the window: the sources obs monitors, relayed by the plugin, and the looping sound of the card while it shows; all of it goes to the device obs monitors to, so the user never hears it twice
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_SESSIONFLAGS_DISPLAY_HIDE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioRenderClient, IAudioSessionControl, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    KSAUDIO_SPEAKER_MONO, SPEAKER_BACK_CENTER, SPEAKER_BACK_LEFT, SPEAKER_BACK_RIGHT,
    SPEAKER_FRONT_CENTER, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, SPEAKER_LOW_FREQUENCY,
    SPEAKER_SIDE_LEFT, SPEAKER_SIDE_RIGHT,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects,
};
use windows::core::{GUID, PCWSTR};

use crate::log::log;
use crate::protocol::{
    AUDIO_MAX_CHANNELS, AUDIO_RING_FRAMES, AUDIO_SLOTS, DEVICE_ID_CHARS, SharedState,
};

// every stream of the window shares one session, so the windows mixer shows the window once
const SESSION_GUID: GUID = GUID::from_values(
    0x6b1d_3c5e,
    0x29f4,
    0x4f0a,
    [0x9c, 0x61, 0x3e, 0x52, 0x8a, 0x17, 0xd4, 0x90],
);
const BUFFER_DURATION: i64 = 1_000_000; // 100 ms
const DEVICE_TARGET_MS: u32 = 50;
const RING_TARGET_MS: u32 = 20;
const RING_MAX_LAG_MS: u32 = 120;
const MAX_SOUND_BYTES: usize = 100 * 1024 * 1024;
const WAVE_FORMAT_IEEE_FLOAT: u32 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u32 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_values(
    0x0000_0003,
    0x0000,
    0x0010,
    [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
);
const KSAUDIO_SPEAKER_STEREO: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT;
const KSAUDIO_SPEAKER_2POINT1: u32 = SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_LOW_FREQUENCY;
const KSAUDIO_SPEAKER_SURROUND: u32 =
    SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_FRONT_CENTER | SPEAKER_BACK_CENTER;
const KSAUDIO_SPEAKER_5POINT1: u32 = SPEAKER_FRONT_LEFT
    | SPEAKER_FRONT_RIGHT
    | SPEAKER_FRONT_CENTER
    | SPEAKER_LOW_FREQUENCY
    | SPEAKER_BACK_LEFT
    | SPEAKER_BACK_RIGHT;
const KSAUDIO_SPEAKER_7POINT1_SURROUND: u32 = KSAUDIO_SPEAKER_5POINT1 | SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT;

fn channel_mask(channels: u32) -> u32 {
    match channels {
        1 => KSAUDIO_SPEAKER_MONO,
        2 => KSAUDIO_SPEAKER_STEREO,
        3 => KSAUDIO_SPEAKER_2POINT1,
        4 => KSAUDIO_SPEAKER_SURROUND,
        5 => KSAUDIO_SPEAKER_SURROUND | SPEAKER_LOW_FREQUENCY,
        6 => KSAUDIO_SPEAKER_5POINT1,
        8 => KSAUDIO_SPEAKER_7POINT1_SURROUND,
        _ => 0,
    }
}

fn frames_for(ms: u32, rate: u32) -> u32 {
    ((rate as u64) * (ms as u64) / 1000) as u32
}

pub struct CardSound {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u32,
}

// a pcm or float wav of one to eight channels, or None when the file is missing or is not one
pub fn load_card_sound(path: &str) -> Option<CardSound> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => {
            log!("could not open the card sound {}", path);
            return None;
        }
    };
    if meta.len() < 44 || meta.len() > MAX_SOUND_BYTES as u64 {
        log!("the card sound {} has an unusable size", path);
        return None;
    }
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(_) => {
            log!("could not open the card sound {}", path);
            return None;
        }
    };
    if bytes.len() < 44 || bytes.len() > MAX_SOUND_BYTES {
        log!("the card sound {} has an unusable size", path);
        return None;
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        log!("the card sound {} is not a wav file", path);
        return None;
    }
    let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]) as u32;
    let u32_at = |at: usize| {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    };

    let mut tag = 0u32;
    let mut channels = 0u32;
    let mut rate = 0u32;
    let mut bits = 0u32;
    let mut data_slice: Option<&[u8]> = None;

    let mut at = 12usize;
    while at + 8 <= bytes.len() {
        let mut chunk = u32_at(at + 4) as usize;
        let body = at + 8;
        if chunk > bytes.len() - body {
            chunk = bytes.len() - body;
        }
        if &bytes[at..at + 4] == b"fmt " && chunk >= 16 {
            tag = u16_at(body);
            channels = u16_at(body + 2);
            rate = u32_at(body + 4);
            bits = u16_at(body + 14);
            // the extensible form names the real format in the first two bytes of its sub format
            if tag == WAVE_FORMAT_EXTENSIBLE && chunk >= 40 {
                tag = u16_at(body + 24);
            }
        } else if &bytes[at..at + 4] == b"data" {
            data_slice = Some(&bytes[body..body + chunk]);
        }
        at = body + chunk + (chunk & 1);
    }

    let usable = data_slice.is_some()
        && channels >= 1
        && (channels as usize) <= AUDIO_MAX_CHANNELS
        && channel_mask(channels) != 0
        && (8000..=192000).contains(&rate)
        && ((tag == WAVE_FORMAT_PCM && matches!(bits, 8 | 16 | 24 | 32))
            || (tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32));
    if !usable {
        log!(
            "the card sound {} has a format the share window does not play (tag {}, {} bits, {} channels, {} Hz)",
            path,
            tag,
            bits,
            channels,
            rate
        );
        return None;
    }

    let data = data_slice.unwrap();
    let sample_bytes = (bits / 8) as usize;
    let count = data.len() / sample_bytes / (channels as usize) * (channels as usize);
    let mut samples = Vec::with_capacity(count);
    for i in 0..count {
        let s = &data[i * sample_bytes..];
        let value = if tag == WAVE_FORMAT_IEEE_FLOAT {
            f32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else if bits == 8 {
            (s[0] as f32 - 128.0) / 128.0
        } else if bits == 16 {
            i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0
        } else if bits == 24 {
            let raw = ((s[0] as u32) << 8) | ((s[1] as u32) << 16) | ((s[2] as u32) << 24);
            ((raw as i32) >> 8) as f32 / 8_388_608.0
        } else {
            i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
        };
        samples.push(if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        });
    }
    if samples.is_empty() {
        log!("the card sound {} holds no audio", path);
        return None;
    }
    log!(
        "card sound {} loaded ({} Hz, {} channels, {:.1} s)",
        path,
        rate,
        channels,
        (count / channels as usize) as f64 / rate as f64
    );
    Some(CardSound {
        samples,
        sample_rate: rate,
        channels,
    })
}

struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    channels: u32,
    sample_rate: u32,
    generation: u32,
    read_frames: u64,
    fed: bool,
}

impl Stream {
    fn open(device: &IMMDevice, rate: u32, channels: u32) -> Option<Self> {
        unsafe {
            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    log!(
                        "could not open an audio stream ({} Hz, {} channels): 0x{:08x}",
                        rate,
                        channels,
                        e.code().0 as u32
                    );
                    return None;
                }
            };
            let block_align = (4 * channels) as u16;
            let format = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: channels as u16,
                    nSamplesPerSec: rate,
                    nAvgBytesPerSec: rate * block_align as u32,
                    nBlockAlign: block_align,
                    wBitsPerSample: 32,
                    cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                        - std::mem::size_of::<WAVEFORMATEX>()) as u16,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: 32,
                },
                dwChannelMask: channel_mask(channels),
                SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            };
            // windows converts to the format of the device, so the source format and rate go in as they are; the session stays out of the windows mixer
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | AUDCLNT_SESSIONFLAGS_DISPLAY_HIDE;
            let init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_DURATION,
                0,
                &format.Format,
                Some(&SESSION_GUID),
            );
            let res = init.and_then(|()| {
                let buffer_frames = client.GetBufferSize()?;
                let render: IAudioRenderClient = client.GetService()?;
                if let Ok(session) = client.GetService::<IAudioSessionControl>() {
                    let name = crate::wide_null("ReplayKit Share");
                    let _ = session.SetDisplayName(PCWSTR(name.as_ptr()), std::ptr::null());
                }
                client.Start()?;
                Ok((buffer_frames, render))
            });
            match res {
                Ok((buffer_frames, render)) => Some(Self {
                    client,
                    render,
                    buffer_frames,
                    channels,
                    sample_rate: rate,
                    generation: 0,
                    read_frames: 0,
                    fed: false,
                }),
                Err(e) => {
                    log!(
                        "could not open an audio stream ({} Hz, {} channels): 0x{:08x}",
                        rate,
                        channels,
                        e.code().0 as u32
                    );
                    None
                }
            }
        }
    }

    // room left before the device holds the target, or Err when the stream broke
    fn room(&self) -> Result<(u32, u32), windows::core::Error> {
        let padding = unsafe { self.client.GetCurrentPadding()? };
        let target = self
            .buffer_frames
            .min(frames_for(DEVICE_TARGET_MS, self.sample_rate));
        let room = target.saturating_sub(padding);
        Ok((room, padding))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct AudioShared {
    card_lock: Mutex<(Option<Arc<CardSound>>, f32)>,
    card_showing: AtomicBool,
    underruns: AtomicU64,
    dropped: AtomicU64,
    relayed_frames: AtomicU64,
    card_frames: AtomicU64,
    active_slots: AtomicU32,
    device_ok: AtomicBool,
}

struct SendStatePtr(*const SharedState);
unsafe impl Send for SendStatePtr {}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

pub struct AudioOut {
    stopping: HANDLE,
    shared: Arc<AudioShared>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOut {
    pub fn new() -> Self {
        Self {
            stopping: HANDLE::default(),
            shared: Arc::new(AudioShared {
                card_lock: Mutex::new((None, 1.0)),
                card_showing: AtomicBool::new(false),
                underruns: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                relayed_frames: AtomicU64::new(0),
                card_frames: AtomicU64::new(0),
                active_slots: AtomicU32::new(0),
                device_ok: AtomicBool::new(false),
            }),
            thread: None,
        }
    }

    pub fn start(&mut self, state: *const SharedState, audio_event: HANDLE) -> bool {
        let stopping = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) if !h.0.is_null() => h,
            _ => return false,
        };
        self.stopping = stopping;
        let shared = Arc::clone(&self.shared);
        let state_ptr = SendStatePtr(state);
        let stop_h = SendHandle(stopping);
        let audio_h = SendHandle(audio_event);
        self.thread = Some(thread::spawn(move || {
            run_audio(shared, state_ptr, stop_h, audio_h);
        }));
        true
    }

    pub fn stop(&mut self) {
        if let Some(handle) = self.thread.take() {
            unsafe {
                let _ = SetEvent(self.stopping);
            }
            let _ = handle.join();
        }
        if !self.stopping.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.stopping);
            }
            self.stopping = HANDLE::default();
        }
    }

    pub fn set_card_sound(&self, sound: Option<Arc<CardSound>>, volume: f32) {
        let mut guard = self.shared.card_lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = (sound, volume.clamp(0.0, 1.0));
    }

    pub fn set_card_showing(&self, showing: bool) {
        self.shared.card_showing.store(showing, Ordering::SeqCst);
    }

    pub fn state_json(&self) -> String {
        let has_sound = self
            .shared
            .card_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .is_some();
        format!(
            "{{\"device\":{},\"slots\":{},\"relayedFrames\":{},\"underruns\":{},\"dropped\":{},\"cardSound\":{},\"cardFrames\":{}}}",
            self.shared.device_ok.load(Ordering::SeqCst),
            self.shared.active_slots.load(Ordering::SeqCst),
            self.shared.relayed_frames.load(Ordering::SeqCst),
            self.shared.underruns.load(Ordering::SeqCst),
            self.shared.dropped.load(Ordering::SeqCst),
            has_sound,
            self.shared.card_frames.load(Ordering::SeqCst),
        )
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.stop();
    }
}

struct AudioWorker {
    shared: Arc<AudioShared>,
    state: *const SharedState,
    device_id: String,
    device_seq: u32,
    device: Option<IMMDevice>,
    device_ready: bool,
    retry_at: u64,
    slots: [Option<Stream>; AUDIO_SLOTS],
    card: Option<Stream>,
    playing_sound: Option<Arc<CardSound>>,
    card_position: usize,
}

impl AudioWorker {
    fn close_streams(&mut self) {
        for s in &mut self.slots {
            *s = None;
        }
        self.card = None;
    }

    fn open_device(&mut self) {
        self.close_streams();
        self.device = None;
        self.device_ready = false;
        self.shared.device_ok.store(false, Ordering::SeqCst);
        if self.device_id.is_empty() {
            return;
        }
        let dev: Result<IMMDevice, windows::core::Error> = (|| unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            // the default device only when obs monitors to it as well; a named device that is gone plays nothing rather than the speakers
            if self.device_id == "default" {
                enumerator.GetDefaultAudioEndpoint(eRender, eConsole)
            } else {
                let id_w = crate::wide_null(&self.device_id);
                enumerator.GetDevice(PCWSTR(id_w.as_ptr()))
            }
        })();
        match dev {
            Ok(d) => {
                self.device = Some(d);
                self.device_ready = true;
                self.shared.device_ok.store(true, Ordering::SeqCst);
                log!("share audio goes to {}", self.device_id);
            }
            Err(e) => {
                log!(
                    "the monitoring device {} is not available: 0x{:08x}",
                    self.device_id,
                    e.code().0 as u32
                );
                self.retry_at = unsafe { GetTickCount64() } + 2000;
            }
        }
    }

    fn feed_slot(&mut self, index: usize) {
        let state = unsafe { &*self.state };
        let slot = &state.audio[index];
        if slot.active.load(Ordering::Acquire) == 0 || !self.device_ready {
            self.slots[index] = None;
            return;
        }
        let generation = slot.generation.load(Ordering::Acquire);
        let rate = slot.sample_rate.load(Ordering::SeqCst);
        let channels = slot.channels.load(Ordering::SeqCst);
        if !(8000..=192000).contains(&rate)
            || channels < 1
            || (channels as usize) > AUDIO_MAX_CHANNELS
            || channel_mask(channels) == 0
        {
            self.slots[index] = None;
            return;
        }
        let written = slot.written_frames.load(Ordering::Acquire);
        let needs_open = match &self.slots[index] {
            Some(s) => s.generation != generation || s.sample_rate != rate || s.channels != channels,
            None => true,
        };
        if needs_open {
            self.slots[index] = None;
            let Some(dev) = self.device.as_ref() else {
                return;
            };
            let Some(mut s) = Stream::open(dev, rate, channels) else {
                self.device_ready = false;
                self.retry_at = unsafe { GetTickCount64() } + 2000;
                return;
            };
            s.generation = generation;
            s.read_frames = written.saturating_sub(frames_for(RING_TARGET_MS, rate) as u64);
            self.slots[index] = Some(s);
        }
        let stream = self.slots[index].as_mut().unwrap();
        let mut pending = written.wrapping_sub(stream.read_frames);
        // fallen too far behind: skip ahead rather than let the share drift late
        if written < stream.read_frames || pending > frames_for(RING_MAX_LAG_MS, rate) as u64 {
            stream.read_frames = written.saturating_sub(frames_for(RING_TARGET_MS, rate) as u64);
            pending = written.saturating_sub(stream.read_frames);
            self.shared.dropped.fetch_add(1, Ordering::SeqCst);
        }
        let (room, padding) = match stream.room() {
            Ok(v) => v,
            Err(e) => {
                log!(
                    "the share audio stream broke (0x{:08x}), opening it again",
                    e.code().0 as u32
                );
                self.slots[index] = None;
                self.device_ready = false;
                self.retry_at = unsafe { GetTickCount64() } + 1000;
                return;
            }
        };
        let frames = (room as u64).min(pending) as u32;
        if frames == 0 {
            if padding == 0 && stream.fed {
                self.shared.underruns.fetch_add(1, Ordering::SeqCst);
            }
            return;
        }
        unsafe {
            let Ok(data) = stream.render.GetBuffer(frames) else {
                return;
            };
            let out = data as *mut f32;
            let ch = channels as usize;
            for i in 0..frames as usize {
                let ring_idx = ((stream.read_frames as usize + i) % AUDIO_RING_FRAMES) * AUDIO_MAX_CHANNELS;
                let src = slot.ring.as_ptr().add(ring_idx);
                std::ptr::copy_nonoverlapping(src, out.add(i * ch), ch);
            }
            let _ = stream.render.ReleaseBuffer(frames, 0);
        }
        stream.read_frames += frames as u64;
        stream.fed = true;
        self.shared
            .relayed_frames
            .fetch_add(frames as u64, Ordering::SeqCst);
    }

    fn feed_card(&mut self) {
        let showing = self.shared.card_showing.load(Ordering::SeqCst);
        let (sound, volume) = {
            let g = self.shared.card_lock.lock().unwrap_or_else(|e| e.into_inner());
            (g.0.clone(), g.1)
        };
        let Some(sound) = sound else {
            self.card = None;
            self.playing_sound = None;
            return;
        };
        if !showing || sound.samples.is_empty() || !self.device_ready || volume <= 0.0 {
            self.card = None;
            self.playing_sound = None;
            return;
        }
        let total = sound.samples.len();
        let same = self
            .playing_sound
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &sound));
        if !same {
            self.card = None;
            self.playing_sound = Some(Arc::clone(&sound));
            self.card_position = 0;
        }
        if self.card_position >= total {
            self.card_position = 0;
        }
        let needs_open = match &self.card {
            Some(c) => c.sample_rate != sound.sample_rate || c.channels != sound.channels,
            None => true,
        };
        if needs_open {
            self.card = None;
            let Some(dev) = self.device.as_ref() else {
                return;
            };
            self.card = Stream::open(dev, sound.sample_rate, sound.channels);
            if self.card.is_none() {
                self.device_ready = false;
                self.retry_at = unsafe { GetTickCount64() } + 2000;
                return;
            }
        }
        let card = self.card.as_mut().unwrap();
        let (room, _) = match card.room() {
            Ok(v) => v,
            Err(_) => {
                self.card = None;
                self.device_ready = false;
                self.retry_at = unsafe { GetTickCount64() } + 1000;
                return;
            }
        };
        if room == 0 {
            return;
        }
        unsafe {
            let Ok(data) = card.render.GetBuffer(room) else {
                return;
            };
            let out = std::slice::from_raw_parts_mut(
                data as *mut f32,
                (room as usize) * (sound.channels as usize),
            );
            for sample in out.iter_mut() {
                *sample = sound.samples[self.card_position] * volume;
                self.card_position = (self.card_position + 1) % total;
            }
            let _ = card.render.ReleaseBuffer(room, 0);
        }
        self.shared
            .card_frames
            .fetch_add(room as u64, Ordering::SeqCst);
    }
}

fn run_audio(
    shared: Arc<AudioShared>,
    state_ptr: SendStatePtr,
    stopping: SendHandle,
    audio_event: SendHandle,
) {
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut task_index = 0u32;
    let audio_task_w = crate::wide_null("Audio");
    let task = unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(audio_task_w.as_ptr()), &mut task_index) }
        .ok();

    let mut worker = AudioWorker {
        shared,
        state: state_ptr.0,
        device_id: String::new(),
        device_seq: 0,
        device: None,
        device_ready: false,
        retry_at: 0,
        slots: [None, None, None, None],
        card: None,
        playing_sound: None,
        card_position: 0,
    };

    let waits = [stopping.0, audio_event.0];
    while unsafe { WaitForMultipleObjects(&waits, false, 10) } != WAIT_OBJECT_0 {
        let state = unsafe { &*worker.state };
        let seq = state.device_seq.load(Ordering::Acquire);
        if seq != worker.device_seq && (seq & 1) == 0 {
            let mut id = [0u16; DEVICE_ID_CHARS];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    state.monitor_device_id.as_ptr(),
                    id.as_mut_ptr(),
                    DEVICE_ID_CHARS,
                );
            }
            fence(Ordering::Acquire);
            if state.device_seq.load(Ordering::SeqCst) == seq {
                id[DEVICE_ID_CHARS - 1] = 0;
                let end = id.iter().position(|&c| c == 0).unwrap_or(DEVICE_ID_CHARS);
                let parsed = String::from_utf16_lossy(&id[..end]);
                worker.device_seq = seq;
                if worker.device_id != parsed || !worker.device_ready {
                    worker.device_id = parsed;
                    worker.open_device();
                }
            }
        }
        if !worker.device_ready
            && !worker.device_id.is_empty()
            && unsafe { GetTickCount64() } >= worker.retry_at
        {
            worker.open_device();
        }
        let mut active = 0u32;
        for i in 0..AUDIO_SLOTS {
            worker.feed_slot(i);
            if worker.slots[i].is_some() {
                active += 1;
            }
        }
        worker.shared.active_slots.store(active, Ordering::SeqCst);
        worker.feed_card();
    }

    worker.close_streams();
    worker.device = None;
    if let Some(t) = task {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(t);
        }
    }
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_wav(path: &std::path::Path, tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) {
        let mut buf = Vec::new();
        let riff_size = (4 + 8 + 16 + 8 + data.len()) as u32;
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&rate.to_le_bytes());
        let block_align = channels * (bits / 8);
        let byte_rate = rate * (block_align as u32);
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
        fs::write(path, &buf).unwrap();
    }

    #[test]
    fn loads_pcm16_and_float32_wav_and_rejects_bad_headers() {
        let dir = std::env::temp_dir();
        let pcm_path = dir.join(format!("rk_sw_test_pcm_{}.wav", std::process::id()));
        let mut pcm_data = Vec::new();
        pcm_data.extend_from_slice(&16384i16.to_le_bytes());
        pcm_data.extend_from_slice(&(-16384i16).to_le_bytes());
        write_wav(&pcm_path, 1, 2, 48000, 16, &pcm_data);
        let sound = load_card_sound(pcm_path.to_str().unwrap()).expect("16-bit PCM WAV must load");
        assert_eq!(sound.sample_rate, 48000);
        assert_eq!(sound.channels, 2);
        assert_eq!(sound.samples.len(), 2);
        assert!((sound.samples[0] - 0.5).abs() < 1e-4);
        assert!((sound.samples[1] + 0.5).abs() < 1e-4);
        let _ = fs::remove_file(&pcm_path);

        let f32_path = dir.join(format!("rk_sw_test_f32_{}.wav", std::process::id()));
        let mut f32_data = Vec::new();
        f32_data.extend_from_slice(&0.25f32.to_le_bytes());
        f32_data.extend_from_slice(&1.5f32.to_le_bytes()); // clamped to 1.0
        write_wav(&f32_path, 3, 2, 44100, 32, &f32_data);
        let fsound = load_card_sound(f32_path.to_str().unwrap()).expect("32-bit float WAV must load");
        assert_eq!(fsound.sample_rate, 44100);
        assert_eq!(fsound.samples, vec![0.25, 1.0]);
        let _ = fs::remove_file(&f32_path);
    }
}
