// loopback TCP listener and fixed worker thread pool for the helper HTTP server
use crate::http::request::HttpRequest;
use crate::http::{connection, events, response};
use crate::log;
use crate::parent_watchdog;
use crate::state::{constants, state};
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::{AsRawSocket, FromRawSocket, RawSocket};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows::Win32::Networking::WinSock::{
    IN_ADDR, IN_ADDR_0, SO_EXCLUSIVEADDRUSE, SOCKADDR, SOCKADDR_IN, WSA_FLAG_NO_HANDLE_INHERIT,
    WSA_FLAG_OVERLAPPED, WSADATA, WSAGetLastError, WSASocketW, WSAStartup, bind, closesocket, listen,
    setsockopt,
};

const MAX_WAITING_CONNECTIONS: usize = 256;
const REPLY_POOL_THREADS: usize = 4;
const DISPATCH_POOL_THREADS: usize = 8;
const MAX_STREAM_THREADS: usize = 48;
const MAX_RENDER_THREADS: usize = 8;

static QUEUED_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_STREAM_THREADS: AtomicUsize = AtomicUsize::new(0);
static ACTIVE_RENDER_THREADS: AtomicUsize = AtomicUsize::new(0);

struct RenderSlotGuard;
impl Drop for RenderSlotGuard {
    fn drop(&mut self) {
        ACTIVE_RENDER_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_render_slot() -> Option<RenderSlotGuard> {
    let mut cur = ACTIVE_RENDER_THREADS.load(Ordering::Acquire);
    while cur < MAX_RENDER_THREADS {
        match ACTIVE_RENDER_THREADS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(RenderSlotGuard),
            Err(next) => cur = next,
        }
    }
    None
}

struct StreamSlotGuard;
impl Drop for StreamSlotGuard {
    fn drop(&mut self) {
        ACTIVE_STREAM_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_stream_slot() -> Option<StreamSlotGuard> {
    let mut cur = ACTIVE_STREAM_THREADS.load(Ordering::Acquire);
    while cur < MAX_STREAM_THREADS {
        match ACTIVE_STREAM_THREADS.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(StreamSlotGuard),
            Err(next) => cur = next,
        }
    }
    None
}

// spawns a bounded long-lived streaming thread for a freshly classified socket
fn spawn_stream_connection(mut stream: TcpStream, port: u16) {
    let Some(slot) = try_acquire_stream_slot() else {
        response::send_plain(&mut stream, 503, "Too many active streams");
        return;
    };
    let res = std::thread::Builder::new()
        .name("http-stream".into())
        .spawn(move || {
            let _slot = slot;
            connection::handle_connection_lane(stream, port, true);
        });
    if res.is_err() {
        log::write("http-stream thread spawn failed");
    }
}

// hands off a streaming request that arrived on a main worker (split first packet or keep-alive reuse) without pinning main_pool
pub fn spawn_stream_request(mut writer: TcpStream, mut req: HttpRequest, port: u16) {
    let Some(slot) = try_acquire_stream_slot() else {
        response::send_plain(&mut writer, 503, "Too many active streams");
        return;
    };
    let res = std::thread::Builder::new()
        .name("http-stream".into())
        .spawn(move || {
            let _slot = slot;
            let _ = connection::dispatch_request(&mut writer, &mut req, port);
        });
    if res.is_err() {
        log::write("http-stream handoff thread spawn failed");
    }
}

// hands off a long-running synchronous render (/trim) off main_pool so multi-minute encodes never starve API requests
pub fn spawn_render_request(mut writer: TcpStream, mut req: HttpRequest, port: u16) {
    let Some(slot) = try_acquire_render_slot() else {
        response::send_plain(&mut writer, 503, "Too many active renders");
        return;
    };
    let res = std::thread::Builder::new()
        .name("http-render".into())
        .spawn(move || {
            let _slot = slot;
            let _ = connection::dispatch_request(&mut writer, &mut req, port);
        });
    if res.is_err() {
        log::write("http-render handoff thread spawn failed");
    }
}

// lets kept-alive connections yield cleanly instead of pinning a worker while burst traffic is queued
pub fn has_queued_work() -> bool {
    QUEUED_CONNECTIONS.load(Ordering::Relaxed) > 0
}

struct QueueState {
    queue: VecDeque<(TcpStream, u16)>,
    closed: bool,
}

struct WorkerPool {
    state: Arc<(Mutex<QueueState>, Condvar)>,
    track_global: bool,
}

impl WorkerPool {
    fn new_with_handler<F>(name: &'static str, threads: usize, track_global: bool, handler: F) -> Self
    where
        F: Fn(TcpStream, u16) + Send + Sync + 'static,
    {
        let state = Arc::new((
            Mutex::new(QueueState {
                queue: VecDeque::with_capacity(64),
                closed: false,
            }),
            Condvar::new(),
        ));
        let handler = Arc::new(handler);
        let count = threads.max(1);
        for idx in 0..count {
            let shared = Arc::clone(&state);
            let h = Arc::clone(&handler);
            let _ = std::thread::Builder::new()
                .name(format!("{name}-{idx}"))
                .spawn(move || {
                    let (lock, cv) = &*shared;
                    loop {
                        let item = {
                            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                            while g.queue.is_empty() && !g.closed {
                                g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                            }
                            if g.closed && g.queue.is_empty() {
                                return;
                            }
                            let popped = g.queue.pop_front();
                            if track_global && popped.is_some() {
                                QUEUED_CONNECTIONS.store(g.queue.len(), Ordering::Relaxed);
                            }
                            popped
                        };
                        if let Some((stream, port)) = item {
                            h(stream, port);
                        }
                    }
                });
        }
        Self {
            state,
            track_global,
        }
    }

    fn new(name: &'static str, threads: usize, track_global: bool) -> Self {
        Self::new_with_handler(name, threads, track_global, |stream, port| {
            connection::handle_connection(stream, port);
        })
    }

    fn submit(&self, stream: TcpStream, port: u16) {
        let (lock, cv) = &*self.state;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || g.queue.len() >= MAX_WAITING_CONNECTIONS {
            return;
        }
        g.queue.push_back((stream, port));
        if self.track_global {
            QUEUED_CONNECTIONS.store(g.queue.len(), Ordering::Relaxed);
        }
        cv.notify_one();
    }

    fn close(&self) {
        let (lock, cv) = &*self.state;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        g.queue.clear();
        if self.track_global {
            QUEUED_CONNECTIONS.store(0, Ordering::Relaxed);
        }
        cv.notify_all();
    }
}

enum RouteLane {
    Normal,
    Reply,
    LongLivedStream,
}

fn classify_connection(stream: &TcpStream) -> RouteLane {
    const REPLIES: [&[u8]; 2] = [b"POST /obs/reply", b"POST /sdk/reply"];
    const STREAMS: [&[u8]; 2] = [b"GET /program-preview.mjpg", b"GET /events"];
    let mut head = [0u8; 32];
    if stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .is_err()
    {
        return RouteLane::Normal;
    }
    let seen = stream.peek(&mut head).unwrap_or(0);
    let _ = stream.set_read_timeout(None);
    let matches_any = |list: &[&[u8]]| {
        list.iter()
            .any(|r| seen > r.len() && head.starts_with(r) && matches!(head[r.len()], b' ' | b'?'))
    };
    if matches_any(&REPLIES) {
        RouteLane::Reply
    } else if matches_any(&STREAMS) {
        RouteLane::LongLivedStream
    } else {
        RouteLane::Normal
    }
}

const WSAEACCES: i32 = 10013;
const WSAEADDRINUSE: i32 = 10048;
// windows answers a port it set aside (the ranges hyper-v, wsl and docker take from the dynamic ports) with access denied and a port another program listens on with address in use, and each needs its own fix
fn bind_error(port: u16, err: &io::Error) -> io::Error {
    let host = constants::HOST_ADDR;
    let message = match err.raw_os_error() {
        Some(WSAEACCES) => format!("Cannot bind {host}:{port}: Windows has set this port aside (a Hyper-V, WSL or Docker port range)."),
        Some(WSAEADDRINUSE) => match replaykit_shared::helper_endpoint::listener_pid(port) {
            Some(pid) => {
                let name = crate::win32::process::process_name_for_pid(pid).unwrap_or_else(|| "unknown".into());
                format!("Cannot bind {host}:{port}: {name} (PID {pid}) is already using this port. Close it, then restart ReplayKit.")
            }
            None => format!("Cannot bind {host}:{port}: another program is already using this port. Close it, then restart ReplayKit."),
        },
        _ => format!("Cannot bind {host}:{port}: {err}"),
    };
    io::Error::new(err.kind(), message)
}

static BOUND_PORT: OnceLock<u16> = OnceLock::new();

// the port this helper listens on, which the origin gate checks against
pub fn bound_port() -> u16 {
    BOUND_PORT.get().copied().unwrap_or(crate::shared_values::HELPER_ENDPOINT_PORT as u16)
}

// the first port of the candidates that binds; a port the main one could not take is logged, and the error of the last one is returned when none binds
pub fn bind_first_free() -> io::Result<(TcpListener, u16)> {
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "no helper port to try");
    for port in replaykit_shared::helper_endpoint::candidate_ports() {
        match bind_listener(port) {
            Ok(listener) => {
                let bound = listener.local_addr()?.port();
                let _ = BOUND_PORT.set(bound);
                return Ok((listener, bound));
            }
            Err(e) => {
                log::write(&e.to_string());
                last = e;
            }
        }
    }
    Err(last)
}

const SOL_SOCKET: i32 = 0xffff;
const LISTEN_BACKLOG: i32 = 128;

// exclusive, so no other program can bind the same address beside the helper with SO_REUSEADDR and take some of its connections; std offers no way to set that before the bind
fn bind_exclusive(addr: SocketAddr) -> io::Result<TcpListener> {
    let SocketAddr::V4(v4) = addr else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the helper listens on ipv4 only"));
    };
    unsafe {
        // winsock counts startups, and this one is meant to last as long as the process
        let mut data = WSADATA::default();
        let rc = WSAStartup(0x0202, &mut data);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        let sock = WSASocketW(2, 1, 6, None, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT)
            .map_err(|_| io::Error::from_raw_os_error(WSAGetLastError().0))?;
        let fail = |sock| {
            let err = io::Error::from_raw_os_error(WSAGetLastError().0);
            let _ = closesocket(sock);
            err
        };
        if setsockopt(sock, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, Some(&1i32.to_ne_bytes())) != 0 {
            return Err(fail(sock));
        }
        let sin = SOCKADDR_IN {
            sin_family: windows::Win32::Networking::WinSock::ADDRESS_FAMILY(2),
            sin_port: v4.port().to_be(),
            sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(v4.ip().octets()) } },
            sin_zero: [0; 8],
        };
        if bind(sock, (&sin as *const SOCKADDR_IN).cast::<SOCKADDR>(), std::mem::size_of::<SOCKADDR_IN>() as i32) != 0 {
            return Err(fail(sock));
        }
        if listen(sock, LISTEN_BACKLOG) != 0 {
            return Err(fail(sock));
        }
        Ok(TcpListener::from_raw_socket(sock.0 as RawSocket))
    }
}

