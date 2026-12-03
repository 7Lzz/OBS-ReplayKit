// loopback TCP listener and fixed worker thread pool for the helper HTTP server
use crate::http::{connection, events};
use crate::log;
use crate::parent_watchdog;
use crate::state::{constants, state};
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};

const MAX_WAITING_CONNECTIONS: usize = 256;
const REPLY_POOL_THREADS: usize = 4;

static QUEUED_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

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
    fn new(name: &'static str, threads: usize, track_global: bool) -> Self {
        let state = Arc::new((
            Mutex::new(QueueState {
                queue: VecDeque::with_capacity(64),
                closed: false,
            }),
            Condvar::new(),
        ));
        let count = threads.max(1);
        for idx in 0..count {
            let shared = Arc::clone(&state);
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
                            connection::handle_connection(stream, port);
                        }
                    }
                });
        }
        Self {
            state,
            track_global,
        }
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

pub fn bind_listener(port: u16) -> io::Result<TcpListener> {
    let addr: SocketAddr = format!("{}:{port}", constants::HOST_ADDR)
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let listener = TcpListener::bind(addr).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "Cannot bind {}:{port}. Close the application using that port, then restart ReplayKit.",
                constants::HOST_ADDR
            ),
        )
    })?;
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
    let main_pool = WorkerPool::new("http-worker", constants::max_connection_threads(), true);
    // plugin replies must never wait behind main workers blocked on OBS IPC
    let reply_pool = WorkerPool::new("http-reply", REPLY_POOL_THREADS, false);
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
                match classify_connection(&stream) {
                    RouteLane::Normal => main_pool.submit(stream, port),
                    RouteLane::Reply => reply_pool.submit(stream, port),
                    RouteLane::LongLivedStream => {
                        let _ = std::thread::Builder::new()
                            .name("http-stream".into())
                            .spawn(move || connection::handle_connection(stream, port));
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                main_pool.close();
                reply_pool.close();
                events::notify_shutdown();
                return Err(e);
            }
        }
    }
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
