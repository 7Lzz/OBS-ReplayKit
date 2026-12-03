// lightweight Server-Sent Events (SSE) broadcaster for instant UI refresh without tight polling
use crate::state::state;
use std::collections::VecDeque;
use std::io::Write;
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

const RING_CAPACITY: usize = 64;
const MAX_SSE_CLIENTS: usize = 32;
const HEARTBEAT: Duration = Duration::from_secs(15);

struct EventBus {
    lock: Mutex<BusState>,
    cv: Condvar,
}

struct BusState {
    seq: u64,
    ring: VecDeque<(u64, &'static str)>,
}

fn bus() -> &'static EventBus {
    static BUS: OnceLock<EventBus> = OnceLock::new();
    BUS.get_or_init(|| EventBus {
        lock: Mutex::new(BusState {
            seq: 0,
            ring: VecDeque::with_capacity(RING_CAPACITY),
        }),
        cv: Condvar::new(),
    })
}

static ACTIVE_CLIENTS: AtomicUsize = AtomicUsize::new(0);

struct ClientGuard;
impl Drop for ClientGuard {
    fn drop(&mut self) {
        ACTIVE_CLIENTS.fetch_sub(1, Ordering::SeqCst);
    }
}

// non-blocking event publication; safe to call from any worker or route
pub fn emit(topic: &'static str) {
    let b = bus();
    {
        let mut g = b.lock.lock().unwrap_or_else(|e| e.into_inner());
        g.seq = g.seq.wrapping_add(1);
        let seq = g.seq;
        if g.ring.len() >= RING_CAPACITY {
            g.ring.pop_front();
        }
        g.ring.push_back((seq, topic));
    }
    b.cv.notify_all();
}

pub fn notify_shutdown() {
    bus().cv.notify_all();
}

fn collect_since(st: &BusState, last_seq: u64) -> (u64, Vec<&'static str>) {
    let mut topics = Vec::new();
    let newest = st.seq;
    if newest == last_seq {
        return (last_seq, topics);
    }
    // if the ring wrapped past last_seq, emit all core topics so the client resyncs
    let oldest = st.ring.front().map(|(s, _)| *s).unwrap_or(newest);
    if last_seq.wrapping_add(1) < oldest {
        return (newest, vec!["clips", "jobs", "settings", "storage"]);
    }
    for &(seq, topic) in &st.ring {
        if seq > last_seq && !topics.contains(&topic) {
            topics.push(topic);
        }
    }
    (newest, topics)
}

pub fn serve_sse(stream: &mut TcpStream) {
    let prev = ACTIVE_CLIENTS.fetch_add(1, Ordering::SeqCst);
    if prev >= MAX_SSE_CLIENTS {
        ACTIVE_CLIENTS.fetch_sub(1, Ordering::SeqCst);
        crate::http::response::send_plain(stream, 503, "Too many event streams");
        return;
    }
    let _guard = ClientGuard;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

    let head = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-store\r\n",
        "X-Frame-Options: DENY\r\n",
        "Cross-Origin-Resource-Policy: same-origin\r\n",
        "X-Content-Type-Options: nosniff\r\n",
        "Connection: close\r\n\r\n",
        ": connected\n\n"
    );
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let b = bus();
    let mut last_seq = b.lock.lock().unwrap_or_else(|e| e.into_inner()).seq;

    while !state().is_shutdown() {
        let (next_seq, topics) = {
            let guard = b.lock.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = b
                .cv
                .wait_timeout_while(guard, HEARTBEAT, |st| {
                    st.seq == last_seq && !state().is_shutdown()
                })
                .unwrap_or_else(|e| e.into_inner());
            if state().is_shutdown() {
                break;
            }
            collect_since(&guard, last_seq)
        };
        if topics.is_empty() {
            if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                break;
            }
            continue;
        }
        last_seq = next_seq;
        let mut payload = String::new();
        for topic in topics {
            payload.push_str(&format!("event: {topic}\ndata: {{\"seq\":{last_seq}}}\n\n"));
        }
        if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_duplicate_topics_and_advances_seq() {
        let mut st = BusState {
            seq: 0,
            ring: VecDeque::new(),
        };
        for topic in ["clips", "clips", "jobs", "clips"] {
            st.seq += 1;
            st.ring.push_back((st.seq, topic));
        }
        let (seq, topics) = collect_since(&st, 0);
        assert_eq!(seq, 4);
        assert_eq!(topics, vec!["clips", "jobs"]);

        let (seq2, topics2) = collect_since(&st, 4);
        assert_eq!(seq2, 4);
        assert!(topics2.is_empty());
    }
}
