// the command pipe the helper drives the window with: one line in, one line of json out, one command per connection, for the signed in user only
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use replaykit_shared::values::{SHARE_WINDOW_PIPE_MAX_LINE_BYTES, SHARE_WINDOW_PIPE_NAME};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
    ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::PCWSTR;

use crate::log::log;

const MAX_LINE: usize = SHARE_WINDOW_PIPE_MAX_LINE_BYTES;

struct CommandSlot {
    line: String,
    reply: String,
    done: bool,
}

struct QueueState {
    queue: VecDeque<Arc<Mutex<CommandSlot>>>,
    closed: bool,
}

struct SharedQueue {
    lock: Mutex<QueueState>,
    answered: Condvar,
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

struct SendSecurity(*const SECURITY_ATTRIBUTES);
unsafe impl Send for SendSecurity {}

pub struct ControlPipe {
    ready: HANDLE,
    stopping: HANDLE,
    shared: Arc<SharedQueue>,
    thread: Option<JoinHandle<()>>,
}

impl ControlPipe {
    pub fn new() -> Self {
        Self {
            ready: HANDLE::default(),
            stopping: HANDLE::default(),
            shared: Arc::new(SharedQueue {
                lock: Mutex::new(QueueState {
                    queue: VecDeque::new(),
                    closed: false,
                }),
                answered: Condvar::new(),
            }),
            thread: None,
        }
    }

    pub fn start(&mut self, security: Option<*const SECURITY_ATTRIBUTES>) -> bool {
        let ready = unsafe { CreateEventW(None, false, false, PCWSTR::null()) };
        let stopping = unsafe { CreateEventW(None, true, false, PCWSTR::null()) };
        match (ready, stopping) {
            (Ok(r), Ok(s)) if !r.0.is_null() && !s.0.is_null() => {
                self.ready = r;
                self.stopping = s;
            }
            _ => return false,
        }
        let shared = Arc::clone(&self.shared);
        let ready_h = SendHandle(self.ready);
        let stop_h = SendHandle(self.stopping);
        let sec = security.map(SendSecurity);
        self.thread = Some(thread::spawn(move || {
            serve(shared, ready_h, stop_h, sec);
        }));
        true
    }

    pub fn stop(&mut self) {
        {
            let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            while let Some(slot) = st.queue.pop_front() {
                let mut cmd = slot.lock().unwrap_or_else(|e| e.into_inner());
                cmd.reply = "{\"ok\":false,\"message\":\"closing\"}".to_string();
                cmd.done = true;
            }
        }
        self.shared.answered.notify_all();
        if let Some(handle) = self.thread.take() {
            unsafe {
                let _ = SetEvent(self.stopping);
            }
            let _ = handle.join();
        }
    }

    // set whenever a command waits for the main loop
    pub fn ready(&self) -> HANDLE {
        self.ready
    }

    // lightweight handle so ShareApp can drain commands while mutably borrowing itself
    pub fn drainer(&self) -> PipeDrainer {
        PipeDrainer {
            shared: Arc::clone(&self.shared),
        }
    }
}

pub struct PipeDrainer {
    shared: Arc<SharedQueue>,
}

impl PipeDrainer {
    // runs every waiting command on the calling thread and hands back each reply
    pub fn drain<F>(&self, mut handler: F)
    where
        F: FnMut(&str) -> String,
    {
        loop {
            let slot = {
                let mut st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
                st.queue.pop_front()
            };
            let Some(slot) = slot else {
                break;
            };
            let line = slot.lock().unwrap_or_else(|e| e.into_inner()).line.clone();
            let reply = handler(&line);
            {
                let _st = self.shared.lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut cmd = slot.lock().unwrap_or_else(|e| e.into_inner());
                cmd.reply = reply;
                cmd.done = true;
            }
            self.shared.answered.notify_all();
        }
    }
}

impl Drop for ControlPipe {
    fn drop(&mut self) {
        self.stop();
        if !self.ready.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.ready);
            }
        }
        if !self.stopping.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.stopping);
            }
        }
    }
}

fn ask(shared: &SharedQueue, ready: HANDLE, line: String) -> String {
    let slot = Arc::new(Mutex::new(CommandSlot {
        line,
        reply: String::new(),
        done: false,
    }));
    {
        let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return "{\"ok\":false,\"message\":\"closing\"}".to_string();
        }
        st.queue.push_back(Arc::clone(&slot));
    }
    unsafe {
        let _ = SetEvent(ready);
    }
    let mut st = shared.lock.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = Duration::from_secs(5);
    let (guard, wait_res) = shared
        .answered
        .wait_timeout_while(st, timeout, |s| {
            !s.closed && !slot.lock().unwrap_or_else(|e| e.into_inner()).done
        })
        .unwrap_or_else(|e| e.into_inner());
    st = guard;
    if st.closed && !slot.lock().unwrap_or_else(|e| e.into_inner()).done {
        if let Some(pos) = st.queue.iter().position(|item| Arc::ptr_eq(item, &slot)) {
            st.queue.remove(pos);
        }
        return "{\"ok\":false,\"message\":\"closing\"}".to_string();
    }
    if wait_res.timed_out() && !slot.lock().unwrap_or_else(|e| e.into_inner()).done {
        // one the main loop never took is taken back; one it is running right now waits with a bounded cap or until closing
        if let Some(pos) = st.queue.iter().position(|item| Arc::ptr_eq(item, &slot)) {
            st.queue.remove(pos);
            return "{\"ok\":false,\"message\":\"the share window did not answer\"}".to_string();
        }
        let (_st, _) = shared
            .answered
            .wait_timeout_while(st, timeout, |s| {
                !s.closed && !slot.lock().unwrap_or_else(|e| e.into_inner()).done
            })
            .unwrap_or_else(|e| e.into_inner());
        if !slot.lock().unwrap_or_else(|e| e.into_inner()).done {
            return "{\"ok\":false,\"message\":\"closing\"}".to_string();
        }
    }
    slot.lock().unwrap_or_else(|e| e.into_inner()).reply.clone()
}

