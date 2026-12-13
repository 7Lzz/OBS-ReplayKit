// shared low-level utilities for clips: ticks, sha1, file ids, ffmpeg/ffprobe helpers, wic image thumbnails and clipboard
use crate::log;
use crate::state::constants;
use crate::win32;
use serde_json::Value;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, FILETIME, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    HGLOBAL, INVALID_HANDLE_VALUE, POINT,
};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng,
    GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameEncode, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapEncoderNoCache, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FileIdInfo,
    GetDiskFreeSpaceExW, GetFileAttributesW, GetFileInformationByHandleEx, GetLongPathNameW,
    INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, SetFileAttributesW, SetFileTime,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
use windows::Win32::UI::Shell::DROPFILES;
use windows::core::{BOOL, PCWSTR};

pub const DOTNET_FILETIME_OFFSET: i64 = 504_911_232_000_000_000;
pub const DOTNET_UNIX_OFFSET: i64 = 621_355_968_000_000_000;
pub const TICKS_PER_SECOND: i64 = 10_000_000;

const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;

pub fn filetime_to_dotnet_ticks(ft: u64) -> i64 {
    (ft as i64).saturating_add(DOTNET_FILETIME_OFFSET)
}

pub fn dotnet_ticks_to_filetime(ticks: i64) -> FILETIME {
    let ft = ticks.saturating_sub(DOTNET_FILETIME_OFFSET).max(0) as u64;
    FILETIME {
        dwLowDateTime: (ft & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ft >> 32) as u32,
    }
}

pub fn now_dotnet_ticks() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    DOTNET_UNIX_OFFSET
        + (dur.as_secs() as i64) * TICKS_PER_SECOND
        + (dur.subsec_nanos() as i64) / 100
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn meta_mtime_ticks(meta: &Metadata) -> i64 {
    filetime_to_dotnet_ticks(meta.last_write_time())
}

pub fn meta_ctime_ticks(meta: &Metadata) -> i64 {
    filetime_to_dotnet_ticks(meta.creation_time())
}

pub fn meta_mtime_unix_secs(meta: &Metadata) -> i64 {
    (meta_mtime_ticks(meta) - DOTNET_UNIX_OFFSET) / TICKS_PER_SECOND
}

pub fn is_reparse_point(path: &Path) -> bool {
    let wide = win32::to_wide(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

pub fn set_hidden_attribute(path: &Path) -> io::Result<()> {
    let wide = win32::to_wide(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
        return Ok(());
    }
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(attrs | FILE_ATTRIBUTE_HIDDEN.0)) }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0))
}

pub fn set_file_times_ticks(path: &Path, ctime_ticks: Option<i64>, mtime_ticks: Option<i64>) -> io::Result<()> {
    let wide = win32::to_wide(&path.to_string_lossy());
    unsafe {
        // FILE_FLAG_BACKUP_SEMANTICS allows opening both files and directories for timestamp updates
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0))?;
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        let ct = ctime_ticks.map(dotnet_ticks_to_filetime);
        let mt = mtime_ticks.map(dotnet_ticks_to_filetime);
        let res = SetFileTime(
            handle,
            ct.as_ref().map(|t| t as *const FILETIME),
            None,
            mt.as_ref().map(|t| t as *const FILETIME),
        )
        .map_err(|e| io::Error::from_raw_os_error(e.code().0));
        let _ = CloseHandle(handle);
        res
    }
}

pub fn get_file_id_128(path: &Path) -> Option<(u64, u64, u64)> {
    let wide = win32::to_wide(&path.to_string_lossy());
    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
        .ok()?;
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return None;
        }
        let mut info = FILE_ID_INFO::default();
        let ok = GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            &mut info as *mut FILE_ID_INFO as *mut c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let bytes = info.FileId.Identifier;
        let low = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let high = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        if low == 0 && high == 0 {
            return None;
        }
        Some((info.VolumeSerialNumber, high, low))
    }
}