pub fn bind_listener(port: u16) -> io::Result<TcpListener> {
    let addr: SocketAddr = format!("{}:{port}", constants::HOST_ADDR)
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let listener = bind_exclusive(addr).map_err(|e| bind_error(port, &e))?;
    // clear HANDLE_FLAG_INHERIT on the underlying socket handle so child processes cannot keep the port bound after exit
    unsafe {
        let sock_handle = HANDLE(listener.as_raw_socket() as *mut _);
        if SetHandleInformation(sock_handle, HANDLE_FLAG_INHERIT.0, Default::default()).is_err() {
            log::write("New-Listener: SetHandleInformation failed");
        }
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

// single-threaded accept loop dispatching into persistent worker pools so hot requests never spawn OS threads
pub fn run_accept_loop(listener: TcpListener, port: u16, enforce_parent: bool) -> io::Result<()> {
    run_accept_loop_with_stop(listener, port, enforce_parent, None)
}

fn run_accept_loop_with_stop(
    listener: TcpListener,
    port: u16,
    enforce_parent: bool,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<()> {
    let main_pool = Arc::new(WorkerPool::new("http-worker", constants::max_connection_threads(), true));
    // plugin replies must never wait behind main workers blocked on OBS IPC
    let reply_pool = Arc::new(WorkerPool::new("http-reply", REPLY_POOL_THREADS, false));
    // classify connections off the single accept thread so a silent speculative socket never stalls accept()
    let main_ref = Arc::clone(&main_pool);
    let reply_ref = Arc::clone(&reply_pool);
    let dispatch_pool = WorkerPool::new_with_handler(
        "http-dispatch",
        DISPATCH_POOL_THREADS,
        false,
        move |stream, p| match classify_connection(&stream) {
            RouteLane::Normal => main_ref.submit(stream, p),
            RouteLane::Reply => reply_ref.submit(stream, p),
            RouteLane::LongLivedStream => spawn_stream_connection(stream, p),
        },
    );
    let mut idle_tick = Instant::now();
    while !state().is_shutdown() && !stop.is_some_and(|s| s.load(Ordering::Acquire)) {
        if enforce_parent && !parent_watchdog::check_alive() {
            break;
        }
        // on a clock rather than on idle passes, so steady traffic cannot hold parent checks off
        if enforce_parent && idle_tick.elapsed() >= Duration::from_millis(50) {
            idle_tick = Instant::now();
            if parent_watchdog::exited_now() {
                log::write("Parent terminated during idle (GetExitCodeProcess). Exiting.");
                break;
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                dispatch_pool.submit(stream, port);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                dispatch_pool.close();
                main_pool.close();
                reply_pool.close();
                events::notify_shutdown();
                return Err(e);
            }
        }
    }
    dispatch_pool.close();
    main_pool.close();
    reply_pool.close();
    events::notify_shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::atomic::AtomicBool;

    fn read_http_response(reader: &mut BufReader<TcpStream>) -> (String, Vec<(String, String)>, String) {
        let mut status = String::new();
        reader.read_line(&mut status).expect("read status line");
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header line");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if key == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                headers.push((key, val));
            }
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 {
            reader.read_exact(&mut body).expect("read response body");
        }
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[test]
    fn worker_pool_supports_keep_alive_origin_gate_concurrency_and_sse_push() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let server_thread = std::thread::spawn(move || {
            run_accept_loop_with_stop(listener, port, false, Some(&stop_bg)).unwrap();
        });

        // 1. Multiple HTTP/1.1 keep-alive GET /status requests over a single TCP socket
        {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect keep-alive");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n"
            );
            for i in 0..3 {
                stream.write_all(req.as_bytes()).unwrap();
                stream.flush().unwrap();
                let (status, headers, body) = read_http_response(&mut reader);
                assert!(status.starts_with("HTTP/1.1 200"), "req {i}: {status}");
                assert!(
                    headers
                        .iter()
                        .any(|(k, v)| k == "connection" && v.eq_ignore_ascii_case("keep-alive")),
                    "req {i}: expected keep-alive header, got {headers:?}"
                );
                let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid status JSON");
                assert!(parsed.get("clipSave").is_some());
            }
        }

        // 2. Host/Origin gate rejects untrusted origins with 403
        {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect origin gate");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = format!(
                "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.example\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).unwrap();
            let (status, _, _) = read_http_response(&mut reader);
            assert!(status.starts_with("HTTP/1.1 403"), "expected 403, got {status}");
        }

        // 3. Concurrent requests across the worker pool all succeed
        let handles: Vec<_> = (0..6)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let req = format!(
                        "GET /status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                    );
                    stream.write_all(req.as_bytes()).unwrap();
                    let (status, _, _) = read_http_response(&mut reader);
                    assert!(status.starts_with("HTTP/1.1 200"), "concurrent: {status}");
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        // 4. GET /events SSE stream delivers live events::emit() pushes immediately
        {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect sse");
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!(
                "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).unwrap();
            stream.flush().unwrap();

            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read sse header");
                assert!(n > 0, "unexpected EOF before SSE connected");
                head.push_str(&line);
                if head.contains(": connected\n\n") {
                    break;
                }
            }
            assert!(head.contains("text/event-stream"), "missing SSE content-type: {head}");

            events::emit("clips");

            let mut event_chunk = String::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).expect("read sse event");
                assert!(n > 0, "unexpected EOF waiting for SSE event");
                event_chunk.push_str(&line);
                if event_chunk.contains("event: clips\n") && line == "\n" {
                    break;
                }
            }
            assert!(event_chunk.contains("event: clips\n"), "got {event_chunk}");
            assert!(event_chunk.contains("data: {\"seq\":"), "got {event_chunk}");
        }

        stop.store(true, Ordering::Release);
        server_thread.join().unwrap();
    }
}

