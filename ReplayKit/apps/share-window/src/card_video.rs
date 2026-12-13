// the video that loops under the card: the mp4 the helper converts, read into memory so the helper can replace the file at any time, decoded by media foundation a few frames ahead on a thread of its own, so the present loop only takes the frame that is due
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, E_UNEXPECTED, GENERIC_READ, GetLastError, GlobalFree, HGLOBAL,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFByteStream, IMFMediaType, IMFSample, IMFSourceReader,
    MF_BYTESTREAM_CONTENT_TYPE, MF_E_INVALIDMEDIATYPE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_VERSION, MFCreateAttributes, MFCreateMFByteStreamOnStream,
    MFCreateMediaType, MFCreateSourceReaderFromByteStream, MFGetStrideForBitmapInfoHeader,
    MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup, MFVideoArea, MFVideoFormat_RGB32,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_SEQUENTIAL_SCAN, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileSizeEx, OPEN_EXISTING, ReadFile,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPVARIANT};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::core::{GUID, Interface, PCWSTR, Result as WinResult};

use crate::log::log;

// frames decoded ahead of the clock, enough to ride out a slow frame without holding much memory at 1080p
const AHEAD: usize = 4;
// the helper caps its bitrate far below this, so a bigger file is no video it made
const MAX_FILE_BYTES: i64 = 128 * 1024 * 1024;

#[derive(Default)]
pub struct VideoFrame {
    // bgrx rows of width * 4 bytes
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    // milliseconds from the start of play, counted on across loops
    pub at: u64,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    width: u32,
    height: u32,
    left: u32,
    top: u32,
    buffer_height: u32,
    stride: i32,
}

fn read_layout(reader: &IMFSourceReader) -> WinResult<Layout> {
    unsafe {
        let media_type: IMFMediaType =
            reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
        let packed = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let width = (packed >> 32) as u32;
        let height = (packed & 0xffff_ffff) as u32;
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(MF_E_INVALIDMEDIATYPE.into());
        }
        let stride = match media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
            Ok(s) => s as i32,
            Err(_) => MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, width)?,
        };
        let mut layout = Layout {
            width,
            height,
            left: 0,
            top: 0,
            buffer_height: height,
            stride,
        };
        let mut blob = [0u8; std::mem::size_of::<MFVideoArea>()];
        if media_type
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, None)
            .is_ok()
        {
            let area = std::ptr::read_unaligned(blob.as_ptr() as *const MFVideoArea);
            let left = area.OffsetX.value as i32;
            let top = area.OffsetY.value as i32;
            if left >= 0
                && top >= 0
                && area.Area.cx > 0
                && area.Area.cy > 0
                && left + area.Area.cx <= width as i32
                && top + area.Area.cy <= height as i32
            {
                layout.left = left as u32;
                layout.top = top as u32;
                layout.width = area.Area.cx as u32;
                layout.height = area.Area.cy as u32;
            }
        }
        Ok(layout)
    }
}

fn copy_frame(sample: &IMFSample, layout: &Layout, out: &mut Vec<u8>) -> bool {
    unsafe {
        let Ok(buffer) = sample.ConvertToContiguousBuffer() else {
            return false;
        };
        let mut first: *mut u8 = std::ptr::null_mut();
        let mut pitch: i32 = 0;
        let flat: Option<IMF2DBuffer> = buffer.cast::<IMF2DBuffer>().ok();
        let two_d = flat
            .as_ref()
            .is_some_and(|f| f.Lock2D(&mut first, &mut pitch).is_ok());
        if !two_d {
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut length = 0u32;
            if buffer.Lock(&mut data, None, Some(&mut length)).is_err() {
                return false;
            }
            pitch = layout.stride;
            let row_bytes = pitch.unsigned_abs() as usize;
            if row_bytes < (layout.left as usize + layout.width as usize) * 4
                || (length as usize) < row_bytes * (layout.buffer_height as usize)
            {
                let _ = buffer.Unlock();
                return false;
            }
            // a negative stride is a picture stored bottom row first
            first = if pitch < 0 {
                data.add(row_bytes * (layout.buffer_height as usize - 1))
            } else {
                data
            };
        }
        let row = (layout.width as usize) * 4;
        out.resize(row * (layout.height as usize), 0);
        for y in 0..layout.height as usize {
            let src_off = ((layout.top as usize + y) as isize) * (pitch as isize)
                + ((layout.left as usize * 4) as isize);
            let src = first.offset(src_off);
            let dst = out.as_mut_ptr().add(row * y);
            std::ptr::copy_nonoverlapping(src, dst, row);
        }
        if two_d {
            if let Some(f) = flat {
                let _ = f.Unlock2D();
            }
        } else {
            let _ = buffer.Unlock();
        }
        true
    }
}

