// the share window as a whole: shows live frames while obs sends them and the card while it is away, and closes itself once obs stayed away for the keep time, unless the helper said obs is coming back
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use replaykit_shared::values::SHARE_WINDOW_PROTOCOL_VERSION;
use windows::Win32::Foundation::{COLORREF, CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, GetFileAttributesExW, GetFileAttributesW, GetFileExInfoStandard,
    INVALID_FILE_ATTRIBUTES, WIN32_FILE_ATTRIBUTE_DATA,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateWaitableTimerExW,
    CreateWaitableTimerW, GetCurrentProcessId, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, SetWindowTextW, TranslateMessage, WM_QUIT,
};
use windows::core::PCWSTR;

use crate::audio_out::{AudioOut, CardSound, load_card_sound};
use crate::card::{CardImage, load_card_image};
use crate::card_video::{CardVideo, VideoFrame};
use crate::control_pipe::ControlPipe;
use crate::log::log;
use crate::protocol::PRODUCER_LIVE;
use crate::renderer::{Backdrop, CardMode, CardShow, Renderer};
use crate::security::UserOnlySecurity;
use crate::shared_state::SharedStateHost;
use crate::window::ShareWindow;

// how long a live obs may send no frame before the card shows; obs keeps rendering while it runs, so this only covers a stall
const FRAME_STALE_MS: u64 = 1000;
// the obs plugin checks for new share windows once a second
const FIRST_PRODUCER_WAIT_MS: u64 = 6000;
// the card and a frozen frame are presented again this often, since discord gives up on a window that stops presenting
const REPRESENT_MS: u64 = 33;
// the card fades in over the frame it replaces while its picture rises into place, and fades out over the frame that comes back
const ENTER_MS: u64 = 500;
const LEAVE_MS: u64 = 350;
const REBUILD_RETRY_MS: u64 = 2000;
// how far the picture rises during the reveal, in pixels of a 1080 pixel tall card
const RISE: f32 = 24.0;
// a hold never keeps the window past this, so an update that never brings obs back cannot leave it forever
const MAX_HOLD_SECONDS: i64 = 1800;

const REPLAYKIT_VERSION: &str = env!("REPLAYKIT_VERSION");

fn share_motion_loop_seconds() -> f64 {
    static VAL: OnceLock<f64> = OnceLock::new();
    *VAL.get_or_init(|| {
        env!("SHARE_MOTION_LOOP_SECONDS")
            .parse::<f64>()
            .unwrap_or(180.0)
    })
}

fn qpc_frequency() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 1i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

// milliseconds from the performance counter, since the tick count moves in 16 ms steps and would let every other present slip
fn now_ms() -> u64 {
    let freq = qpc_frequency();
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    ((counter / freq) * 1000 + (counter % freq) * 1000 / freq) as u64
}

// milliseconds with their fraction, which the presents of a moving card are scheduled by
fn now_exact_ms() -> f64 {
    let freq = qpc_frequency() as f64;
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    (counter as f64) * 1000.0 / freq
}

fn ok_json() -> String {
    "{\"ok\":true}".to_string()
}

fn fail_json(message: &str) -> String {
    format!("{{\"ok\":false,\"message\":\"{message}\"}}")
}

fn parse_int(text: &str, low: i64, high: i64) -> Option<i64> {
    if text.is_empty() {
        return None;
    }
    let val = text.parse::<i64>().ok()?;
    (low..=high).contains(&val).then_some(val)
}

fn parse_double(text: &str, low: f64, high: f64) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    let val = text.parse::<f64>().ok()?;
    (val.is_finite() && (low..=high).contains(&val)).then_some(val)
}

// how far a fade has come, fast at first and settling gently
fn ease_out(elapsed: u64, length: u64) -> f32 {
    let rest = 1.0f32 - ((elapsed as f32) / (length as f32)).min(1.0);
    1.0 - rest * rest * rest
}

// a colour as #rrggbb
fn parse_color(text: &str) -> Option<COLORREF> {
    let bytes = text.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' {
        return None;
    }
    let mut value = 0u32;
    for &b in &bytes[1..] {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        value = (value << 4) | digit;
    }
    let r = (value >> 16) & 0xff;
    let g = (value >> 8) & 0xff;
    let b = value & 0xff;
    // Win32 RGB macro layout: 0x00BBGGRR
    Some(COLORREF(r | (g << 8) | (b << 16)))
}

fn parse_color_floats(text: &str) -> Option<[f32; 3]> {
    let color = parse_color(text)?.0;
    let r = (color & 0xff) as f32 / 255.0;
    let g = ((color >> 8) & 0xff) as f32 / 255.0;
    let b = ((color >> 16) & 0xff) as f32 / 255.0;
    Some([r, g, b])
}