pub fn long_path(path: &Path) -> PathBuf {
    let wide = win32::to_wide(&path.to_string_lossy());
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetLongPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
    if len > 0 && (len as usize) < buf.len() {
        PathBuf::from(OsString::from_wide(&buf[..len as usize]))
    } else {
        path.to_path_buf()
    }
}

pub fn full_path(path: &Path) -> PathBuf {
    // normalize separators and relative segments without resolving symlinks/reparse points
    let raw = path.to_string_lossy().replace('/', "\\");
    let p = PathBuf::from(&raw);
    let abs = if p.is_absolute() {
        p
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn trim_trailing_sep(s: &str) -> &str {
    if s.len() <= 3 && s.as_bytes().get(1) == Some(&b':') {
        return s;
    }
    s.trim_end_matches(['\\', '/'])
}

pub fn path_root(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        format!("{}\\", &s[..2])
    } else {
        String::new()
    }
}

pub fn available_free_space(path: &Path) -> Option<(u64, String)> {
    let root = path_root(&full_path(path));
    if root.is_empty() {
        return None;
    }
    let wide = win32::to_wide(&root);
    let mut free_caller = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_caller), None, None).is_ok()
    };
    if ok {
        Some((free_caller, root.trim_end_matches('\\').to_string()))
    } else {
        None
    }
}

pub fn is_in_use_io_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32) | Some(33))
}

pub fn has_invalid_filename_char(s: &str) -> bool {
    s.chars().any(|c| {
        (c as u32) < 32 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    })
}