fn seek_to_start(reader: &IMFSourceReader) -> WinResult<()> {
    let pos = PROPVARIANT::from(0i64);
    unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pos) }
}

struct SendHGlobal(HGLOBAL);
unsafe impl Send for SendHGlobal {}

struct VideoShared {
    lock: Mutex<VideoState>,
    wake: Condvar,
    decoded: AtomicU64,
}

struct VideoState {
    // zero until the decode thread knows whether the file plays, then 1 or -1
    opened: i32,
    stopping: bool,
    rewinding: bool,
    playing: bool,
    play_started_at: u64,
    ahead: VecDeque<VideoFrame>,
    spare: Vec<Vec<u8>>,
}

pub struct CardVideo {
    shared: Arc<VideoShared>,
    thread: Option<JoinHandle<()>>,
}

impl CardVideo {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(VideoShared {
                lock: Mutex::new(VideoState {
                    opened: 0,
                    stopping: false,
                    rewinding: false,
                    playing: false,
                    play_started_at: 0,
                    ahead: VecDeque::new(),
                    spare: Vec::new(),
                }),
                wake: Condvar::new(),
                decoded: AtomicU64::new(0),
            }),
            thread: None,
        }
    }

    pub fn startup() -> bool {
        match unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            Ok(()) => true,
            Err(e) => {
                log!(
                    "media foundation did not start (0x{:08x}), so a card video does not play",
                    e.code().0 as u32
                );
                false
            }
        }
    }

    pub fn shutdown() {
        unsafe {
            let _ = MFShutdown();
        }
    }

    pub fn open(&mut self, path: &str) -> bool {
        self.close();
        let path_w = crate::wide_null(path);
        let file = unsafe {
            CreateFileW(
                PCWSTR(path_w.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_SEQUENTIAL_SCAN,
                None,
            )
        };
        let file = match file {
            Ok(h) if h != INVALID_HANDLE_VALUE && !h.0.is_null() => h,
            _ => {
                log!("could not open the card video {} ({})", path, unsafe {
                    GetLastError().0
                });
                return false;
            }
        };
        let mut size = 0i64;
        let mut data = HGLOBAL::default();
        let mut read_ok = unsafe { GetFileSizeEx(file, &mut size) }.is_ok()
            && size > 0
            && size <= MAX_FILE_BYTES;
        if read_ok {
            data = unsafe { GlobalAlloc(GMEM_MOVEABLE, size as usize).unwrap_or_default() };
            let bytes = if !data.0.is_null() {
                unsafe { GlobalLock(data) as *mut u8 }
            } else {
                std::ptr::null_mut()
            };
            read_ok = !bytes.is_null();
            let mut done = 0i64;
            while read_ok && done < size {
                let want = ((size - done).min(1 << 20)) as usize;
                let mut got = 0u32;
                let slice = unsafe { std::slice::from_raw_parts_mut(bytes.add(done as usize), want) };
                read_ok =
                    unsafe { ReadFile(file, Some(slice), Some(&mut got), None) }.is_ok() && got > 0;
                done += got as i64;
            }
            if !bytes.is_null() {
                unsafe {
                    let _ = GlobalUnlock(data);
                }
            }
        }
        unsafe {
            let _ = CloseHandle(file);
        }
        if !read_ok {
            log!("could not read the card video {} ({} bytes)", path, size);
            if !data.0.is_null() {
                unsafe {
                    let _ = GlobalFree(Some(data));
                }
            }
            return false;
        }

        {
            let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stopping = false;
            st.rewinding = false;
            st.playing = false;
            st.opened = 0;
            st.ahead.clear();
        }
        self.shared.decoded.store(0, Ordering::SeqCst);

        let shared = Arc::clone(&self.shared);
        let send_data = SendHGlobal(data);
        self.thread = Some(thread::spawn(move || {
            run_decode(shared, send_data);
        }));

        let st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
        let (st, _) = self
            .shared
            .wake
            .wait_timeout_while(st, Duration::from_secs(4), |s| s.opened == 0)
            .unwrap_or_else(|e| e.into_inner());
        let ok = st.opened > 0;
        drop(st);
        if !ok {
            self.close();
            return false;
        }
        log!("card video {} loaded", path);
        true
    }

    pub fn close(&mut self) {
        if let Some(handle) = self.thread.take() {
            {
                let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
                st.stopping = true;
            }
            self.shared.wake.notify_all();
            let _ = handle.join();
            let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.ahead.clear();
            st.spare.clear();
            st.playing = false;
        }
    }

    pub fn is_open(&self) -> bool {
        self.thread.is_some()
    }

    pub fn play(&self, now: u64) {
        let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
        st.playing = true;
        st.play_started_at = now;
    }

    pub fn rewind(&self) {
        {
            let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.playing = false;
            st.rewinding = true;
            while let Some(frame) = st.ahead.pop_front() {
                st.spare.push(frame.pixels);
            }
        }
        self.shared.wake.notify_all();
    }

    pub fn take_due(&self, now: u64, out: &mut VideoFrame) -> bool {
        let mut took = false;
        {
            let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.playing {
                return false;
            }
            let elapsed = now.saturating_sub(st.play_started_at);
            while let Some(front) = st.ahead.front() {
                if front.at > elapsed {
                    break;
                }
                let next = st.ahead.pop_front().unwrap();
                if !out.pixels.is_empty() {
                    let old = std::mem::take(&mut out.pixels);
                    st.spare.push(old);
                }
                *out = next;
                took = true;
            }
        }
        if took {
            self.shared.wake.notify_all();
        }
        took
    }

    pub fn frames_decoded(&self) -> u64 {
        self.shared.decoded.load(Ordering::SeqCst)
    }
}

