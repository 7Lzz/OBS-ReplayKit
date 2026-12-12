// the live program picture for page previews: keeps the plugin making frames while a page watches, reads the newest jpeg from the mapping the plugin writes, and serves it as one still or as a stream that sends each new frame
use crate::http::{RouteRequest, response};
use crate::pipe_client;
use crate::shared_values::{
    PROGRAM_PREVIEW_HEADER_BYTES, PROGRAM_PREVIEW_MAPPING_BYTES, PROGRAM_PREVIEW_MAPPING_NAME,
};
use crate::state::state;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering, fence};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::core::PCWSTR;

// the plugin keeps making frames for five seconds after an ask, so an ask a second keeps it going with room to spare
const ASK_EVERY: Duration = Duration::from_secs(1);
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(4);
const BOUNDARY: &str = "rkframe";

const MAX_STREAM_VIEWERS: usize = 8;

static VIEWERS: AtomicUsize = AtomicUsize::new(0);
static STREAM_VIEWERS: AtomicUsize = AtomicUsize::new(0);

struct StreamViewerGuard;
impl Drop for StreamViewerGuard {
    fn drop(&mut self) {
        STREAM_VIEWERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_stream_viewer() -> Option<StreamViewerGuard> {
    let mut cur = STREAM_VIEWERS.load(Ordering::Acquire);
    while cur < MAX_STREAM_VIEWERS {
        match STREAM_VIEWERS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(StreamViewerGuard),
            Err(next) => cur = next,
        }
    }
    None
}

struct View {
    handle: HANDLE,
    base: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.base);
            let _ = CloseHandle(self.handle);
        }
    }
}

impl View {
    fn open() -> Option<View> {
        let name: Vec<u16> = format!("Local\\{PROGRAM_PREVIEW_MAPPING_NAME}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr())).ok()?;
            // pass exact expected byte size so Windows refuses an undersized mapping instead of allowing OOB reads
            let base = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, PROGRAM_PREVIEW_MAPPING_BYTES as usize);
            if base.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(View { handle, base })
        }
    }

    fn word(&self, index: usize) -> u32 {
        unsafe { std::ptr::read_volatile((self.base.Value as *const u32).add(index)) }
    }

    // the newest whole frame when it is not the one the caller already has; the plugin marks a frame it is writing with an odd sequence
    fn frame_after(&self, seen: u32) -> Option<(u32, Vec<u8>)> {
        let capacity = (PROGRAM_PREVIEW_MAPPING_BYTES - PROGRAM_PREVIEW_HEADER_BYTES) as usize;
        for _ in 0..3 {
            let before = self.word(0);
            if before == seen || before % 2 == 1 {
                return None;
            }
            fence(Ordering::Acquire);
            let length = self.word(1) as usize;
            if length == 0 || length > capacity {
                return None;
            }
            let mut jpeg = vec![0u8; length];
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (self.base.Value as *const u8).add(PROGRAM_PREVIEW_HEADER_BYTES as usize),
                    jpeg.as_mut_ptr(),
                    length,
                );
            }
            fence(Ordering::Acquire);
            if self.word(0) == before {
                return Some((before, jpeg));
            }
        }
        None
    }
}

fn ask() -> bool {
    pipe_client::try_write("PROGRAMPREVIEW on")
}

fn first_frame() -> Option<(View, u32, Vec<u8>)> {
    let deadline = Instant::now() + FIRST_FRAME_WAIT;
    let mut asked = Instant::now();
    if !ask() {
        return None;
    }
    while Instant::now() < deadline && !state().is_shutdown() {
        if asked.elapsed() >= ASK_EVERY {
            asked = Instant::now();
            ask();
        }
        if let Some(view) = View::open()
            && let Some((seq, jpeg)) = view.frame_after(0)
        {
            return Some((view, seq, jpeg));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn send_still(r: &mut RouteRequest<'_>) {
    VIEWERS.fetch_add(1, Ordering::SeqCst);
    let frame = first_frame();
    if VIEWERS.fetch_sub(1, Ordering::SeqCst) == 1 {
        pipe_client::try_write("PROGRAMPREVIEW off");
    }
    match frame {
        Some((_, _, jpeg)) => {
            let h = response::no_store_headers(&[("Content-Type", "image/jpeg")]);
            response::send_bytes(r.stream, 200, "OK", &h, &jpeg);
        }
        None => response::send_plain(r.stream, 503, "The program picture is not available."),
    }
}

fn write_part<W: Write>(out: &mut W, jpeg: &[u8]) -> std::io::Result<()> {
    write!(out, "--{BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len())?;
    out.write_all(jpeg)?;
    out.write_all(b"\r\n")?;
    out.flush()
}

fn send_stream(r: &mut RouteRequest<'_>) {
    let Some(_guard) = try_acquire_stream_viewer() else {
        response::send_plain(r.stream, 503, "Too many preview streams.");
        return;
    };
    VIEWERS.fetch_add(1, Ordering::SeqCst);
    stream_frames(r);
    if VIEWERS.fetch_sub(1, Ordering::SeqCst) == 1 {
        pipe_client::try_write("PROGRAMPREVIEW off");
    }
}

fn stream_frames(r: &mut RouteRequest<'_>) {
    let Some((mut view, mut seen, jpeg)) = first_frame() else {
        response::send_plain(r.stream, 503, "The program picture is not available.");
        return;
    };
    let content_type = format!("multipart/x-mixed-replace; boundary={BOUNDARY}");
    let mut head = String::from("HTTP/1.1 200 OK\r\n");
    for (k, v) in response::no_store_headers(&[("Content-Type", &content_type)]) {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    if r.stream.write_all(head.as_bytes()).is_err() || write_part(r.stream, &jpeg).is_err() {
        return;
    }
    let mut asked = Instant::now();
    let mut quiet = Instant::now();
    while !state().is_shutdown() {
        if asked.elapsed() >= ASK_EVERY {
            asked = Instant::now();
            ask();
        }
        if let Some((seq, jpeg)) = view.frame_after(seen) {
            seen = seq;
            quiet = Instant::now();
            if write_part(r.stream, &jpeg).is_err() {
                return;
            }
        } else if quiet.elapsed() >= FIRST_FRAME_WAIT {
            // the plugin let go of its mapping (obs restarted it or stopped), so the stream picks up whichever one it makes next
            quiet = Instant::now();
            if let Some(fresh) = View::open() {
                view = fresh;
                seen = 0;
            }
        }
        std::thread::sleep(POLL);
    }
}

// answers the request when its path is one of these routes; None when it is not
pub fn handle(r: &mut RouteRequest<'_>) -> Option<bool> {
    match r.path() {
        "/program-preview.jpg" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            send_still(r);
            Some(false)
        }
        "/program-preview.mjpg" => {
            if r.method() != "GET" {
                response::send_plain(r.stream, 405, "GET required");
                return Some(false);
            }
            send_stream(r);
            Some(false)
        }
        _ => None,
    }
}