#[cfg(test)]
mod bind_tests {
    use super::*;
    use windows::Win32::Networking::WinSock::SO_REUSEADDR;

    #[test]
    fn a_second_socket_cannot_share_the_helper_port() {
        let listener = bind_exclusive("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = listener.local_addr().unwrap().port();
        let refused = unsafe {
            let sock = WSASocketW(2, 1, 6, None, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT).unwrap();
            assert_eq!(setsockopt(sock, SOL_SOCKET, SO_REUSEADDR, Some(&1i32.to_ne_bytes())), 0);
            let sin = SOCKADDR_IN {
                sin_family: windows::Win32::Networking::WinSock::ADDRESS_FAMILY(2),
                sin_port: port.to_be(),
                sin_addr: IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes([127, 0, 0, 1]) } },
                sin_zero: [0; 8],
            };
            let rc = bind(sock, (&sin as *const SOCKADDR_IN).cast::<SOCKADDR>(), std::mem::size_of::<SOCKADDR_IN>() as i32);
            let err = WSAGetLastError().0;
            let _ = closesocket(sock);
            (rc != 0).then_some(err)
        };
        assert!(refused.is_some(), "a reuse bind took the helper port");
        // the port is held by this test process, so a second exclusive bind reports it as taken
        let again = bind_listener(port).unwrap_err();
        assert!(again.to_string().contains(&port.to_string()));
    }
}