// the words after BACKDROP: the ground and the accent colour of the theme, and nothing else
fn parse_backdrop(text: &str) -> Option<Backdrop> {
    let mut parts = text.split_whitespace();
    let ground = parse_color_floats(parts.next()?)?;
    let accent = parse_color_floats(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(Backdrop { ground, accent })
}

// an absolute local path to an existing file, the only kind the helper hands over
fn usable_file(path: &str) -> bool {
    let mut chars = path.chars();
    let Some(_drive) = chars.next() else {
        return false;
    };
    if chars.next() != Some(':') {
        return false;
    }
    let sep = chars.next();
    if sep != Some('\\') && sep != Some('/') {
        return false;
    }
    if chars.next().is_none() {
        return false;
    }
    let wide = crate::wide_null(path);
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
}

// the size and write time of a file, which tell a video the helper made again from the one already playing
fn file_stamp(path: &str) -> String {
    let wide = crate::wide_null(path);
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    if unsafe {
        GetFileAttributesExW(
            PCWSTR(wide.as_ptr()),
            GetFileExInfoStandard,
            &mut data as *mut WIN32_FILE_ATTRIBUTE_DATA as *mut c_void,
        )
    }
    .is_err()
    {
        return String::new();
    }
    let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
    let mtime = ((data.ftLastWriteTime.dwHighDateTime as u64) << 32)
        | (data.ftLastWriteTime.dwLowDateTime as u64);
    format!("{size}:{mtime}")
}

pub struct Options {
    pub title: String,
    // how long the card stays once obs is gone; below zero keeps it until obs comes back
    pub keep_seconds: i64,
}

struct DecodedSound {
    generation: u64,
    sound: Option<Arc<CardSound>>,
    volume: f32,
}

struct SoundLoadCoordinator {
    sound_gen: u64,
    pending: Arc<Mutex<Option<DecodedSound>>>,
}

impl SoundLoadCoordinator {
    fn new() -> Self {
        Self {
            sound_gen: 0,
            pending: Arc::new(Mutex::new(None)),
        }
    }

    fn bump(&mut self) -> u64 {
        self.sound_gen = self.sound_gen.wrapping_add(1);
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.sound_gen
    }

    fn spawn_decode(&mut self, path: String, volume: f32) {
        self.spawn_decode_with(path, volume, load_card_sound);
    }

    fn spawn_decode_with<F>(&mut self, path: String, volume: f32, loader: F)
    where
        F: FnOnce(&str) -> Option<CardSound> + Send + 'static,
    {
        let generation = self.bump();
        let pending = Arc::clone(&self.pending);
        std::thread::spawn(move || {
            let sound = loader(&path).map(Arc::new);
            let mut slot = pending.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_none_or(|prev| generation >= prev.generation) {
                *slot = Some(DecodedSound {
                    generation,
                    sound,
                    volume,
                });
            }
        });
    }

    fn apply_if_ready(&mut self, live: bool, audio: &AudioOut) -> bool {
        let ready = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(item) = ready else {
            return false;
        };
        if item.generation == self.sound_gen && !live {
            audio.set_card_sound(item.sound, item.volume);
            true
        } else {
            false
        }
    }
}

pub struct ShareApp {
    // drop worker threads before shared memory, window, and security descriptor they reference
    audio: AudioOut,
    pipe: ControlPipe,
    renderer: Renderer,
    shared: SharedStateHost,
    window: ShareWindow,
    security: UserOnlySecurity,

    keep_seconds: i64,
    quit: bool,
    card: CardImage,
    card_mode: CardMode,
    card_path: String,
    sound_path: String,
    sound_volume: f32,
    sound_loader: SoundLoadCoordinator,

    media_foundation: bool,
    video: CardVideo,
    video_path: String,
    video_stamp: String,
    video_fill: bool,
    video_frame: VideoFrame,
    video_frames_shown: u64,

    last_frame_at: u64,
    last_present_at: u64,
    card_shown_at: u64,
    live_since: u64,
    animate_every_ms: f64,
    next_animate_at: f64,
    wake_in_ms: f64,
    away_since: u64,
    first_producer_deadline: u64,
    hold_until: u64,
    show_card_until: u64,
    rebuild_at: u64,
    texture_retry_at: u64,
    last_frames_written: u64,
    previous_producer: u32,
    live: bool,

    frames_received: u64,
    frames_presented: u64,
    cards_presented: u64,
    presents_this_second: u64,
    presents_per_second: u64,
    second_started_at: u64,
}

unsafe fn modal_tick_trampoline(ctx: *mut c_void) {
    if !ctx.is_null() {
        let app = unsafe { &mut *(ctx as *mut ShareApp) };
        app.step(false);
    }
}

impl ShareApp {
    pub fn new() -> Self {
        Self {
            security: UserOnlySecurity::new(),
            window: ShareWindow::new(),
            shared: SharedStateHost::new(),
            renderer: Renderer::new(),
            pipe: ControlPipe::new(),
            audio: AudioOut::new(),
            keep_seconds: 0,
            quit: false,
            card: CardImage::default(),
            card_mode: CardMode::Full,
            card_path: String::new(),
            sound_path: String::new(),
            sound_volume: 0.0,
            sound_loader: SoundLoadCoordinator::new(),
            media_foundation: false,
            video: CardVideo::new(),
            video_path: String::new(),
            video_stamp: String::new(),
            video_fill: false,
            video_frame: VideoFrame::default(),
            video_frames_shown: 0,
            last_frame_at: 0,
            last_present_at: 0,
            card_shown_at: 0,
            live_since: 0,
            animate_every_ms: REPRESENT_MS as f64,
            next_animate_at: 0.0,
            wake_in_ms: REPRESENT_MS as f64,
            away_since: 0,
            first_producer_deadline: 0,
            hold_until: 0,
            show_card_until: 0,
            rebuild_at: 0,
            texture_retry_at: 0,
            last_frames_written: 0,
            previous_producer: 0,
            live: false,
            frames_received: 0,
            frames_presented: 0,
            cards_presented: 0,
            presents_this_second: 0,
            presents_per_second: 0,
            second_started_at: 0,
        }
    }

    pub fn run(options: &Options) -> i32 {
        let mut app = Box::new(Self::new());
        app.keep_seconds = options.keep_seconds;
        if !app.security.ok() {
            log!("could not build the user only security descriptor");
            return 1;
        }
        if !app.window.create(&options.title) {
            return 1;
        }
        let sec = app.security.attributes();
        let hwnd = app.window.handle();
        if !app.shared.create(sec, hwnd) {
            return 1;
        }
        if !app.renderer.init(hwnd, 0) {
            return 1;
        }
        // layered only after the swap chain exists, the order the obs projector got it in
        if !app.window.make_see_through() {
            return 1;
        }
        app.window.show();
        let state_ptr = app.shared.state_ptr();
        let audio_ev = app.shared.audio_event();
        if !app.pipe.start(sec) || !app.audio.start(state_ptr, audio_ev) {
            log!("could not start the command pipe or the audio");
            return 1;
        }
        app.media_foundation = CardVideo::startup();

        app.animate_every_ms = REPRESENT_MS as f64;
        app.wake_in_ms = REPRESENT_MS as f64;
        // a one shot timer armed after every round for when the next present or check is due, high resolution so a moving card keeps the obs frame rate
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerW(None, false, PCWSTR::null()))
        };
        let timer = match timer {
            Ok(t) if !t.0.is_null() => t,
            _ => {
                log!("could not create the frame timer");
                return 1;
            }
        };
        let mut due: i64 = -(REPRESENT_MS as i64) * 10_000;
        unsafe {
            let _ = SetWaitableTimer(timer, &due, 0, None, None, false);
        }
        log!(
            "share window ready: hwnd {:p}, keep {} s",
            hwnd.0,
            app.keep_seconds
        );

        let now = now_ms();
        app.away_since = now;
        app.first_producer_deadline = now + FIRST_PRODUCER_WAIT_MS;
        app.card_shown_at = now;

        let waits: [HANDLE; 3] = [app.shared.frame_event(), app.pipe.ready(), timer];
        // drive via raw pointer across DispatchMessageW so the modal WM_TIMER trampoline never aliases an active &mut ShareApp
        let app_ptr: *mut ShareApp = Box::into_raw(app);
        unsafe {
            (*app_ptr)
                .window
                .set_modal_tick(app_ptr as *mut c_void, Some(modal_tick_trampoline));
        }

        loop {
            let quit = unsafe { (*app_ptr).quit };
            if quit {
                break;
            }
            let result = unsafe {
                MsgWaitForMultipleObjectsEx(Some(&waits), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
            };
            let mut msg = MSG::default();
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                if msg.message == WM_QUIT {
                    unsafe {
                        (*app_ptr).quit = true;
                    }
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            unsafe {
                let app_ref = &mut *app_ptr;
                if app_ref.window.close_requested() || app_ref.window.handle().0.is_null() {
                    app_ref.quit = true;
                }
                app_ref.step(result == WAIT_OBJECT_0);
                due = -((app_ref.wake_in_ms * 10_000.0) as i64).max(1);
                let _ = SetWaitableTimer(timer, &due, 0, None, None, false);
            }
        }

        let mut app = unsafe { Box::from_raw(app_ptr) };
        app.window.set_modal_tick(std::ptr::null_mut(), None);
        log!("share window closing");
        unsafe {
            let _ = CancelWaitableTimer(timer);
            let _ = CloseHandle(timer);
        }
        app.video.close();
        if app.media_foundation {
            CardVideo::shutdown();
        }
        app.audio.stop();
        app.pipe.stop();
        app.renderer.release();
        0
    }

    fn step(&mut self, frame_signal: bool) {
        self.wake_in_ms = REPRESENT_MS as f64;
        let drainer = self.pipe.drainer();
        drainer.drain(|line| self.execute(line));
        if self.quit {
            return;
        }
        if self.rebuild_at == 0 && self.window.take_resized() && !self.renderer.resize() {
            self.rebuild_at = now_ms();
        }
        self.tick(frame_signal);
    }

    fn rebuild_renderer(&mut self, luid: u64) -> bool {
        log!("rebuilding the renderer on luid {:016x}", luid);
        // the producer cannot open the old texture once its renderer is torn down
        self.shared.publish_texture(0, 0, 0, 0, luid);
        if !self.renderer.init(self.window.handle(), luid) {
            return false;
        }
        if !self.card.pixels.is_empty() {
            self.renderer.set_card(
                &self.card.pixels,
                self.card.width,
                self.card.height,
                self.card_mode,
            );
        }
        self.renderer.set_video_fill(self.video_fill);
        if !self.video_frame.pixels.is_empty() {
            self.renderer.set_video_frame(
                &self.video_frame.pixels,
                self.video_frame.width,
                self.video_frame.height,
            );
        }
        true
    }

    fn ensure_shared_texture(&mut self, replace: bool, now: u64) -> bool {
        let state = self.shared.state();
        let width = state.want_width.load(Ordering::SeqCst);
        let height = state.want_height.load(Ordering::SeqCst);
        if width == 0 || height == 0 {
            return false;
        }
        if !replace
            && self.renderer.shared_handle() != 0
            && self.renderer.shared_width() == width
            && self.renderer.shared_height() == height
        {
            return true;
        }
        if now < self.texture_retry_at {
            return false;
        }
        self.texture_retry_at = now + FRAME_STALE_MS;
        if !self.renderer.create_shared_texture(width, height) {
            self.shared
                .publish_texture(0, 0, 0, 0, self.renderer.adapter_luid());
            return false;
        }
        self.last_frames_written = self.shared.state().frames_written.load(Ordering::Acquire);
        self.shared.publish_texture(
            self.renderer.shared_handle(),
            width,
            height,
            self.renderer.shared_format(),
            self.renderer.adapter_luid(),
        );
        true
    }

    fn tick(&mut self, frame_signal: bool) {
        let now = now_ms();
        let producer = self.shared.live_producer();
        let (present, luid) = {
            let state = self.shared.state();
            let p = producer != 0 && state.producer_state.load(Ordering::SeqCst) == PRODUCER_LIVE;
            let l = if p {
                state.producer_adapter_luid.load(Ordering::SeqCst)
            } else {
                0
            };
            (p, l)
        };
        if present {
            self.first_producer_deadline = 0;
            if self.away_since != 0 {
                log!("obs (pid {}) attached", producer);
                self.away_since = 0;
                self.hold_until = 0;
            }
        } else if self.away_since == 0 {
            self.away_since = now;
            log!(
                "obs is away{}",
                if self.hold_until > now {
                    ", held for a restart or update"
                } else {
                    ""
                }
            );
        }
        if !present
            && self.away_since != 0
            && self.first_producer_deadline <= now
            && self.hold_until <= now
            && self.keep_seconds >= 0
            && now.saturating_sub(self.away_since) >= (self.keep_seconds as u64) * 1000
        {
            log!(
                "obs stayed away for {} s, the keep time",
                self.keep_seconds
            );
            self.quit = true;
            return;
        }

        if self.rebuild_at != 0 {
            if now < self.rebuild_at {
                return;
            }
            let target_luid = if luid != 0 {
                luid
            } else {
                self.renderer.adapter_luid()
            };
            if !self.rebuild_renderer(target_luid) {
                self.rebuild_at = now + REBUILD_RETRY_MS;
                return;
            }
            self.rebuild_at = 0;
        }

        if present {
            if luid != 0 && luid != self.renderer.adapter_luid() && !self.rebuild_renderer(luid) {
                self.rebuild_at = now + REBUILD_RETRY_MS;
                return;
            }
            let rejected_current = {
                let state = self.shared.state();
                let rejected = state.rejected_texture_seq.load(Ordering::SeqCst);
                rejected != 0 && rejected == state.texture_seq.load(Ordering::SeqCst)
            };
            let replace = rejected_current
                || (self.previous_producer != 0 && self.previous_producer != producer);
            if self.ensure_shared_texture(replace, now) {
                self.previous_producer = producer;
            }
        }

        let (written, seq_match) = {
            let state = self.shared.state();
            (
                state.frames_written.load(Ordering::Acquire),
                state.frame_texture_seq.load(Ordering::SeqCst)
                    == state.texture_seq.load(Ordering::SeqCst),
            )
        };
        let mut new_frame = false;
        if (frame_signal || written != self.last_frames_written)
            && written != self.last_frames_written
            && seq_match
            && self.renderer.take_frame()
        {
            self.last_frames_written = written;
            self.last_frame_at = now;
            self.frames_received += 1;
            new_frame = true;
        }

        let show_live = present
            && self.renderer.has_frame()
            && now.saturating_sub(self.last_frame_at) < FRAME_STALE_MS
            && now >= self.show_card_until;
        if show_live != self.live {
            self.live = show_live;
            log!("{}", if self.live { "showing live frames" } else { "showing the card" });
            if self.live {
                self.video.rewind();
                self.live_since = now;
            } else {
                self.video.play(now);
                self.card_shown_at = now;
            }
            // the card shows only while obs is away, so its sound is decoded on a background thread as it comes up rather than held in memory or blocking the present loop
            if !self.live && !self.sound_path.is_empty() {
                self.sound_loader
                    .spawn_decode(self.sound_path.clone(), self.sound_volume);
            } else {
                self.sound_loader.bump();
                self.audio.set_card_sound(None, self.sound_volume);
            }
        }
        self.sound_loader.apply_if_ready(self.live, &self.audio);
        self.audio.set_card_showing(!self.live);

        // live frames are presented as obs sends them, which also carries the card fading out; a card that fades in or moves is presented on its own schedule at the obs rate, and a still one every REPRESENT_MS
        let leaving = self.live && now.saturating_sub(self.live_since) < LEAVE_MS;
        let moving =
            !self.live && (now.saturating_sub(self.card_shown_at) < ENTER_MS || self.card_mode == CardMode::Theme);
        let exact = now_exact_ms();
        let due = if self.live && new_frame {
            true
        } else if moving {
            exact >= self.next_animate_at
        } else {
            now.saturating_sub(self.last_present_at) >= REPRESENT_MS
        };
        if !due {
            self.wake_in_ms = if moving {
                (self.next_animate_at - exact).max(0.0)
            } else {
                REPRESENT_MS.saturating_sub(now.saturating_sub(self.last_present_at)) as f64
            };
            return;
        }
        if !self.live {
            self.show_video_frame(now);
        }
        let loop_secs = share_motion_loop_seconds();
        let mut show = CardShow {
            seconds: ((exact - self.card_shown_at as f64) / 1000.0).rem_euclid(loop_secs),
            shine_seed: (self.card_shown_at % 4096) as f32 / 4096.0,
            ..Default::default()
        };
        if self.live {
            show.opacity = if leaving {
                1.0 - ease_out(now.saturating_sub(self.live_since), LEAVE_MS)
            } else {
                0.0
            };
        } else {
            show.opacity = ease_out(now.saturating_sub(self.card_shown_at), ENTER_MS);
            show.lift = RISE * (1.0 - show.opacity);
        }
        let hr = if self.live {
            self.renderer.present_frame(&show)
        } else {
            self.renderer.present_card(&show)
        };
        self.last_present_at = now;
        if moving {
            // one frame of the obs rate on from the last one, so a rate like 59.94 neither drifts nor bunches up
            self.next_animate_at = if exact - self.next_animate_at > self.animate_every_ms {
                exact + self.animate_every_ms
            } else {
                self.next_animate_at + self.animate_every_ms
            };
            self.wake_in_ms = (self.next_animate_at - now_exact_ms()).max(0.0);
        }
        if Renderer::device_lost(hr) {
            log!("the graphics device was lost (0x{:08x})", hr.0 as u32);
            self.rebuild_at = now;
            return;
        }
        if self.live {
            self.frames_presented += 1;
        } else {
            self.cards_presented += 1;
        }
        self.presents_this_second += 1;
        if now.saturating_sub(self.second_started_at) >= 1000 {
            self.presents_per_second = self.presents_this_second;
            self.presents_this_second = 0;
            self.second_started_at = now;
        }
    }

    fn show_video_frame(&mut self, now: u64) {
        if self.card_mode != CardMode::OverVideo
            || !self.video.is_open()
            || !self.video.take_due(now, &mut self.video_frame)
        {
            return;
        }
        if self.renderer.set_video_frame(
            &self.video_frame.pixels,
            self.video_frame.width,
            self.video_frame.height,
        ) {
            self.video_frames_shown += 1;
        }
    }

    fn execute(&mut self, line: &str) -> String {
        let (verb, rest) = match line.find(' ') {
            Some(pos) => (&line[..pos], &line[pos + 1..]),
            None => (line, ""),
        };
        let now = now_ms();

        match verb {
            "HELLO" => format!(
                "{{\"ok\":true,\"protocol\":{},\"version\":\"{}\",\"pid\":{},\"hwnd\":{}}}",
                SHARE_WINDOW_PROTOCOL_VERSION,
                REPLAYKIT_VERSION,
                unsafe { GetCurrentProcessId() },
                self.window.handle().0 as usize as u64,
            ),
            "STATE" => self.state_json(),
            "TITLE" => {
                let wide: Vec<u16> = rest.encode_utf16().collect();
                if wide.is_empty() || wide.len() > 256 {
                    return fail_json("the title is empty or too long");
                }
                let mut nul = wide;
                nul.push(0);
                unsafe {
                    let _ = SetWindowTextW(self.window.handle(), PCWSTR(nul.as_ptr()));
                }
                ok_json()
            }
            "THEME" => {
                // THEME <caption #rrggbb> <text #rrggbb> <dark 0|1>
                let mut parts = rest.splitn(3, ' ');
                let caption = parts.next().and_then(parse_color);
                let text = parts.next().and_then(parse_color);
                let dark = parts.next();
                match (caption, text, dark) {
                    (Some(c), Some(t), Some(d)) if d == "0" || d == "1" => {
                        if !self.window.set_title_bar_colors(c, t, d == "1") {
                            fail_json("windows did not take the title bar colours")
                        } else {
                            ok_json()
                        }
                    }
                    _ => fail_json(
                        "theme takes a caption colour, a text colour and 0 or 1 for dark",
                    ),
                }
            }
            "HOLD" => {
                let Some(seconds) = parse_int(rest, 0, MAX_HOLD_SECONDS) else {
                    return fail_json("hold takes seconds");
                };
                self.hold_until = now + (seconds as u64) * 1000;
                log!("held for {} s", seconds);
                ok_json()
            }
            "KEEP" => {
                let Some(seconds) = parse_int(rest, -1, 86400) else {
                    return fail_json("keep takes seconds, or -1");
                };
                self.keep_seconds = seconds;
                ok_json()
            }
            "SHOWCARD" => {
                let Some(seconds) = parse_int(rest, 0, 60) else {
                    return fail_json("showcard takes seconds");
                };
                self.show_card_until = now + (seconds as u64) * 1000;
                ok_json()
            }
            "CARD" => {
                if rest == "none" {
                    self.card = CardImage::default();
                    self.card_path.clear();
                    self.renderer.clear_card();
                    return ok_json();
                }
                let (mode_str, path) = match rest.find(' ') {
                    Some(pos) => (&rest[..pos], &rest[pos + 1..]),
                    None => (rest, ""),
                };
                let mode = match mode_str {
                    "theme" => CardMode::Theme,
                    "full" => CardMode::Full,
                    "over" => CardMode::OverLastFrame,
                    "video" => CardMode::OverVideo,
                    _ => {
                        return fail_json(
                            "card takes none, or theme, full, over or video and a png path",
                        );
                    }
                };
                if !usable_file(path) {
                    return fail_json(
                        "card takes none, or theme, full, over or video and a png path",
                    );
                }
                let Some(image) = load_card_image(path) else {
                    return fail_json("the card image could not be read");
                };
                self.card = image;
                self.card_path = path.to_string();
                self.card_mode = mode;
                if !self.renderer.set_card(
                    &self.card.pixels,
                    self.card.width,
                    self.card.height,
                    self.card_mode,
                ) {
                    return fail_json("the card could not be shown");
                }
                log!("card {} ({})", path, mode_str);
                ok_json()
            }
            "FPS" => {
                let Some(fps) = parse_double(rest, 1.0, 1000.0) else {
                    return fail_json(
                        "fps takes the frames a second obs records at, from 1 to 1000",
                    );
                };
                self.animate_every_ms = 1000.0 / fps;
                ok_json()
            }
            "BACKDROP" => {
                if rest == "none" {
                    self.renderer.clear_backdrop();
                    return ok_json();
                }
                let Some(backdrop) = parse_backdrop(rest) else {
                    return fail_json("backdrop takes none, or a ground and an accent colour");
                };
                self.renderer.set_backdrop(backdrop);
                ok_json()
            }
            "VIDEO" => {
                if rest == "none" {
                    self.video.close();
                    self.video_path.clear();
                    self.video_stamp.clear();
                    self.video_frame = VideoFrame::default();
                    self.renderer.clear_video();
                    return ok_json();
                }
                let (fit, path) = match rest.find(' ') {
                    Some(pos) => (&rest[..pos], &rest[pos + 1..]),
                    None => (rest, ""),
                };
                if (fit != "fit" && fit != "fill") || !usable_file(path) {
                    return fail_json("video takes none, or fit or fill and an mp4 path");
                }
                self.video_fill = fit == "fill";
                self.renderer.set_video_fill(self.video_fill);
                // the same file again only changes how it fills the card, so a video that plays is not started over
                let stamp = file_stamp(path);
                if self.video.is_open() && path == self.video_path && stamp == self.video_stamp {
                    return ok_json();
                }
                self.video_path.clear();
                self.video_stamp.clear();
                self.video_frame = VideoFrame::default();
                self.renderer.clear_video();
                if !self.media_foundation {
                    return fail_json(
                        "this windows has no media foundation, so the video cannot play",
                    );
                }
                if !self.video.open(path) {
                    return fail_json("the video could not be played");
                }
                self.video_path = path.to_string();
                self.video_stamp = stamp;
                if !self.live {
                    self.video.play(now_ms());
                }
                ok_json()
            }
            "SOUND" => {
                if rest == "none" {
                    self.sound_loader.bump();
                    self.sound_path.clear();
                    self.sound_volume = 0.0;
                    self.audio.set_card_sound(None, 0.0);
                    return ok_json();
                }
                let (vol_str, path) = match rest.find(' ') {
                    Some(pos) => (&rest[..pos], &rest[pos + 1..]),
                    None => (rest, ""),
                };
                let Some(volume) = parse_int(vol_str, 0, 100) else {
                    return fail_json("sound takes none, or a volume and a wav path");
                };
                if !usable_file(path) {
                    return fail_json("sound takes none, or a volume and a wav path");
                }
                self.sound_path = path.to_string();
                self.sound_volume = (volume as f32) / 100.0;
                // the decoded sound is held only while the card shows; decode off-thread so the present loop never hitches
                if self.live {
                    self.sound_loader.bump();
                    self.audio.set_card_sound(None, self.sound_volume);
                } else {
                    self.audio.set_card_sound(None, self.sound_volume);
                    self.sound_loader
                        .spawn_decode(self.sound_path.clone(), self.sound_volume);
                }
                ok_json()
            }
            "QUIT" => {
                log!("asked to quit");
                self.quit = true;
                ok_json()
            }
            _ => fail_json("unknown command"),
        }
    }

    fn state_json(&self) -> String {
        let state = self.shared.state();
        let now = now_ms();
        let away_secs = if self.away_since != 0 {
            now.saturating_sub(self.away_since) / 1000
        } else {
            0
        };
        let hold_secs = if self.hold_until > now {
            (self.hold_until - now) / 1000
        } else {
            0
        };
        format!(
            "{{\"ok\":true,\"state\":\"{}\",\"pid\":{},\"hwnd\":{},\"protocol\":{},\"version\":\"{}\",\"generation\":{},\"texture\":[{},{}],\
             \"adapterLuid\":\"{:016x}\",\"producerPid\":{},\"producerState\":{},\"framesWritten\":{},\"framesReceived\":{},\"framesPresented\":{},\
             \"cardsPresented\":{},\"presentsPerSecond\":{},\"awaySeconds\":{},\"holdSeconds\":{},\"keepSeconds\":{},\"card\":{},\"cardOverLastFrame\":{},\
             \"video\":{{\"open\":{},\"fill\":{},\"overVideo\":{},\"decoded\":{},\"shown\":{}}},\"theme\":{},\"backdrop\":{},\"swirl\":{},\"fps\":{:.3},\"audio\":{}}}",
            if self.live { "live" } else { "card" },
            unsafe { GetCurrentProcessId() },
            self.window.handle().0 as usize as u64,
            SHARE_WINDOW_PROTOCOL_VERSION,
            REPLAYKIT_VERSION,
            self.shared.generation(),
            self.renderer.shared_width(),
            self.renderer.shared_height(),
            self.renderer.adapter_luid(),
            state.producer_pid.load(Ordering::SeqCst),
            state.producer_state.load(Ordering::SeqCst),
            state.frames_written.load(Ordering::SeqCst),
            self.frames_received,
            self.frames_presented,
            self.cards_presented,
            self.presents_per_second,
            away_secs,
            hold_secs,
            self.keep_seconds,
            !self.card.pixels.is_empty(),
            self.card_mode == CardMode::OverLastFrame,
            self.video.is_open(),
            self.video_fill,
            self.card_mode == CardMode::OverVideo,
            self.video.frames_decoded(),
            self.video_frames_shown,
            self.card_mode == CardMode::Theme,
            self.renderer.has_backdrop(),
            self.renderer.has_swirl(),
            1000.0 / self.animate_every_ms,
            self.audio.state_json(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colors_and_backdrops() {
        let c = parse_color("#1a2b3c").unwrap();
        assert_eq!(c.0, 0x003c_2b1a);
        assert!(parse_color("#12345").is_none());
        assert!(parse_color("123456").is_none());
        assert!(parse_color("#gggggg").is_none());

        let b = parse_backdrop("#000000 #ff8000").unwrap();
        assert_eq!(b.ground, [0.0, 0.0, 0.0]);
        assert!((b.accent[0] - 1.0).abs() < 1e-6);
        assert!((b.accent[1] - 128.0 / 255.0).abs() < 1e-6);
        assert_eq!(b.accent[2], 0.0);
        assert!(parse_backdrop("#000000 #ffffff extra").is_none());
        assert!(parse_backdrop("#000000").is_none());
    }

    #[test]
    fn parses_numbers_within_bounds() {
        assert_eq!(parse_int("-1", -1, 86400), Some(-1));
        assert_eq!(parse_int("86400", -1, 86400), Some(86400));
        assert_eq!(parse_int("86401", -1, 86400), None);
        assert_eq!(parse_int("", -1, 86400), None);
        assert_eq!(parse_double("59.94", 1.0, 1000.0), Some(59.94));
        assert_eq!(parse_double("NaN", 1.0, 1000.0), None);
        assert_eq!(parse_double("0.5", 1.0, 1000.0), None);
    }

    fn fake_sound(sample: f32) -> CardSound {
        CardSound {
            samples: vec![sample; 4],
            sample_rate: 48000,
            channels: 2,
        }
    }

    #[test]
    fn async_sound_loader_rejects_stale_generation_and_live_transitions() {
        let audio = AudioOut::new();
        let mut loader = SoundLoadCoordinator::new();

        // start decode gen 1, then supersede it with SOUND none (gen 2) before gen 1 finishes
        let (tx1, rx1) = std::sync::mpsc::channel();
        loader.spawn_decode_with("first.wav".into(), 0.5, move |_| {
            let _ = rx1.recv();
            Some(fake_sound(0.25))
        });
        let gen_after_bump = loader.bump();
        assert_eq!(gen_after_bump, 2);
        let _ = tx1.send(());
        // wait briefly for background thread to publish
        for _ in 0..50 {
            if loader.pending.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!loader.apply_if_ready(false, &audio));
        assert!(audio.state_json().contains("\"cardSound\":false"));

        // start decode gen 3, then transition live=true (gen 4) before applying
        loader.spawn_decode_with("second.wav".into(), 0.75, |_| Some(fake_sound(0.5)));
        for _ in 0..50 {
            if loader.pending.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        loader.bump(); // live transition
        assert!(!loader.apply_if_ready(true, &audio));
        assert!(audio.state_json().contains("\"cardSound\":false"));

        // matching gen when !live applies cleanly
        loader.spawn_decode_with("third.wav".into(), 0.9, |_| Some(fake_sound(0.75)));
        let mut applied = false;
        for _ in 0..50 {
            if loader.apply_if_ready(false, &audio) {
                applied = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(applied);
        assert!(audio.state_json().contains("\"cardSound\":true"));
    }

    #[test]
    fn async_sound_loader_rapid_a_none_b_live_race() {
        let audio = AudioOut::new();
        let mut loader = SoundLoadCoordinator::new();

        // SOUND A (gen 1, slow) -> SOUND none (gen 2) -> SOUND B (gen 3, fast)
        let (tx_a, rx_a) = std::sync::mpsc::channel();
        loader.spawn_decode_with("a.wav".into(), 0.25, move |_| {
            let _ = rx_a.recv();
            Some(fake_sound(0.11))
        });
        assert_eq!(loader.bump(), 2); // SOUND none
        loader.spawn_decode_with("b.wav".into(), 0.80, |_| Some(fake_sound(0.77)));

        // Wait for B to apply cleanly while A is still blocked
        let mut applied_b = false;
        for _ in 0..50 {
            if loader.apply_if_ready(false, &audio) {
                applied_b = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(applied_b);
        assert!(audio.state_json().contains("\"cardSound\":true"));

        // Now A finishes late and writes gen 1 into pending after B was already taken
        let _ = tx_a.send(());
        for _ in 0..50 {
            if loader.pending.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Must be rejected and leave B intact
        assert!(!loader.apply_if_ready(false, &audio));
        assert!(audio.state_json().contains("\"cardSound\":true"));

        // Transition live=true while a new decode C (gen 4) is in flight
        let (tx_c, rx_c) = std::sync::mpsc::channel();
        loader.spawn_decode_with("c.wav".into(), 0.90, move |_| {
            let _ = rx_c.recv();
            Some(fake_sound(0.99))
        });
        assert_eq!(loader.bump(), 5); // live=true bump
        audio.set_card_sound(None, 0.90);
        let _ = tx_c.send(());
        for _ in 0..50 {
            if loader.pending.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!loader.apply_if_ready(true, &audio));
        assert!(audio.state_json().contains("\"cardSound\":false"));
    }
}