// cancel pending overlapped I/O and wait for the kernel to finish touching the OVERLAPPED and buffer before they drop
fn cancel_and_wait(pipe: HANDLE, overlapped: &mut OVERLAPPED) {
    unsafe {
        let _ = CancelIo(pipe);
        let mut ignored = 0u32;
        let _ = GetOverlappedResult(pipe, overlapped, &mut ignored, true);
    }
}

fn serve(
    shared: Arc<SharedQueue>,
    ready: SendHandle,
    stopping: SendHandle,
    security: Option<SendSecurity>,
) {
    let pipe_name = crate::wide_null(&format!(r"\\.\pipe\{SHARE_WINDOW_PIPE_NAME}"));
    let io_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
        Ok(h) if !h.0.is_null() => h,
        _ => return,
    };
    let sec_ptr = security.map(|s| s.0);
    // keep one pipe instance open for the server's lifetime so back-to-back commands never race with CloseHandle -> CreateNamedPipeW
    let pipe = loop {
        if unsafe { WaitForSingleObject(stopping.0, 0) } == WAIT_OBJECT_0 {
            unsafe {
                let _ = CloseHandle(io_event);
            }
            return;
        }
        let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE;
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_name.as_ptr()),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                MAX_LINE as u32,
                MAX_LINE as u32,
                0,
                sec_ptr,
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.0.is_null() {
            break handle;
        }
        log!("could not create the command pipe: {}", unsafe {
            GetLastError().0
        });
        if unsafe { WaitForSingleObject(stopping.0, 1000) } == WAIT_OBJECT_0 {
            unsafe {
                let _ = CloseHandle(io_event);
            }
            return;
        }
    };

    while unsafe { WaitForSingleObject(stopping.0, 0) } != WAIT_OBJECT_0 {
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let connected = unsafe { ConnectNamedPipe(pipe, Some(&mut overlapped)) };
        let mut err = if connected.is_ok() {
            ERROR_PIPE_CONNECTED
        } else {
            unsafe { GetLastError() }
        };
        if err == ERROR_IO_PENDING {
            let waits = [io_event, stopping.0];
            if unsafe { WaitForMultipleObjects(&waits, false, INFINITE) } != WAIT_OBJECT_0 {
                cancel_and_wait(pipe, &mut overlapped);
                break;
            }
            let mut ignored = 0u32;
            err = if unsafe { GetOverlappedResult(pipe, &overlapped, &mut ignored, false) }.is_ok()
            {
                ERROR_PIPE_CONNECTED
            } else {
                unsafe { GetLastError() }
            };
        }
        if err != ERROR_PIPE_CONNECTED {
            unsafe {
                let _ = DisconnectNamedPipe(pipe);
            }
            continue;
        }

        let mut line = Vec::<u8>::with_capacity(256);
        let mut buffer = [0u8; 512];
        let mut complete = false;
        while line.len() < MAX_LINE {
            let mut read = 0u32;
            overlapped = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let res = unsafe {
                ReadFile(
                    pipe,
                    Some(&mut buffer[..]),
                    Some(&mut read),
                    Some(&mut overlapped),
                )
            };
            if res.is_err() {
                if unsafe { GetLastError() } != ERROR_IO_PENDING {
                    break;
                }
                if unsafe { WaitForSingleObject(io_event, 3000) } != WAIT_OBJECT_0 {
                    cancel_and_wait(pipe, &mut overlapped);
                    break;
                }
                if unsafe { GetOverlappedResult(pipe, &overlapped, &mut read, false) }.is_err() {
                    break;
                }
            }
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read as usize];
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                line.extend_from_slice(&chunk[..pos]);
                complete = true;
                break;
            }
            line.extend_from_slice(chunk);
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let mut reply = if complete {
            let text = String::from_utf8_lossy(&line).into_owned();
            ask(&shared, ready.0, text)
        } else {
            "{\"ok\":false,\"message\":\"the command was not one line\"}".to_string()
        };
        reply.push('\n');

        let mut written = 0u32;
        overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        unsafe {
            let _ = ResetEvent(io_event);
        }
        let write_res = unsafe {
            WriteFile(
                pipe,
                Some(reply.as_bytes()),
                Some(&mut written),
                Some(&mut overlapped),
            )
        };
        if write_res.is_err() && unsafe { GetLastError() } == ERROR_IO_PENDING {
            if unsafe { WaitForSingleObject(io_event, 3000) } != WAIT_OBJECT_0 {
                cancel_and_wait(pipe, &mut overlapped);
            } else {
                let _ = unsafe { GetOverlappedResult(pipe, &overlapped, &mut written, false) };
            }
        }
        unsafe {
            let _ = FlushFileBuffers(pipe);
            let _ = DisconnectNamedPipe(pipe);
        }
    }
    unsafe {
        let _ = CloseHandle(pipe);
        let _ = CloseHandle(io_event);
    }
}