impl Drop for CardVideo {
    fn drop(&mut self) {
        self.close();
    }
}

fn setup_reader(data: HGLOBAL) -> WinResult<(IMFSourceReader, Layout, i64)> {
    unsafe {
        let stream = match CreateStreamOnHGlobal(data, true) {
            Ok(s) => s,
            Err(e) => {
                let _ = GlobalFree(Some(data));
                return Err(e);
            }
        };
        let bytes: IMFByteStream = MFCreateMFByteStreamOnStream(&stream)?;
        // the bytes carry no file name, so the content type says which parser reads them
        if let Ok(bytes_attrs) = bytes.cast::<IMFAttributes>() {
            let ct = crate::wide_null("video/mp4");
            let _ = bytes_attrs.SetString(&MF_BYTESTREAM_CONTENT_TYPE, PCWSTR(ct.as_ptr()));
        }
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or(E_FAIL)?;
        // the reader converts the decoded yuv to bgrx, the format the card texture takes
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromByteStream(&bytes, &attrs)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)?;
        let wanted = MFCreateMediaType()?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
            None,
            &wanted,
        )?;
        let layout = read_layout(&reader)?;
        // one loop is the length of the file, the length the helper made its sound, so the two loop together
        let mut length = 0i64;
        if let Ok(val) = reader.GetPresentationAttribute(
            MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        ) && let Ok(v) = u64::try_from(&val)
        {
            length = v as i64;
        }
        Ok((reader, layout, length))
    }
}

