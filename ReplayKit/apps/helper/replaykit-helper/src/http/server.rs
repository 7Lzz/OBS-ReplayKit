// loopback TCP listener and bounded connection worker pool for the helper HTTP server
use crate::http::connection;
use crate::log;
use crate::parent_watchdog;
use crate::state::{constants, state};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};

const MAX_WAITING_CONNECTIONS: usize = 256;

struct BoundedPool {
    max_active: usize,
    active: Mutex<usize>,
    cv: Condvar,
    waiting: AtomicUsize,
}

struct SlotGuard(Arc<BoundedPool>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut g = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.saturating_sub(1);
        self.0.cv.notify_one();
    }
}

impl BoundedPool {
    fn new(max_active: usize) -> Arc<Self> {
        Arc::new(Self {
            max_active,
            active: Mutex::new(0),
            cv: Condvar::new(),
            waiting: AtomicUsize::new(0),
        })
    }

    fn dispatch(self: &Arc<Self>, stream: TcpStream, port: u16) {
        // a connection over the limit waits its turn rather than being closed, since OBS keeps up to six of its own open to this port and a closed one reached the page as a failed fetch; only a pile of waiting ones far past anything real is turned away
        if self.waiting.fetch_add(1, Ordering::SeqCst) + 1 > MAX_WAITING_CONNECTIONS {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            drop(stream);
            return;
        }
        let pool = self.clone();
        let spawn = std::thread::Builder::new().spawn(move || {
            // an answer of the plugin is what a request holding a slot (and often the settings gate) is waiting on, so it never queues for a slot behind that request; the program picture stream lasts as long as a page shows it, so it holds no slot either
            if skips_slots(&stream) {
                pool.waiting.fetch_sub(1, Ordering::SeqCst);
                connection::handle_connection(stream, port);
                return;
            }
            let acquired = {
                let mut g = pool.active.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut ok = true;
                while *g >= pool.max_active {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        ok = false;
                        break;
                    }
                    let (ng, _) = pool.cv.wait_timeout(g, rem).unwrap_or_else(|e| e.into_inner());
                    g = ng;
                }
                if ok {
                    *g += 1;
                }
                ok
            };
            pool.waiting.fetch_sub(1, Ordering::SeqCst);
            if !acquired {
                drop(stream);
                return;
            }
            let _guard = SlotGuard(pool);
            connection::handle_connection(stream, port);
        });
        if spawn.is_err() {
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn skips_slots(stream: &TcpStream) -> bool {
    const REPLIES: [&[u8]; 3] = [b"POST /obs/reply", b"POST /sdk/reply", b"GET /program-preview.mjpg"];
    let mut head = [0u8; 32];
    if stream.set_read_timeout(Some(Duration::from_secs(2))).is_err() {
        return false;
    }
    let seen = stream.peek(&mut head).unwrap_or(0);
    let _ = stream.set_read_timeout(None);
    REPLIES.iter().any(|r| seen > r.len() && head.starts_with(r) && matches!(head[r.len()], b' ' | b'?'))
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
    // clear HANDLE_FLAG_INHERIT on the underlying socket handle. without this, any child process this helper spawns (or any process that inherits our handle table via CreateProcess with bInheritHandles=true) duplicates this handle. when the helper dies abruptly, the kernel cannot reclaim the listening socket until every duplicate is closed -- and if those duplicates are inside long-lived OBS CEF children, the listener stays parked under the dead PID forever.
    unsafe {
        let sock_handle = HANDLE(listener.as_raw_socket() as *mut _);
        if SetHandleInformation(sock_handle, HANDLE_FLAG_INHERIT.0, Default::default()).is_err() {
            log::write("New-Listener: SetHandleInformation failed");
        }
    }
    listener.set_nonblocking(true)?;
    Ok(listener)
}

// single-threaded accept loop. checks the shutdown flag and parent-process watchdog every ~50ms: with the auto-elevation flow we can end up spawned by a non-admin OBS that then exits when its elevated replacement takes over -- without this, the orphan helper holds the port forever.
pub fn run_accept_loop(listener: TcpListener, port: u16, enforce_parent: bool) -> io::Result<()> {
    let pool = BoundedPool::new(constants::max_connection_threads());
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
                pool.dispatch(stream, port);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
