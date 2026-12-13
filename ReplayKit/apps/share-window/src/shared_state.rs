// the window side of the shared state: creates the mapping and the two signals the plugin opens, and publishes the texture the plugin draws into
use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};

use replaykit_shared::values::{
    SHARE_WINDOW_AUDIO_EVENT_NAME, SHARE_WINDOW_FRAME_EVENT_NAME, SHARE_WINDOW_PROTOCOL_VERSION,
    SHARE_WINDOW_STATE_MAPPING_NAME,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, HWND,
    INVALID_HANDLE_VALUE, STILL_ACTIVE,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, GetExitCodeProcess, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::PCWSTR;

use crate::log::log;
use crate::protocol::{MAGIC, PRODUCER_NONE, SharedState};

fn create_signal_pair<F1, F2>(create_frame: F1, create_audio: F2) -> Option<(HANDLE, HANDLE)>
where
    F1: FnOnce() -> windows::core::Result<HANDLE>,
    F2: FnOnce() -> windows::core::Result<HANDLE>,
{
    let frame_ev = create_frame();
    let audio_ev = create_audio();
    match (frame_ev, audio_ev) {
        (Ok(fe), Ok(ae)) if !fe.0.is_null() && !ae.0.is_null() => Some((fe, ae)),
        (fe_res, ae_res) => {
            if let Ok(fe) = fe_res
                && !fe.0.is_null()
            {
                unsafe {
                    let _ = CloseHandle(fe);
                }
            }
            if let Ok(ae) = ae_res
                && !ae.0.is_null()
            {
                unsafe {
                    let _ = CloseHandle(ae);
                }
            }
            None
        }
    }
}

fn local_name(name: &str) -> Vec<u16> {
    crate::wide_null(&format!("Local\\{name}"))
}

pub struct SharedStateHost {
    mapping: HANDLE,
    state: *mut SharedState,
    frame_event: HANDLE,
    audio_event: HANDLE,
    producer_process: HANDLE,
    producer_process_pid: u32,
}

impl SharedStateHost {
    pub fn new() -> Self {
        Self {
            mapping: HANDLE::default(),
            state: std::ptr::null_mut(),
            frame_event: HANDLE::default(),
            audio_event: HANDLE::default(),
            producer_process: HANDLE::default(),
            producer_process_pid: 0,
        }
    }

    pub fn create(&mut self, security: Option<*const SECURITY_ATTRIBUTES>, window: HWND) -> bool {
        let size = std::mem::size_of::<SharedState>() as u32;
        let map_name = local_name(SHARE_WINDOW_STATE_MAPPING_NAME);
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                security,
                PAGE_READWRITE,
                0,
                size,
                PCWSTR(map_name.as_ptr()),
            )
        };
        let mapping = match mapping {
            Ok(h) if !h.is_invalid() && !h.0.is_null() => h,
            _ => {
                log!("could not create the shared state: {}", unsafe {
                    GetLastError().0
                });
                return false;
            }
        };
        // a mapping that already exists belongs to a plugin that still holds the one of a window before this one; it is started over, since only one window runs at a time
        let existed = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        self.mapping = mapping;

        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if view.Value.is_null() {
            log!("could not map the shared state: {}", unsafe {
                GetLastError().0
            });
            return false;
        }
        self.state = view.Value as *mut SharedState;

        unsafe {
            std::ptr::write_bytes(self.state as *mut u8, 0, size as usize);
            let s = &mut *self.state;
            s.protocol = SHARE_WINDOW_PROTOCOL_VERSION as u32;
            s.size = size;
            s.window_pid = GetCurrentProcessId();
            s.window_hwnd = window.0 as usize as u64;
            // the magic goes last, so a plugin never takes a half written header for a ready one
            fence(Ordering::Release);
            s.magic = MAGIC;
        }

        let frame_name = local_name(SHARE_WINDOW_FRAME_EVENT_NAME);
        let audio_name = local_name(SHARE_WINDOW_AUDIO_EVENT_NAME);
        let Some((fe, ae)) = create_signal_pair(
            || unsafe { CreateEventW(security, false, false, PCWSTR(frame_name.as_ptr())) },
            || unsafe { CreateEventW(security, false, false, PCWSTR(audio_name.as_ptr())) },
        ) else {
            log!("could not create the share signals: {}", unsafe {
                GetLastError().0
            });
            return false;
        };
        self.frame_event = fe;
        self.audio_event = ae;
        log!(
            "shared state ready ({} bytes{})",
            size,
            if existed {
                ", taken over from an earlier window"
            } else {
                ""
            }
        );
        true
    }

    pub fn state(&self) -> &SharedState {
        unsafe { &*self.state }
    }

    pub fn state_ptr(&self) -> *const SharedState {
        self.state as *const SharedState
    }

    pub fn frame_event(&self) -> HANDLE {
        self.frame_event
    }

    pub fn audio_event(&self) -> HANDLE {
        self.audio_event
    }

    // publishes a rebuilt texture, or none with a zero handle
    pub fn publish_texture(
        &mut self,
        handle: u32,
        width: u32,
        height: u32,
        format: u32,
        adapter_luid: u64,
    ) {
        unsafe {
            let s = &mut *self.state;
            let seq = s.texture_seq.load(Ordering::SeqCst);
            s.texture_seq.store(seq | 1, Ordering::SeqCst);
            fence(Ordering::Release);
            s.texture_handle = handle;
            s.texture_width = width;
            s.texture_height = height;
            s.texture_format = format;
            s.window_adapter_luid = adapter_luid;
            fence(Ordering::Release);
            s.texture_seq.store((seq | 1).wrapping_add(1), Ordering::SeqCst);
        }
    }

    pub fn generation(&self) -> u32 {
        self.state().texture_seq.load(Ordering::SeqCst) / 2
    }

    fn close_producer_handle(&mut self) {
        if !self.producer_process.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.producer_process);
            }
            self.producer_process = HANDLE::default();
        }
        self.producer_process_pid = 0;
    }

    // the producer pid when it claimed the state and is still alive; a dead one is released so the next obs can claim it
    pub fn live_producer(&mut self) -> u32 {
        let state_ptr = self.state as *const SharedState;
        let pid = unsafe { (*state_ptr).producer_pid.load(Ordering::SeqCst) };
        if pid == 0 {
            self.close_producer_handle();
            return 0;
        }
        if pid != self.producer_process_pid {
            self.close_producer_handle();
            // limited query rights still open an admin obs from a normal window, which waiting rights do not
            match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
                Ok(h) if !h.0.is_null() => {
                    self.producer_process = h;
                    self.producer_process_pid = pid;
                }
                _ => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_INVALID_PARAMETER {
                        log!(
                            "obs (pid {}) exited before its process handle could be opened; releasing the share",
                            pid
                        );
                        unsafe {
                            if (*state_ptr)
                                .producer_pid
                                .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
                                .is_ok()
                            {
                                (*state_ptr)
                                    .producer_state
                                    .store(PRODUCER_NONE, Ordering::SeqCst);
                            }
                        }
                        return 0;
                    }
                    // keep producer_process_pid = 0 so the next tick retries instead of permanently assuming alive
                    return pid;
                }
            }
        }
        let mut exit_code = STILL_ACTIVE.0 as u32;
        if !self.producer_process.0.is_null()
            && unsafe { GetExitCodeProcess(self.producer_process, &mut exit_code) }.is_ok()
            && exit_code != STILL_ACTIVE.0 as u32
        {
            log!("obs (pid {}) exited without letting go of the share", pid);
            unsafe {
                if (*state_ptr)
                    .producer_pid
                    .compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    (*state_ptr)
                        .producer_state
                        .store(PRODUCER_NONE, Ordering::SeqCst);
                }
            }
            self.close_producer_handle();
            return 0;
        }
        pid
    }
}