fn run_decode(shared: Arc<VideoShared>, data: SendHGlobal) {
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let setup = setup_reader(data.0);
    let (reader, mut layout, length) = match setup {
        Ok((r, l, len)) => {
            log!(
                "card video {}x{}, {:.2} s",
                l.width,
                l.height,
                (len as f64) / 1e7
            );
            {
                let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
                st.opened = 1;
            }
            shared.wake.notify_all();
            (r, l, len)
        }
        Err(e) => {
            log!(
                "the card video cannot be played: 0x{:08x}",
                e.code().0 as u32
            );
            {
                let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
                st.opened = -1;
            }
            shared.wake.notify_all();
            if co.is_ok() {
                unsafe { CoUninitialize() };
            }
            return;
        }
    };

    let mut offset = 0i64;
    let mut last_end = 0i64;
    let mut frame_this_loop = false;
    let mut seek = false;
    let mut loop_err: Option<windows::core::Error> = None;

    loop {
        let pixels = {
            let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            st = shared
                .wake
                .wait_while(st, |s| !s.stopping && !s.rewinding && s.ahead.len() >= AHEAD)
                .unwrap_or_else(|e| e.into_inner());
            if st.stopping {
                break;
            }
            if st.rewinding {
                st.rewinding = false;
                seek = true;
            }
            st.spare.pop().unwrap_or_default()
        };
        if seek {
            seek = false;
            offset = 0;
            last_end = 0;
            frame_this_loop = false;
            if let Err(e) = seek_to_start(&reader) {
                loop_err = Some(e);
                break;
            }
        }

        let mut flags = 0u32;
        let mut time = 0i64;
        let mut sample: Option<IMFSample> = None;
        let res = unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut time),
                Some(&mut sample),
            )
        };
        if let Err(e) = res {
            loop_err = Some(e);
            break;
        }
        if (flags & MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
            loop_err = Some(E_FAIL.into());
            break;
        }
        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            match read_layout(&reader) {
                Ok(new_layout) => layout = new_layout,
                Err(e) => {
                    loop_err = Some(e);
                    break;
                }
            }
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            recycle_spare(&shared, pixels);
            // a loop that gave no frame would spin here forever
            if !frame_this_loop {
                loop_err = Some(E_FAIL.into());
                break;
            }
            let step = if length > 0 { length } else { last_end };
            // guard zero-duration single-frame files from spinning the decoder at 100% cpu
            offset += if step > 0 { step } else { 10_000_000 };
            last_end = 0;
            frame_this_loop = false;
            if let Err(e) = seek_to_start(&reader) {
                loop_err = Some(e);
                break;
            }
            continue;
        }
        let Some(sample) = sample else {
            recycle_spare(&shared, pixels);
            continue;
        };
        let sample_len = unsafe { sample.GetSampleDuration().unwrap_or(0) };
        last_end = last_end.max(time + sample_len);
        let mut frame = VideoFrame {
            pixels,
            width: layout.width,
            height: layout.height,
            at: ((offset + time).max(0) / 10_000) as u64,
        };
        if !copy_frame(&sample, &layout, &mut frame.pixels) {
            loop_err = Some(E_UNEXPECTED.into());
            break;
        }
        frame_this_loop = true;
        shared.decoded.fetch_add(1, Ordering::SeqCst);
        let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
        // a rewind that came in while this frame was decoded makes it a frame of the old place
        if st.rewinding || st.stopping {
            st.spare.push(frame.pixels);
        } else {
            st.ahead.push_back(frame);
        }
    }

    if let Some(e) = loop_err {
        log!("the card video stopped: 0x{:08x}", e.code().0 as u32);
    }
    drop(reader);
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
}

fn recycle_spare(shared: &VideoShared, pixels: Vec<u8>) {
    if !pixels.is_empty() {
        let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
        st.spare.push(pixels);
    }
}
