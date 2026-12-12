// bounded pipe reader for ffmpeg/ffprobe/whisper subprocesses: retains a 64 KiB diagnostic tail and terminates the exact child handle (immune to PID reuse) if output exceeds 4 MiB or on cancel/timeout
use std::io::{BufReader, Read};
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{CloseHandle, DuplicateHandle, HANDLE};
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
    WaitForSingleObject,
};

const RETAINED_BYTES: usize = 65_536;
const MAXIMUM_BYTES: usize = 4 * 1024 * 1024;

// duplicated kernel handle to a spawned child process: terminating through the handle never kills a recycled PID after the child exits
pub struct ChildKiller {
    handle: HANDLE,
}

unsafe impl Send for ChildKiller {}
unsafe impl Sync for ChildKiller {}

impl ChildKiller {
    pub fn from_child(child: &Child) -> Arc<Self> {
        let mut dup = HANDLE::default();
        let src = HANDLE(child.as_raw_handle());
        let ok = unsafe {
            let cur = GetCurrentProcess();
            DuplicateHandle(
                cur,
                src,
                cur,
                &mut dup,
                (PROCESS_TERMINATE | PROCESS_SYNCHRONIZE).0,
                false,
                Default::default(),
            )
            .is_ok()
        };
        Arc::new(Self {
            handle: if ok { dup } else { HANDLE::default() },
        })
    }

    pub fn kill(&self) {
        if self.handle.0.is_null() {
            return;
        }
        unsafe {
            let _ = TerminateProcess(self.handle, 1);
            let _ = WaitForSingleObject(self.handle, 1000);
        }
    }
}

impl Drop for ChildKiller {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = HANDLE::default();
        }
    }
}

// guarantees a watchdog stops even when child.wait() returns early with an error
pub struct DoneGuard(pub Arc<AtomicBool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompressionOutput {
    pub text: String,
    pub exceeded: bool,
    pub truncated: bool,
}

pub fn read_bounded<R: Read>(reader: R, kill_on_overflow: Option<&dyn Fn()>) -> CompressionOutput {
    let mut br = BufReader::new(reader);
    let mut buf = [0u8; 4096];
    let mut retained: Vec<u8> = Vec::new();
    let mut total: usize = 0;
    let mut exceeded = false;

    while let Ok(count) = br.read(&mut buf) {
        if count == 0 {
            break;
        }
        if total <= MAXIMUM_BYTES {
            total = total.saturating_add(count);
        }
        if total > MAXIMUM_BYTES && !exceeded {
            exceeded = true;
            if let Some(kill) = kill_on_overflow {
                kill();
            }
        }
        retained.extend_from_slice(&buf[..count]);
        if retained.len() > RETAINED_BYTES {
            let drop_n = retained.len() - RETAINED_BYTES;
            retained.drain(..drop_n);
        }
    }

    CompressionOutput {
        text: String::from_utf8_lossy(&retained).into_owned(),
        exceeded,
        truncated: total > RETAINED_BYTES,
    }
}

pub fn read_bounded_for_child<R: Read>(reader: R, killer: Arc<ChildKiller>) -> CompressionOutput {
    let cb = move || killer.kill();
    read_bounded(reader, Some(&cb))
}