impl Drop for SharedStateHost {
    fn drop(&mut self) {
        if !self.state.is_null() {
            unsafe {
                (*self.state).producer_pid.store(0, Ordering::SeqCst);
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.state as *mut c_void,
                });
            }
            self.state = std::ptr::null_mut();
        }
        if !self.mapping.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.mapping);
            }
        }
        if !self.frame_event.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.frame_event);
            }
        }
        if !self.audio_event.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.audio_event);
            }
        }
        self.close_producer_handle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PRODUCER_LIVE;

    #[test]
    fn live_producer_releases_dead_pid_instead_of_caching_it() {
        let mut backing: Box<SharedState> = unsafe {
            let layout = std::alloc::Layout::new::<SharedState>();
            let ptr = std::alloc::alloc_zeroed(layout) as *mut SharedState;
            Box::from_raw(ptr)
        };
        // bogus pid that cannot exist on Windows (PIDs are multiples of 4; 999997 is invalid)
        backing.producer_pid.store(999_997, Ordering::SeqCst);
        backing.producer_state.store(PRODUCER_LIVE, Ordering::SeqCst);

        let mut host = SharedStateHost {
            mapping: HANDLE::default(),
            state: &mut *backing as *mut SharedState,
            frame_event: HANDLE::default(),
            audio_event: HANDLE::default(),
            producer_process: HANDLE::default(),
            producer_process_pid: 0,
        };
        assert_eq!(host.live_producer(), 0);
        assert_eq!(backing.producer_pid.load(Ordering::SeqCst), 0);
        assert_eq!(backing.producer_state.load(Ordering::SeqCst), PRODUCER_NONE);
        // clear raw pointer so Drop does not call UnmapViewOfFile on heap memory
        host.state = std::ptr::null_mut();
    }

    #[test]
    fn create_signal_pair_closes_frame_event_when_audio_event_fails() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, GetHandleInformation};
        use windows::core::Error;

        let mut captured_frame = HANDLE::default();
        let res = create_signal_pair(
            || {
                let h = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }?;
                captured_frame = h;
                Ok(h)
            },
            || Err(Error::from(ERROR_ACCESS_DENIED)),
        );
        assert!(res.is_none());
        assert!(!captured_frame.0.is_null());
        let mut flags = 0u32;
        let still_open = unsafe { GetHandleInformation(captured_frame, &mut flags) }.is_ok();
        assert!(!still_open, "frame_ev handle must be closed on audio_ev failure");
    }
}