// streaming SHA-1 (FIPS 180-4) shared across clips, settings, and editor imports
pub struct Sha1 {
    state: [u32; 5],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            block: [0; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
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
        let [mut a, mut b, mut c, mut d, mut e] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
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
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let blk = self.block;
                self.compress(&blk);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            let chunk: &[u8; 64] = data[..64].try_into().unwrap();
            self.compress(chunk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let blk = self.block;
            self.compress(&blk);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.block;
        self.compress(&blk);
        let mut out = [0u8; 20];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        self.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn finalize_hex16(self) -> String {
        self.finalize()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finalize()
}

pub fn sha1_hex(data: &[u8]) -> String {
    sha1_digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex_upper(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

pub fn sha256_hex_lower(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn format_bytes(bytes: i64) -> String {
    if bytes < 0 {
        return String::new();
    }
    let mut v = bytes as f64;
    if v < 1024.0 {
        return format!("{} B", bytes);
    }
    v /= 1024.0;
    if v < 1024.0 {
        return format!("{} KB", v.round() as i64);
    }
    v /= 1024.0;
    if v < 1024.0 {
        return if v >= 100.0 {
            format!("{} MB", v.round() as i64)
        } else {
            format!("{} MB", trim_decimal(v, 1))
        };
    }
    v /= 1024.0;
    if v < 1024.0 {
        return format!("{} GB", trim_decimal(v, 1));
    }
    v /= 1024.0;
    format!("{} TB", trim_decimal(v, 2))
}

pub fn trim_decimal(v: f64, places: usize) -> String {
    let s = format!("{v:.places$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

pub fn resolve_ffmpeg() -> Option<PathBuf> {
    crate::storage::compression::ffmpeg_exe().filter(|p| p.is_file())
}

pub fn resolve_ffprobe() -> Option<PathBuf> {
    crate::storage::compression::ffprobe_exe().filter(|p| p.is_file())
}

pub fn bundled_ffmpeg() -> Option<PathBuf> {
    let p = constants::helper_root().join("ffmpeg.exe");
    if p.is_file() { Some(p) } else { None }
}

pub fn bundled_ffprobe() -> Option<PathBuf> {
    let p = constants::helper_root().join("ffprobe.exe");
    if p.is_file() { Some(p) } else { None }
}

pub fn tool_paths_json() -> Value {
    crate::storage::compression::get_tool_paths()
}

pub struct NativeCaptureResult {
    pub exit_code: i32,
    pub output: Vec<String>,
    pub timed_out: bool,
}

pub fn run_native_capture<S: AsRef<OsStr>>(
    exe: &Path,
    args: &[S],
    timeout_ms: u64,
    low_priority: bool,
    cancel: Option<&AtomicBool>,
) -> io::Result<NativeCaptureResult> {
    let mut flags = CREATE_NO_WINDOW.0;
    if low_priority {
        flags |= BELOW_NORMAL_PRIORITY_CLASS.0;
    }
    let mut child = Command::new(exe)
        .args(args)
        .creation_flags(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr {
            let _ = r.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms.max(1000));
    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(-1);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let mut lines = Vec::new();
    if let Ok(s) = out_thread.join() {
        for l in s.lines() {
            lines.push(l.to_string());
        }
    }
    if let Ok(s) = err_thread.join() {
        for l in s.lines() {
            lines.push(l.to_string());
        }
    }
    Ok(NativeCaptureResult {
        exit_code,
        output: lines,
        timed_out,
    })
}

pub fn probe_video_duration_secs(path: &Path) -> Option<f64> {
    let ffprobe = resolve_ffprobe()?;
    let path_str = path.to_string_lossy().to_string();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=nw=1:nk=1",
        &path_str,
    ];
    let res = run_native_capture(&ffprobe, &args, 15_000, false, None).ok()?;
    if res.exit_code != 0 {
        return None;
    }
    let line = res.output.iter().rev().find(|l| !l.trim().is_empty())?.trim();
    let secs = line.parse::<f64>().ok()?;
    if secs.is_finite() && secs > 0.0 {
        Some(secs)
    } else {
        None
    }
}

// normalized settings helpers used by clips, deleted history and gif exports
pub fn deleted_history_days() -> i32 {
    crate::settings::schema::get_deleted_history_days()
}

pub fn gif_frame_delay() -> i32 {
    crate::settings::schema::get_gif_frame_delay()
}

// scales any wic-supported image (png/gif frame 0/jpg) proportionally to max_width and writes jpeg
pub fn wic_scale_to_jpeg(src: &Path, dst: &Path, max_width: u32) -> io::Result<()> {
    let bytes = fs::read(src)?;
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = wic_scale_bytes_to_file(&bytes, dst, Some(max_width), None, true);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

// scales image bytes to exact width x height png via wic
pub fn wic_scale_bytes_to_png(bytes: &[u8], dst: &Path, width: u32, height: u32) -> io::Result<()> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = wic_scale_bytes_to_file(bytes, dst, Some(width), Some(height), false);
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

unsafe fn wic_scale_bytes_to_file(
    bytes: &[u8],
    dst: &Path,
    target_w: Option<u32>,
    target_h: Option<u32>,
    jpeg: bool,
) -> io::Result<()> {
    let wic: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| io::Error::other(e.to_string()))?;
    let in_stream = unsafe { wic.CreateStream() }.map_err(|e| io::Error::other(e.to_string()))?;
    unsafe { in_stream.InitializeFromMemory(bytes) }.map_err(|e| io::Error::other(e.to_string()))?;
    let decoder = unsafe {
        wic.CreateDecoderFromStream(
            &in_stream,
            std::ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| io::Error::other(e.to_string()))?;
    let mut sw = 0u32;
    let mut sh = 0u32;
    unsafe { frame.GetSize(&mut sw, &mut sh) }.map_err(|e| io::Error::other(e.to_string()))?;
    if sw == 0 || sh == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "empty image"));
    }
    let (dw, dh) = match (target_w, target_h) {
        (Some(w), Some(h)) => (w.max(1), h.max(1)),
        (Some(max_w), None) => {
            let w = sw.min(max_w).max(1);
            let h = ((sh as f64 * w as f64 / sw as f64).round() as u32).max(1);
            (w, h)
        }
        _ => (sw, sh),
    };
    let scaler = unsafe { wic.CreateBitmapScaler() }.map_err(|e| io::Error::other(e.to_string()))?;
    unsafe { scaler.Initialize(&frame, dw, dh, WICBitmapInterpolationModeFant) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    let conv = unsafe { wic.CreateFormatConverter() }.map_err(|e| io::Error::other(e.to_string()))?;
    unsafe {
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    let stride = dw * 4;
    let mut pixels = vec![0u8; (stride * dh) as usize];
    unsafe { conv.CopyPixels(std::ptr::null(), stride, &mut pixels) }
        .map_err(|e| io::Error::other(e.to_string()))?;

    let out_stream = unsafe { wic.CreateStream() }.map_err(|e| io::Error::other(e.to_string()))?;
    let dst_w = win32::to_wide(&dst.to_string_lossy());
    unsafe { out_stream.InitializeFromFilename(PCWSTR(dst_w.as_ptr()), GENERIC_WRITE.0) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    let format = if jpeg {
        &GUID_ContainerFormatJpeg
    } else {
        &GUID_ContainerFormatPng
    };
    let encoder = unsafe { wic.CreateEncoder(format, std::ptr::null()) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    unsafe { encoder.Initialize(&out_stream, WICBitmapEncoderNoCache) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut out_frame: Option<IWICBitmapFrameEncode> = None;
    let mut bag = None;
    unsafe { encoder.CreateNewFrame(&mut out_frame, &mut bag) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    let out_frame = out_frame.ok_or_else(|| io::Error::other("CreateNewFrame returned null"))?;
    unsafe { out_frame.Initialize(bag.as_ref()) }.map_err(|e| io::Error::other(e.to_string()))?;
    unsafe { out_frame.SetSize(dw, dh) }.map_err(|e| io::Error::other(e.to_string()))?;
    crate::win32::write_bgra_frame(&out_frame, dw, dh, stride, &pixels)?;
    unsafe { out_frame.Commit() }.map_err(|e| io::Error::other(e.to_string()))?;
    unsafe { encoder.Commit() }.map_err(|e| io::Error::other(e.to_string()))?;
    Ok(())
}

// puts both cf_hdrop and cf_dib on the clipboard so chat apps and image editors both paste a screenshot
pub fn clipboard_set_image_and_file(path: &Path) -> io::Result<()> {
    let bytes = fs::read(path)?;
    let (w, h, bgra) = decode_image_bgra(&bytes)?;

    let mut wide_files: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide_files.push(0);
    wide_files.push(0);
    let drop_hdr = std::mem::size_of::<DROPFILES>();
    let drop_total = drop_hdr + wide_files.len() * 2;

    let dib_hdr = std::mem::size_of::<BITMAPINFOHEADER>();
    let dib_total = dib_hdr + bgra.len();

    unsafe {
        if OpenClipboard(None).is_err() {
            return Err(io::Error::other("OpenClipboard failed"));
        }
        let _ = EmptyClipboard();

        // 1. CF_HDROP
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, drop_total) {
            let ptr = GlobalLock(hmem) as *mut u8;
            if !ptr.is_null() {
                let df = DROPFILES {
                    pFiles: drop_hdr as u32,
                    pt: POINT { x: 0, y: 0 },
                    fNC: BOOL(0),
                    fWide: BOOL(1),
                };
                std::ptr::write(ptr as *mut DROPFILES, df);
                std::ptr::copy_nonoverlapping(
                    wide_files.as_ptr() as *const u8,
                    ptr.add(drop_hdr),
                    wide_files.len() * 2,
                );
                let _ = GlobalUnlock(hmem);
                let _ = SetClipboardData(CF_HDROP, Some(HANDLE(hmem.0)));
            }
        }

        // 2. CF_DIB (bottom-up 32bpp bgra)
        let mut ok_dib = false;
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, dib_total) {
            let ptr = GlobalLock(hmem) as *mut u8;
            if !ptr.is_null() {
                let bi = BITMAPINFOHEADER {
                    biSize: dib_hdr as u32,
                    biWidth: w as i32,
                    biHeight: h as i32,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    biSizeImage: bgra.len() as u32,
                    ..Default::default()
                };
                std::ptr::write(ptr as *mut BITMAPINFOHEADER, bi);
                let row_bytes = (w as usize) * 4;
                for y in 0..(h as usize) {
                    let src_row = (h as usize - 1 - y) * row_bytes;
                    std::ptr::copy_nonoverlapping(
                        bgra.as_ptr().add(src_row),
                        ptr.add(dib_hdr + y * row_bytes),
                        row_bytes,
                    );
                }
                let _ = GlobalUnlock(hmem);
                ok_dib = SetClipboardData(CF_DIB, Some(HANDLE(hmem.0))).is_ok();
            }
        }
        let _ = CloseClipboard();
        let _ = HGLOBAL(std::ptr::null_mut());
        if ok_dib {
            Ok(())
        } else {
            Err(io::Error::other("SetClipboardData failed"))
        }
    }
}

fn decode_image_bgra(bytes: &[u8]) -> io::Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> io::Result<(u32, u32, Vec<u8>)> {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| io::Error::other(e.to_string()))?;
            let stream = wic.CreateStream().map_err(|e| io::Error::other(e.to_string()))?;
            stream
                .InitializeFromMemory(bytes)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let dec = wic
                .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let frame = dec.GetFrame(0).map_err(|e| io::Error::other(e.to_string()))?;
            let mut w = 0u32;
            let mut h = 0u32;
            frame.GetSize(&mut w, &mut h).map_err(|e| io::Error::other(e.to_string()))?;
            let conv = wic
                .CreateFormatConverter()
                .map_err(|e| io::Error::other(e.to_string()))?;
            conv.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
            let stride = w * 4;
            let mut pixels = vec![0u8; (stride * h) as usize];
            conv.CopyPixels(std::ptr::null(), stride, &mut pixels)
                .map_err(|e| io::Error::other(e.to_string()))?;
            Ok((w, h, pixels))
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        res
    }
}

pub fn wait_until_unlocked(path: &Path, timeout_ms: u64, check_shutdown: bool) -> bool {
    wait_until_exclusive(path, timeout_ms, 250, check_shutdown)
}

pub fn wait_until_closed(path: &Path, timeout_ms: u64) {
    let _ = wait_until_exclusive(path, timeout_ms, 100, false);
}

fn wait_until_exclusive(path: &Path, timeout_ms: u64, poll_ms: u64, check_shutdown: bool) -> bool {
    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);
    let wide = win32::to_wide(&path.to_string_lossy());
    loop {
        if !path.is_file() {
            return false;
        }
        unsafe {
            match CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                windows::Win32::Storage::FileSystem::FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            ) {
                Ok(h) if h != INVALID_HANDLE_VALUE && !h.is_invalid() => {
                    let _ = CloseHandle(h);
                    return true;
                }
                _ => {
                    if GetLastError() == ERROR_ACCESS_DENIED {
                        return false;
                    }
                }
            }
        }
        if timeout_ms == 0
            || start.elapsed() >= timeout
            || (check_shutdown && crate::state::state().is_shutdown())
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
    }
}

pub fn is_valid_file_unlocked(path: &Path) -> bool {
    File::open(path).is_ok()
}

pub fn log_err(ctx: &str, err: &dyn std::fmt::Display) {
    log::write(&format!("{ctx}: {err}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    // a jpeg written from 32 bit pixels once came out striped and grey, since the encoder takes 24 bit; a red block has to stay red thru both writers
    fn red_rgb_png(w: u32, h: u32) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            out.extend_from_slice(&body);
            let mut crc = 0xffff_ffffu32;
            for &b in &body {
                crc ^= b as u32;
                for _ in 0..8 { crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 }; }
            }
            out.extend_from_slice(&(!crc).to_be_bytes());
        }
        let mut raw = Vec::with_capacity((h * (1 + w * 3)) as usize);
        let row: Vec<u8> = std::iter::once(0u8).chain([255u8, 0, 0].into_iter().cycle().take((w * 3) as usize)).collect();
        for _ in 0..h { raw.extend_from_slice(&row); }
        // stored deflate blocks, so no compressor is needed
        let mut z = vec![0x78, 0x01];
        for (i, block) in raw.chunks(65535).enumerate() {
            let last = (i + 1) * 65535 >= raw.len();
            z.push(last as u8);
            z.extend_from_slice(&(block.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
            z.extend_from_slice(block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &x in &raw { a = (a + x as u32) % 65521; b = (b + a) % 65521; }
        z.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn wic_decode_bgra(bytes: &[u8]) -> io::Result<(u32, u32, Vec<u8>)> {
        let _com = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.map_err(|e| io::Error::other(e.to_string()))?;
        let stream = unsafe { wic.CreateStream() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe { stream.InitializeFromMemory(bytes) }.map_err(|e| io::Error::other(e.to_string()))?;
        let decoder = unsafe { wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand) }.map_err(|e| io::Error::other(e.to_string()))?;
        let frame = unsafe { decoder.GetFrame(0) }.map_err(|e| io::Error::other(e.to_string()))?;
        let (mut w, mut h) = (0u32, 0u32);
        unsafe { frame.GetSize(&mut w, &mut h) }.map_err(|e| io::Error::other(e.to_string()))?;
        let conv = unsafe { wic.CreateFormatConverter() }.map_err(|e| io::Error::other(e.to_string()))?;
        unsafe { conv.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom) }.map_err(|e| io::Error::other(e.to_string()))?;
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        unsafe { conv.CopyPixels(std::ptr::null(), w * 4, &mut pixels) }.map_err(|e| io::Error::other(e.to_string()))?;
        Ok((w, h, pixels))
    }

    #[test]
    fn jpeg_writers_keep_colour() {
        let _com = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        let (w, h) = (64u32, 32u32);
        let red: Vec<u8> = (0..w * h).flat_map(|_| [0u8, 0, 255, 255]).collect();
        let dir = std::env::temp_dir().join(format!("rk-jpeg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("red.png");
        let jpg = dir.join("red.jpg");
        let thumb = dir.join("thumb.jpg");
        crate::win32::encode_bgra_wic(&red, w, h, &png, false).unwrap();
        crate::win32::encode_bgra_wic(&red, w, h, &jpg, true).unwrap();
        wic_scale_to_jpeg(&png, &thumb, 32).unwrap();
        // a 24 bit rgb png, the kind ffmpeg writes for screenshots: 64x32 red, made by hand so no encoder of ours is in it
        let rgb_png = dir.join("rgb.png");
        std::fs::write(&rgb_png, red_rgb_png(w, h)).unwrap();
        let rgb_thumb = dir.join("rgb_thumb.jpg");
        wic_scale_to_jpeg(&rgb_png, &rgb_thumb, 32).unwrap();
        for path in [&jpg, &thumb, &rgb_thumb] {
            let bytes = std::fs::read(path).unwrap();
            let (pw, ph, pixels) = wic_decode_bgra(&bytes).unwrap();
            let mid = ((ph / 2 * pw + pw / 2) * 4) as usize;
            let (b, g, r) = (pixels[mid], pixels[mid + 1], pixels[mid + 2]);
            assert!(r > 200 && g < 60 && b < 60, "{} came out as {r},{g},{b}", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha1_nist_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn dotnet_ticks_epoch_math() {
        assert_eq!(
            DOTNET_UNIX_OFFSET - DOTNET_FILETIME_OFFSET,
            116_444_736_000_000_000
        );
    }

    #[test]
    fn format_bytes_units() {
        assert_eq!(format_bytes(-1), "");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(352 * 1024 * 1024), "352 MB");
    }
}
