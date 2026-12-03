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
    let main_pool = WorkerPool::new("http-worker", constants::max_connection_threads(), true);
    // plugin replies must never wait behind main workers blocked on OBS IPC
    let reply_pool = WorkerPool::new("http-reply", REPLY_POOL_THREADS, false);
    let mut idle_tick = Instant::now();
    while !state().is_shutdown() {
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
